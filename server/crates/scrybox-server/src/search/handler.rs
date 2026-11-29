use std::sync::Arc;

use axum::{
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{header, HeaderValue, Method, StatusCode},
    response::Response,
};
use bytes::Bytes;
use serde_json::{Map, Value};

use crate::{
    auth, collq,
    collection::{body_etag, etag_matches, gzip_bytes, wants_encoding},
    db::DbPool,
    ip_limit,
    name_index,
    sidecar, AppState,
};
use crate::util::json_error;

use super::cache::{CatalogMeta, SearchEntry};
use super::live::{
    live_merge, live_sentinel_response, query_local_rows, serve_raw_q_standalone,
    standalone_raw_q_plan, standalone_search, InternalSearch, LiveErr, LiveOutcome,
    LIVE_RATE_LIMIT, LIVE_UNAVAILABLE,
};
use super::plan::{
    parse_big_json, plan, plan_post, plan_standalone, BigBody, CollectionOwned, Plan,
};
use super::prices::merge_search_prices;
use super::sql::{attach_owned_qty, build_body, build_owned_body, bulk_refresh_stale};

// ---------------------------------------------------------------------------
// Handler
// ---------------------------------------------------------------------------

/// M5 (iter-13 freeze forensics): the per-request revision read used to be
/// an inline `pool.get()` on the runtime worker. When the 8 live slots sat
/// in multi-leg builds (the ALL_mixed shape), these parks froze whole
/// workers on the live-cap Condvar — the exact bench-freeze stack seen in
/// the POOLDIAG capture (`search::handle` parked at live=8/live_max=8).
/// `get_async` idle-pops on the worker and hops to the blocking pool only
/// when nothing is idle, so a stall can never pin a worker. Same SQL, same
/// value, same error→None arms — parity-neutral by construction.
pub(super) async fn probe_revision(pool: &Arc<DbPool>) -> Option<i64> {
    pool.get_async().await.ok().and_then(|c| crate::db::current_revision(&c).ok().flatten())
}

pub async fn handle(
    method: Method,
    State(st): State<AppState>,
    cc: ConnectInfo<std::net::SocketAddr>,
    req: Request,
) -> Response {
    // GET and POST share the native path (Node mounts the same searchCards
    // on both, collection.js:233-234; POST is how the scanner client carries
    // its JSON body). Every other method proxies verbatim — Express's
    // router.post/router.get would not match either, and Node answers.
    let is_post = method == Method::POST;
    if method != Method::GET && !is_post {
        return crate::proxy(State(st.clone()), req).await;
    }
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st.clone()), req).await;
    };
    // Express runs authenticateToken (server.js:454) BEFORE bigJson parses
    // the body on /api/search (server.js:462): the 401/403 arms must not
    // depend on body validity, and a malformed body must not reach the
    // limiter. POST bytes are buffered here (read_parts/rebuild precedent
    // from collection_writes) but only INTERPRETED after auth; every proxy
    // leg below re-attaches the original bytes untouched.
    let (parts, bytes, oversize) =
        crate::collection_writes::read_parts(req, crate::collection_writes::BODY_BIG).await;
    let headers = parts.headers.clone();
    let uri = parts.uri.clone();
    let to_node = |st: &AppState, parts: axum::http::request::Parts, bytes: Vec<u8>| {
        let st = st.clone();
        async move {
            crate::proxy(State(st), crate::collection_writes::rebuild(parts, &bytes)).await
        }
    };

    // authenticateToken runs before the route in Node; same 401/403 bodies.
    // µs-cached SQLite, inline on the worker (iter 6). API keys are GET-only
    // reads (authenticate's is_get), so a POST with an api key gets Node's
    // 403 before any body parse — same as Node's gate.
    let token = auth::bearer_token(&headers).map(|s| s.to_string());
    let user = match auth::authenticate_async(&pool, token.as_deref(), !is_post).await {
        Ok(u) => u,
        Err(res) => return res,
    };

    // bigJson (15mb) mounts AFTER authenticateToken (server.js:462): an
    // oversize JSON body answers the parser's 413 only once auth passed.
    // Non-JSON content-types skip the parser — the empty (abandoned) body
    // is the equivalent and the proxy legs forward it body-less.
    if oversize && crate::collection_writes::is_json_ct(&headers) {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Upload too large. Try exporting/importing in smaller batches.",
        );
    }

    // express.json({limit:'15mb'}) twin (bigJson, server.js:204/462). Parse
    // failures answer the GLOBAL handler's 500 (server.js:634-642: only
    // entity.too.large gets a bespoke body; everything else — including
    // strict-mode SyntaxError — logs and 500s), and happen BEFORE the
    // limiter counts the request.
    let body_map: Option<Map<String, Value>> = if is_post {
        match parse_big_json(&headers, &bytes) {
            BigBody::Parsed(m) => m,
            BigBody::Invalid => {
                tracing::error!("search: invalid JSON body (express.json strict)");
                return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
            }
            BigBody::TooLarge => {
                return json_error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Upload too large. Try exporting/importing in smaller batches.",
                )
            }
        }
    } else {
        None
    };

    // searchLimiter (middleware/auth.js:86, mounted ahead of searchCards on
    // both GET and POST): 300 / 15 min / client IP, AFTER auth. The bucket is
    // hit exactly once per authenticated request so it advances in lockstep
    // with the Node limiter's bucket (which counts every request, including
    // the ones Rust re-serves through the proxy).
    // A Node-free internal re-dispatch (standalone_search) already counted
    // this request against the limiter on its way in.
    let internal = parts.extensions.get::<InternalSearch>().is_some();
    let rl_key = ip_limit::client_ip_key(Some(cc.0.ip()), &headers, &st.trust_proxy);
    let rl = if internal {
        ip_limit::Verdict { blocked: false, remaining: 0, reset_secs: 0 }
    } else {
        crate::cvscan::search_limiter().hit(&rl_key, crate::cvscan::now_ms())
    };
    let with_rl = |res: Response| -> Response {
        if internal {
            return res;
        }
        let mut res = res;
        let h = res.headers_mut();
        let _ = h.try_insert("ratelimit-policy", HeaderValue::from_static("300;w=900"));
        let _ = h.try_insert("ratelimit-limit", HeaderValue::from_static("300"));
        // INFALLIBLE: i64::to_string() is ASCII digits (optional leading '-'), always a legal header value
        let _ = h.try_insert(
            "ratelimit-remaining",
            HeaderValue::from_str(&rl.remaining.to_string()).expect("ascii integer header value"),
        );
        // INFALLIBLE: i64::to_string() is ASCII digits (optional leading '-'), always a legal header value
        let _ = h.try_insert(
            "ratelimit-reset",
            HeaderValue::from_str(&rl.reset_secs.to_string()).expect("ascii integer header value"),
        );
        if rl.blocked {
            // INFALLIBLE: i64::to_string() is ASCII digits (optional leading '-'), always a legal header value
            let _ = h.try_insert(
                "retry-after",
                HeaderValue::from_str(&rl.reset_secs.to_string()).expect("ascii integer header value"),
            );
        }
        res
    };
    if rl.blocked {
        return with_rl(json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many searches. Please slow down and try again shortly.",
        ));
    }

    let raw_query = uri.query().map(|s| s.to_string());
    let p = match if is_post {
        plan_post(user.id, raw_query.as_deref(), body_map.as_ref())
    } else {
        if st.cfg.node_upstream.is_empty() {
            plan_standalone(user.id, raw_query.as_deref(), st.local_scrayfall.into())
        } else {
            plan(user.id, raw_query.as_deref(), st.local_scrayfall.into())
        }
    } {
        Plan::Native(p) => p,
        Plan::CollectionQ(cq) => {
            return with_rl(serve_collq(st, crate::collection_writes::rebuild(parts, &bytes), pool, cq).await);
        }
        Plan::CollectionOwned(o) => {
            let inm = headers.get("if-none-match").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
            let ae = headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).map(|s| s.to_string());
            return with_rl(serve_owned(st, pool, o, inm, ae).await);
        }
        Plan::CollectionLocalRows(lq) => {
            let inm = headers.get("if-none-match").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
            let ae = headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).map(|s| s.to_string());
            return with_rl(serve_local(st, pool, lq, inm, ae, None).await);
        }
        Plan::CollectionLocalTags { tags, walk } => {
            let inm = headers.get("if-none-match").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
            let ae = headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).map(|s| s.to_string());
            let req = crate::collection_writes::rebuild(parts, &bytes);
            return with_rl(serve_local(st, pool, tags, inm, ae, Some((req, walk))).await);
        }
        Plan::InvalidQuery => {
            return with_rl(json_error(StatusCode::BAD_REQUEST, "INVALID_QUERY"));
        }
        Plan::Proxy => {
            if st.cfg.node_upstream.is_empty() && !is_post {
                if let Some(rq) = standalone_raw_q_plan(user.id, raw_query.as_deref()) {
                    return with_rl(serve_raw_q_standalone(&st, &pool, rq).await);
                }
            }
            if st.cfg.node_upstream.is_empty() && !internal {
                // Node-free: canonicalize Node's merged `query` (POST body
                // over query string, qs arrays for repeated keys) and answer
                // the prints / image / POST-q legs natively.
                return with_rl(
                    standalone_search(&st, &pool, user.id, is_post, raw_query.as_deref(), body_map.as_ref(), &headers, cc)
                        .await,
                );
            }
            return to_node(&st, parts, bytes).await;
        }
    };

    // Express's res.json sets the body ETag on POST too, but conditional
    // revalidation only applies to GET/HEAD — a POST never replays as 304.
    let inm = if is_post {
        None
    } else {
        headers.get("if-none-match").and_then(|v| v.to_str().ok()).map(|s| s.to_string())
    };
    let ae = headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).map(|s| s.to_string());

    let rev = probe_revision(&pool).await;
    let rev_i = rev.unwrap_or(-1);

    let key = p.cache_key();
    let entry: Arc<SearchEntry> = match st.search_cache.get(&key, rev_i) {
        Some(e) => e,
        None => {
            // Coalesced regeneration (CollectionCache iter-5 pattern): every
            // concurrent miss on this key awaits ONE build+walk through a
            // shared OnceCell slot. The revision rides in the slot key so a
            // request that observed a newer revision never shares a slot
            // built under an older one; the entry itself is still rev-gated
            // in the cache.
            //
            // Walk entries are stamped with the revision read AFTER the
            // build: the 7c leg's card_cache write fires Node's twin
            // collection_read_rev_* triggers, and stamping the pre-build
            // rev would make every walk invalidate its own entry (each
            // repeat request re-walked the sidecar forever — a regression
            // Node does not have, since Node has no response cache at
            // all). A write from elsewhere during the build still bumps
            // the counter past the post-build read, so real invalidation
            // is preserved. The cache-path branch reads card_cache itself
            // and keeps the pre-build stamp.
            let cache = Arc::clone(&st.search_cache);
            let slot_key = format!("{key}\u{0}{rev_i}");
            let (slot, _slot_guard) = crate::flight::slot_guarded(&cache, &slot_key);
            let init_cache = Arc::clone(&cache);
            let init_st = st.clone();
            let init_pool = Arc::clone(&pool);
            let init_key = key.clone();
            let init_p = p.clone();
            let res: Result<&Result<Option<Arc<SearchEntry>>, String>, String> = slot
                .get_or_try_init(move || async move {
                    let build_pool = Arc::clone(&init_pool);
                    let build_idx = Arc::clone(&init_st.name_index);
                    let build_owned = Arc::clone(&init_st.owned_index);
                    let p2 = init_p.clone();
                    // scope=internet skips queryLocal entirely (Node's
                    // `if (scope !== 'internet')` gate at scryfallApi.js:752)
                    // — the live merge below is its first leg.
                    let built = if init_p.internet {
                        None
                    } else {
                        // Budget-gated CPU leg (iter 25): held across the
                        // blocking build+gzip, dropped before the walk leg
                        // so sidecar walks never queue behind builds.
                        let _permit = init_cache.build_permit().await;
                        let built = tokio::task::spawn_blocking(move || {
                        let Some(built) =
                            build_body(&build_pool, &build_idx, &build_owned, &p2)?
                        else {
                            return Ok::<_, String>(None);
                        };
                        let stale = built.stale;
                        let body = Bytes::from(built.body);
                        let etag = body_etag(&body);
                        let gz = gzip_bytes(&body);
                        Ok(Some((body, gz, etag, None, "cache", rev_i, stale)))
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("build task panicked: {e}")))?;
                        built
                    };

                    let (body, gz, etag, total, source, _entry_rev, stale) = match built {
                        Some(v) => v,
                        // The local cache had nothing. Node's next leg is the
                        // sidecar walk; for the branch we port, run it
                        // ourselves — anything else (or any sidecar failure)
                        // answers Ok(None): every waiter then proxies and
                        // Node answers verbatim, upserts/503s and all.
                        None => {
                            let offset = (init_p.page - 1).saturating_mul(init_p.limit);
                            let walked = match init_st
                                .cfg
                                .sidecar_url
                                .as_deref()
                                .filter(|_| init_p.walkable && init_st.owns("search_sidecar"))
                            {
                                Some(base) => {
                                    match sidecar::walk_name(
                                        &init_st,
                                        base,
                                        &init_p.name,
                                        &init_p.lang_name,
                                        offset,
                                        init_p.limit,
                                    )
                                    .await
                                    {
                                        Ok(o) => Some(o),
                                        // Node's merge catch is the fall-
                                        // through when a window throws; for
                                        // this branch the walk IS that merge,
                                        // so a failed walk lands in the same
                                        // next leg below, not on the proxy.
                                        Err(_) => {
                                            tracing::debug!(
                                                name = %init_p.name,
                                                "sidecar walk failed → live merge"
                                            );
                                            None
                                        }
                                    }
                                }
                                None => None,
                            };
                            if let Some(outcome) = walked {
                            let walk_pool = Arc::clone(&init_pool);
                            let walk_owned = Arc::clone(&init_st.owned_index);
                            let p3 = init_p.clone();
                            let walked = tokio::task::spawn_blocking(move || -> Result<_, String> {
                                let mut cards = outcome.cards;
                                let conn = walk_pool.get().map_err(|e| e.to_string())?;
                                // Node's runSearch `await cacheCards(cards)`
                                // (unit 7c): a non-empty walk upserts the
                                // normalized rows into the shared card_cache
                                // BEFORE the answer is sent — that write is
                                // observable (F3-TC2 reads the table right
                                // after the response) and it is what keeps
                                // the card findable from the cache leg when
                                // upstream goes dark (F3-TC3). Same
                                // cacheNormalizedCards twin every writer
                                // uses; failure logs and continues, exactly
                                // like Node's awaited-but-tolerant call.
                                if outcome.source == "scryfall" {
                                    let maps: Vec<Map<String, Value>> = cards
                                        .iter()
                                        .filter_map(|c| c.as_object().cloned())
                                        .collect();
                                    if let Err(e) =
                                        crate::card_cache::cache_normalized_cards(&conn, &maps)
                                    {
                                        tracing::error!("search walk cache write failed: {e}");
                                    }
                                }
                                let mut attached = false;
                                if rev_i >= 0 {
                                    if let Some(map) =
                                        walk_owned.owned_map(&walk_pool, p3.user_id, rev_i)
                                    {
                                        attached = name_index::attach_owned_from_snapshot(
                                            &mut cards, &map,
                                        );
                                    }
                                }
                                if !attached {
                                    attach_owned_qty(&conn, &mut cards[..], p3.user_id)?;
                                }
                                let body = Bytes::from(
                                    serde_json::to_vec(&cards).map_err(|e| e.to_string())?,
                                );
                                Ok::<_, String>((body, outcome.total, outcome.source))
                            })
                            .await
                            .map_err(|e| format!("sidecar walk task panicked: {e}"))??;
                            let (body, total, source) = walked;
                            let etag = body_etag(&body);
                            let gz = gzip_bytes(&body);
                            // Post-write rev stamp (see above): re-read AFTER
                            // our own cacheCards upsert so the entry survives
                            // its own write; any OTHER write that raced the
                            // build already pushed the counter higher.
                            let post_rev = probe_revision(&init_pool)
                                .await
                                .unwrap_or(rev_i);
                            (body, gz, etag, total, source, post_rev, Vec::new())
                            } else {
                                // ---- live merge leg (iter-10) ----
                                // Node's runSearch specific/broad/fallback
                                // merge: database scope arrives here with an
                                // EMPTY queryLocal (that's why built is
                                // None), internet scope skipped queryLocal
                                // entirely. Upstream errors that Node answers
                                // itself (503/429) keep proxying; the one
                                // catch outcome Rust can reproduce exactly —
                                // scope=internet served from queryLocal rows
                                // — is served natively.
                                let mut meta: Option<u64> = None;
                                let outcome = match live_merge(&init_st, &init_p, &mut meta).await {
                                    Ok(o) => o,
                                    Err(LiveErr(rate_limited)) => {
                                        // Node-free: the route catch's own
                                        // verdict when nothing cached answers.
                                        let sentinel = if rate_limited { LIVE_RATE_LIMIT } else { LIVE_UNAVAILABLE };
                                        let node_free = init_st.cfg.node_upstream.is_empty();
                                        if !init_p.internet {
                                            if node_free {
                                                return Err(sentinel.to_string());
                                            }
                                            tracing::debug!(
                                                name = %init_p.name,
                                                "live merge upstream error → proxy"
                                            );
                                            return Ok(Ok(None));
                                        }
                                        let rows_pool = Arc::clone(&init_pool);
                                        let rows_p = init_p.clone();
                                        let rows = tokio::task::spawn_blocking(move || {
                                            query_local_rows(&rows_pool, &rows_p)
                                        })
                                        .await
                                        .map_err(|e| {
                                            format!("local rows task panicked: {e}")
                                        })??;
                                        if rows.is_empty() {
                                            if node_free {
                                                return Err(sentinel.to_string());
                                            }
                                            tracing::debug!(
                                                name = %init_p.name,
                                                "live merge failed, no cache rows → proxy"
                                            );
                                            return Ok(Ok(None));
                                        }
                                        LiveOutcome {
                                            cards: rows,
                                            total: meta,
                                            source: "cache",
                                            cache: false,
                                        }
                                    }
                                };
                                let LiveOutcome {
                                    cards: input_cards,
                                    total: live_total,
                                    source: live_source,
                                    cache: do_cache,
                                } = outcome;
                                let pool3 = Arc::clone(&init_pool);
                                let owned3 = Arc::clone(&init_st.owned_index);
                                let p3 = init_p.clone();
                                let internet = init_p.internet;
                                let st4 = init_st.clone();
                                let pool4 = Arc::clone(&init_pool);
                                let mut cards = tokio::task::spawn_blocking(
                                    move || -> Result<Vec<Value>, String> {
                                        let mut cards = input_cards;
                                        let conn = pool3.get().map_err(|e| e.to_string())?;
                                        if do_cache {
                                            // Node's runSearch awaits
                                            // cacheCards(cards) before the
                                            // merge block returns — the same
                                            // twin every writer uses.
                                            let maps: Vec<Map<String, Value>> = cards
                                                .iter()
                                                .filter_map(|c| c.as_object().cloned())
                                                .collect();
                                            if let Err(e) =
                                                crate::card_cache::cache_normalized_cards(
                                                    &conn, &maps,
                                                )
                                            {
                                                tracing::error!(
                                                    "search merge cache write failed: {e}"
                                                );
                                            }
                                        }
                                        // The route attaches owned_qty to
                                        // every non-collection answer.
                                        let mut attached = false;
                                        if rev_i >= 0 {
                                            if let Some(map) =
                                                owned3.owned_map(&pool3, p3.user_id, rev_i)
                                            {
                                                attached =
                                                    name_index::attach_owned_from_snapshot(
                                                        &mut cards, &map,
                                                    );
                                            }
                                        }
                                        if !attached {
                                            attach_owned_qty(&conn, &mut cards[..], p3.user_id)?;
                                        }
                                        Ok(cards)
                                    },
                                )
                                .await
                                .map_err(|e| format!("merge attach task panicked: {e}"))??;
                                // The route mergeSearchPrices on
                                // scope=internet: the sidecar answers
                                // price-less, card_cache holds the last real
                                // quote, upstream (mocked in tests) fills
                                // printings never priced.
                                if internet {
                                    merge_search_prices(&st4, &pool4, &mut cards).await;
                                }
                                let body = Bytes::from(
                                    serde_json::to_vec(&cards).map_err(|e| e.to_string())?,
                                );
                                let etag = body_etag(&body);
                                let gz = gzip_bytes(&body);
                                // Post-write rev stamp (see the walk arm):
                                // re-read AFTER the merge's own cacheCards /
                                // price writes so the entry survives them.
                                let post_rev = probe_revision(&init_pool)
                                    .await
                                    .unwrap_or(rev_i);
                                (body, gz, etag, live_total, live_source, post_rev, Vec::new())
                            }
                        }
                    };
                    // Stamp with the POST-build revision: the walk's own
                    // cacheCards upserts bump the (unconditional, db.js:1252)
                    // collection_read_revision mid-build, and stamping with
                    // the pre-build rev_i would self-invalidate the entry —
                    // every later request would re-walk. Anything written by
                    // someone else before this read still invalidates as
                    // intended; the build itself performed no other writes.
                    let store_rev = probe_revision(&init_pool)
                        .await
                        .unwrap_or(rev_i);
                    Ok(Ok(Some(init_cache.insert(
                        init_key,
                        SearchEntry { rev: store_rev, raw: body, gz, etag, total, source, x_source: true, catalog: None, stale: Arc::new(stale) },
                    ))))
                })
                .await;
            drop(_slot_guard);
            // get_or_try_init nests: outer Err carries a clone of the init
            // error, outer Ok wraps the stored Result.
            match res {
                Ok(Ok(Some(e))) => e.clone(),
                Ok(Ok(None)) => return to_node(&st, parts.clone(), bytes.clone()).await,
                Ok(Err(ref e)) | Err(ref e) if live_sentinel_response(e).is_some() => {
                    // INFALLIBLE: the guard above just proved live_sentinel_response(e) is Some; the function is pure in e
                    return with_rl(live_sentinel_response(e).expect("sentinel matched in guard"));
                }
                Ok(Err(ref e)) | Err(ref e) => {
                    tracing::error!(error = %e, "search build failed");
                    return with_rl(json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed"));
                }
            }
        }
    };

    // Stale background refresh (queryLocal's floating bulkFetchByIdentifier):
    // while the entry was built on >3-day-old rows, every served request
    // re-fires the fetch until the refreshed write bumps the revision and a
    // fresh entry replaces it. Fire-and-forget, exactly like Node's floating
    // promise — the cached answer goes out untouched either way.
    if st.stale_refresh && !entry.stale.is_empty() {
        let st_bg = st.clone();
        let rows = Arc::clone(&entry.stale);
        tokio::spawn(async move { bulk_refresh_stale(&st_bg, &rows).await });
    }

    // Express's default body ETag on res.json(cards): a matching conditional
    // GET replays as an empty 304, with the headers set before send().
    with_rl(respond_entry(&entry, inm.as_deref(), ae.as_deref(), None))
}

/// Emit a cached native search response, honoring the entry's header
/// contract (plain X-Source for the field-filter legs; the full
/// X-Catalog-* surface for the q leg).
pub(super) fn respond_entry(entry: &Arc<SearchEntry>, inm: Option<&str>, ae: Option<&str>, dyn_: Option<(&'static str, &'static str)>) -> Response {
    // (X-Catalog-Cache, X-Source) for this request; Node recomputes both per
    // request from the match-list entry's age, so the q leg passes them in
    // rather than replaying baked bytes. Catalog-derived strings bind via
    // .ok(): an unencodable value skips the header instead of panicking the
    // search hot path (errors-maint L2).
    let (cat_status, src) = match dyn_ {
        Some((s, src)) => (s, Some(HeaderValue::from_static(src))),
        None => (
            entry.catalog.as_ref().map(|c| c.status).unwrap_or("cache"),
            HeaderValue::from_str(entry.source).ok(),
        ),
    };
    let tag = entry.etag.clone();
    // INFALLIBLE: tag comes from body_etag over built bytes — a fixed-width hex digest, always legal header bytes
    let tag_value = HeaderValue::from_str(&tag).expect("hex etag header value");
    let total_hdr = entry
        .total
        // INFALLIBLE: i64::to_string() is ASCII digits (optional leading '-'), always a legal header value
        .map(|t| (header::HeaderName::from_static("x-total-count"), HeaderValue::from_str(&t.to_string()).expect("ascii integer header value")));

    // The q-leg header set (route lines 142–165): X-Total-Count when
    // requested, complete/upstream/cache/snapshot, X-Source (always
    // 'sidecar' here — the only value Node emits in sidecar mode), and the
    // matching expose list. Express keeps res.set() headers on 304s, so the
    // conditional path sends the same set.
    let catalog: Vec<(header::HeaderName, HeaderValue)> = match &entry.catalog {
        None => Vec::new(),
        Some(c) => {
            let mut v: Vec<(header::HeaderName, HeaderValue)> = Vec::with_capacity(5);
            if let Some(t) = &c.total {
                if let Ok(h) = HeaderValue::from_str(t) {
                    v.push((header::HeaderName::from_static("x-total-count"), h));
                }
            }
            v.push((
                header::HeaderName::from_static("x-catalog-complete"),
                HeaderValue::from_static(if c.complete { "1" } else { "0" }),
            ));
            if let Some(u) = &c.upstream_total {
                if let Ok(h) = HeaderValue::from_str(u) {
                    v.push((header::HeaderName::from_static("x-catalog-upstream-total"), h));
                }
            }
            v.push((header::HeaderName::from_static("x-catalog-cache"), HeaderValue::from_static(cat_status)));
            if let Ok(h) = HeaderValue::from_str(&c.snapshot) {
                v.push((header::HeaderName::from_static("x-catalog-snapshot"), h));
            }
            v
        }
    };
    let expose: Option<&'static str> = if entry.catalog.is_some() {
        if entry.x_source {
            Some("X-Total-Count, X-Catalog-Complete, X-Catalog-Upstream-Total, X-Catalog-Cache, X-Catalog-Snapshot, X-Source")
        } else {
            // The local answer legs (answerLocally / local Oracle Tags):
            // Node's route only appends ', X-Source' when source is
            // 'sidecar'/'local-fallback' — 'local' responses stay without it.
            Some("X-Total-Count, X-Catalog-Complete, X-Catalog-Upstream-Total, X-Catalog-Cache, X-Catalog-Snapshot")
        }
    } else if entry.x_source {
        Some("X-Total-Count, X-Source")
    } else {
        // Collection field-filter leg: the route set neither header.
        None
    };

    if etag_matches(inm, &tag) {
        let mut b = Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, tag_value.clone());
        if entry.x_source {
            if let Some(h) = src.clone() {
                b = b.header("x-source", h);
            }
        }
        if let Some((k, v)) = total_hdr {
            b = b.header(k, v);
        }
        for (k, v) in catalog {
            b = b.header(k, v);
        }
        if let Some(expose) = expose {
            b = b.header("access-control-expose-headers", HeaderValue::from_static(expose));
        }
        // INFALLIBLE: every header above is inserted from validated/static values, so the builder chain is in Ok state when body() is called
        return b.body(Body::empty()).expect("response builder in Ok state");
    }

    let use_gzip = wants_encoding(ae, "gzip", entry.raw.len());
    let (body, encoding) = if use_gzip { (entry.gz.clone(), Some("gzip")) } else { (entry.raw.clone(), None) };

    let mut b = Response::builder().status(StatusCode::OK).header(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    if let Some(enc) = encoding {
        b = b.header(header::CONTENT_ENCODING, HeaderValue::from_static(enc))
            .header(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    b = b.header(header::ETAG, tag_value);
    if entry.x_source {
        if let Some(h) = src {
            b = b.header("x-source", h);
        }
    }
    if let Some((k, v)) = total_hdr {
        b = b.header(k, v);
    }
    for (k, v) in catalog {
        b = b.header(k, v);
    }
    if let Some(expose) = expose {
        b = b.header("access-control-expose-headers", HeaderValue::from_static(expose));
    }
    // INFALLIBLE: every header above is inserted from validated/static values, so the builder chain is in Ok state when body() is called
    b.body(Body::from(body)).expect("response builder in Ok state")
}

/// The collection field-filter leg for one planned request: rev-gated
/// response cache over (params, revision), one pure-SQL build. Nothing here
/// ever proxies: Node answers the same query from the same tables, and empty
/// rows are Node's `[]` too. A SQL failure mirrors Node's route-catch 500
/// 'Search failed'.
pub(super) async fn serve_owned(st: AppState, pool: Arc<DbPool>, o: Box<CollectionOwned>, inm: Option<String>, ae: Option<String>) -> Response {
    let rev_i = probe_revision(&pool).await.unwrap_or(-1);

    let key = o.cache_key();
    if let Some(e) = st.search_cache.get(&key, rev_i) {
        return respond_entry(&e, inm.as_deref(), ae.as_deref(), None);
    }

    // Single-flight like the other legs: the stampede on one cold key shares
    // one query. `Ok(None)` (never produced here) would mean "proxy".
    let cache = Arc::clone(&st.search_cache);
    let slot_key = format!("{key}\u{0}{rev_i}");
    let (slot, _slot_guard) = crate::flight::slot_guarded(&cache, &slot_key);
    let init_cache = Arc::clone(&cache);
    let init_key = key.clone();
    let build_pool = Arc::clone(&pool);
    let build_o = (*o).clone();
    let res: Result<&Result<Option<Arc<SearchEntry>>, String>, String> = slot
        .get_or_try_init(move || async move {
            // Budget-gated compute (iter 25), twin of the collection cache.
            let _permit = init_cache.build_permit().await;
            let built = tokio::task::spawn_blocking(move || build_owned_body(&build_pool, &build_o))
                .await
                .unwrap_or_else(|e| Err(format!("collection-owned build task panicked: {e}")))?;
            let body = Bytes::from(built);
            let etag = body_etag(&body);
            let gz = gzip_bytes(&body);
            Ok(Ok(Some(init_cache.insert(
                init_key,
                SearchEntry {
                    rev: rev_i,
                    raw: body,
                    gz,
                    etag,
                    total: None,
                    source: "cache",
                    x_source: false,
                    catalog: None,
                    stale: Arc::new(Vec::new()),
                },
            ))))
        })
        .await;
    drop(_slot_guard);
    match res {
        Ok(Ok(Some(e))) => respond_entry(e, inm.as_deref(), ae.as_deref(), None),
        Ok(Ok(None)) => unreachable!("collection-owned build never proxies"),
        Ok(Err(ref e)) | Err(ref e) => {
            tracing::error!(error = %e, "collection-owned build failed");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed")
        }
    }
}

/// The collection-scope q leg for one planned request: rev-gated response
/// cache over (params, revision), names from the shared collectionQueryCache
/// (single-flight walk inside collq::get_names), owned intersect + shaping
/// in one pinned read transaction. Node-owned outcomes proxy verbatim.
pub(super) async fn serve_collq(st: AppState, req: Request, pool: Arc<DbPool>, cq: Arc<collq::CollectionQ>) -> Response {
    let (inm, ae) = {
        let headers = req.headers();
        (
            headers.get("if-none-match").and_then(|v| v.to_str().ok()).map(|s| s.to_string()),
            headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).map(|s| s.to_string()),
        )
    };

    let rev_i = probe_revision(&pool).await.unwrap_or(-1);

    let key = cq.cache_key();

    // Match list FIRST: Node derives X-Catalog-Cache/X-Source from the match
    // list entry's age per request, so even cache replays need it fresh.
    // Shared in-flight walk, durable-row reuse, and the deterministic engine
    // verdicts (404 empty / 400-422 invalid) resolve here; anything Node
    // must answer itself comes back as Proxy.
    let (entry, resolved_now) = match collq::get_names(st.clone(), &cq).await {
        collq::NamesOutcome::Ready(e, r) => (e, r),
        collq::NamesOutcome::Proxy if st.cfg.node_upstream.is_empty() => {
            return standalone_walk_failed(st.clone(), pool, &cq, inm, ae).await;
        }
        collq::NamesOutcome::Proxy => return crate::proxy(State(st.clone()), req).await,
        collq::NamesOutcome::InvalidQuery => return json_error(StatusCode::BAD_REQUEST, "INVALID_QUERY"),
    };
    let status: &'static str = if resolved_now { "resolved" } else { collq::status_of(&entry) };
    // resolveCollectionQuery returns source: LIVE_SOURCE on every
    // sidecar-mode path (lines 1456/1489/1525) — age only drives
    // X-Catalog-Cache, never X-Source. 'local-fallback' belongs to Node.
    let source: &'static str = "sidecar";

    // readCatalogSnapshot's remote-mode check (iter-16): Node verifies the
    // caller-supplied snapshot AFTER the match list resolves (an engine 400
    // outranks the 409) and BEFORE answering, on a per-request pinned read
    // txn. The response cache never keys on the snapshot — every replay,
    // fresh or cached, passes this check against the current revision.
    if let Some(exp) = cq.expected_snapshot.as_deref() {
        if let Err(actual) = collq::check_remote_snapshot(&pool, &entry.names, exp) {
            tracing::debug!(expected = %exp, actual = %actual, "catalog snapshot mismatch");
            return json_error(StatusCode::CONFLICT, "CATALOG_SNAPSHOT_CHANGED");
        }
    }

    if let Some(e) = st.search_cache.get(&key, rev_i) {
        return respond_entry(&e, inm.as_deref(), ae.as_deref(), Some((status, source)));
    }

    let cache = Arc::clone(&st.search_cache);
    let slot_key = format!("{key}\u{0}{rev_i}");
    let (slot, _slot_guard) = crate::flight::slot_guarded(&cache, &slot_key);
    let init_cache = Arc::clone(&cache);
    let init_key = key.clone();
    let build_pool = Arc::clone(&pool);
    let build_cq = (*cq).clone();
    let res: Result<&Result<Option<Arc<SearchEntry>>, String>, String> = slot
        .get_or_try_init(move || async move {
            // Budget-gated compute (iter 25), twin of the collection cache.
            let _permit = init_cache.build_permit().await;
            let built = tokio::task::spawn_blocking(move || collq::build(&build_pool, &build_cq, &entry))
                .await
                .unwrap_or_else(|e| collq::BuildOutcome::Failed(format!("collq build task panicked: {e}")));
            let built = match built {
                collq::BuildOutcome::Built(b) => b,
                collq::BuildOutcome::Proxy => return Ok(Ok(None)),
                collq::BuildOutcome::Failed(e) => return Err(e),
            };
            let body = Bytes::from(built.raw);
            let etag = body_etag(&body);
            let gz = gzip_bytes(&body);
            Ok(Ok(Some(init_cache.insert(
                init_key,
                SearchEntry {
                    rev: rev_i,
                    raw: body,
                    gz,
                    etag,
                    total: None,
                    source,
                    x_source: true,
                    catalog: Some(CatalogMeta {
                        total: built.total_header,
                        complete: built.complete,
                        upstream_total: built.upstream_total,
                        status,
                        snapshot: built.snapshot,
                    }),
                    stale: Arc::new(Vec::new()),
                },
            ))))
        })
        .await;
    drop(_slot_guard);
    match res {
        Ok(Ok(Some(e))) => respond_entry(e, inm.as_deref(), ae.as_deref(), Some((status, source))),
        Ok(Ok(None)) if st.cfg.node_upstream.is_empty() => {
            tracing::error!("collq build: read transaction unavailable");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed")
        }
        Ok(Ok(None)) => crate::proxy(State(st.clone()), req).await,
        Ok(Err(ref e)) | Err(ref e) => {
            tracing::error!(error = %e, "collq build failed");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed")
        }
    }
}

/// Node-free twin of resolveCollectionQuery's walk catch for a transport /
/// timeout failure (or no engine configured): `LOCAL_SCRYFALL && parsed &&
/// parsed.mode === 'local'` → answerLocally relabelled 'local-fallback';
/// anything else → UPSTREAM_UNAVAILABLE (503). api.scryfall.com is never
/// walked as a substitute engine (owner directive: local-scryfall is the
/// only query authority).
pub(super) async fn standalone_walk_failed(
    st: AppState,
    pool: Arc<DbPool>,
    cq: &collq::CollectionQ,
    inm: Option<String>,
    ae: Option<String>,
) -> Response {
    if let (true, Some(ast)) = (st.local_scrayfall, cq.fallback_ast.clone()) {
        tracing::error!("sidecar collection walk failed; answering from local SQL");
        let lq = collq::LocalQ {
            user_id: cq.user_id,
            tag_leg: false,
            has_window: cq.has_window,
            page: cq.page,
            limit: cq.limit,
            include_total: cq.include_total,
            expected_snapshot: cq.expected_snapshot.clone(),
            ast,
            outage_fallback: true,
        };
        let _ = &st;
        let outcome = match tokio::task::spawn_blocking(move || collq::build_local(&pool, &lq)).await {
            Ok(o) => o,
            Err(e) => collq::LocalOutcome::Failed(format!("local build task panicked: {e}")),
        };
        let (cards, total, snapshot) = match outcome {
            collq::LocalOutcome::Built { cards, total, snapshot } => (cards, total, snapshot),
            collq::LocalOutcome::Mismatch { .. } => return json_error(StatusCode::CONFLICT, "CATALOG_SNAPSHOT_CHANGED"),
            collq::LocalOutcome::NotReady | collq::LocalOutcome::Failed(_) => {
                return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed")
            }
        };
        let raw = match serde_json::to_vec(&cards) {
            Ok(v) => Bytes::from(v),
            Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed"),
        };
        let etag = body_etag(&raw);
        let gz = gzip_bytes(&raw);
        let entry = Arc::new(SearchEntry {
            rev: 0,
            raw,
            gz,
            etag,
            total: None,
            source: "local-fallback",
            x_source: true,
            catalog: Some(CatalogMeta { total, complete: true, upstream_total: None, status: "local-fallback", snapshot }),
            stale: Arc::new(Vec::new()),
        });
        return respond_entry(&entry, inm.as_deref(), ae.as_deref(), Some(("local-fallback", "local-fallback")));
    }
    tracing::error!("Scryfall collection query failed: engine unavailable");
    json_error(StatusCode::SERVICE_UNAVAILABLE, "Card API is having trouble. Try again in a moment.")
}

/// One of Node's two SQLite answer legs (collq::build_local), served per
/// request without touching the response cache: Node runs a dedicated read
/// transaction every time, so snapshot/pinning semantics are per-request
/// there. `fallback` carries the rebuilt request + walk plan for the tag
/// leg's isReady fall-through (Node's `if (local) return local;` else walk).
pub(super) async fn serve_local(
    st: AppState,
    pool: Arc<DbPool>,
    lq: Arc<collq::LocalQ>,
    inm: Option<String>,
    ae: Option<String>,
    fallback: Option<(Request, Arc<collq::CollectionQ>)>,
) -> Response {
    let outcome = {
        let pool = Arc::clone(&pool);
        let lq = Arc::clone(&lq);
        match tokio::task::spawn_blocking(move || collq::build_local(&pool, &lq)).await {
            Ok(o) => o,
            Err(e) => collq::LocalOutcome::Failed(format!("local build task panicked: {e}")),
        }
    };
    let (cards, total, snapshot) = match outcome {
        collq::LocalOutcome::Built { cards, total, snapshot } => (cards, total, snapshot),
        collq::LocalOutcome::NotReady => {
            // supportsLocalCollectionQuery passed but isReady failed — Node
            // continues to the walk below resolveCollectionQuery's local
            // branch and pays for the engine.
            match fallback {
                Some((req, cq)) => {
                    // The walk leg carries its own snapshot check
                    // (serve_collq → collq::check_remote_snapshot, iter-16):
                    // a snapshot-carrying request is answered natively —
                    // rows or 409 — instead of proxying.
                    return serve_collq(st, req, pool, cq).await;
                }
                None => {
                    tracing::error!("local tag leg NotReady without a walk fallback");
                    return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed");
                }
            }
        }
        collq::LocalOutcome::Mismatch { actual } => {
            // readCatalogSnapshot throw → route 409 twin (Node logs the
            // expected/actual pair on the error object, not the body).
            tracing::debug!(expected = %lq.expected_snapshot.as_deref().unwrap_or(""), actual = %actual, "catalog snapshot mismatch");
            return json_error(StatusCode::CONFLICT, "CATALOG_SNAPSHOT_CHANGED");
        }
        collq::LocalOutcome::Failed(e) => {
            tracing::error!(error = %e, "local answer build failed");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed");
        }
    };
    // res.json(cards): compact JSON body, ETag over it, the catalog header
    // set with cacheStatus 'local' and no X-Source (route line 158 only
    // adds it for 'sidecar'/'local-fallback').
    let raw = match serde_json::to_vec(&cards) {
        Ok(v) => Bytes::from(v),
        Err(e) => {
            tracing::error!(error = %e, "local answer serialize failed");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed");
        }
    };
    let etag = body_etag(&raw);
    let gz = gzip_bytes(&raw);
    let label: &'static str = if lq.outage_fallback { "local-fallback" } else { "local" };
    let entry = Arc::new(SearchEntry {
        rev: 0,
        raw,
        gz,
        etag,
        total: None,
        source: label,
        x_source: lq.outage_fallback,
        catalog: Some(CatalogMeta {
            total,
            complete: true,
            upstream_total: None,
            status: label,
            snapshot,
        }),
        stale: Arc::new(Vec::new()),
    });
    respond_entry(&entry, inm.as_deref(), ae.as_deref(), Some((label, label)))
}
