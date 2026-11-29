use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

use axum::{
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::Response,
};
use serde_json::{Map, Value};

use crate::poison::LockExt;
use crate::{
    collection::{body_etag, etag_matches, gzip_bytes, truthy, wants_encoding},
    db::DbPool,
    sidecar, AppState,
};
use crate::util::{js_parse_int, json_error, now_ms};

use super::handler::handle;
use super::lang::{lang_codes, to_name};
use super::plan::{merged_query, parse_limit, parse_page, SearchQuery};
use super::prices::merge_search_prices;
use super::sql::{
    attach_owned_qty, bulk_refresh_stale, is_stale_row, local_cache_query, row_to_object,
};
// ---------------------------------------------------------------------------
// Live specific/broad/fallback merge leg (runSearch scryfallApi.js:776-881,
// lane-B iter-10): the field-filter branch once queryLocal came back empty
// (scope=database) or without ever consulting it (scope=internet). Same
// helpers Node uses — langSearch, the shared scryGetRetried client (sidecar
// swap + pacing + 429-requeue inherited from src/scryfall.rs), the
// 175-card page windows with the process-wide 5-min rawPageCache, the
// exact/broad/fallback merge with the numberPinnedIt short-circuit, the
// stable exact-first/cn sort, and the awaited cacheCards write — so "Rust
// answers this request" means the bytes Node would have produced.
// ---------------------------------------------------------------------------

/// `SCRY_PAGE_SIZE` — Scryfall pages are a fixed 175 cards.
pub(super) const SCRY_PAGE_SIZE: i64 = 175;
/// `RAW_PAGE_TTL_MS` — repeat searches cost zero upstream budget.
pub(super) const RAW_PAGE_TTL_MS: i64 = 5 * 60 * 1000;
/// `PRINTS` — every printing, no MTGO/Arena-only rebalances.
pub(super) const LIVE_PRINTS: &str = " unique:prints -is:digital";


pub(super) struct RawPage {
    pub(super) data: Vec<Value>,
    pub(super) total: Option<u64>,
    pub(super) has_more: bool,
}

/// Module-level `rawPageCache`: (scoped q, lang, page, order) → page,
/// 5-min TTL, reaped past 400. Failures are never cached — a retry pays
/// the wire again, exactly like Node.
pub(super) fn raw_pages() -> &'static Mutex<HashMap<String, (i64, RawPage)>> {
    static C: OnceLock<Mutex<HashMap<String, (i64, RawPage)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The merge block's failure mode: a real upstream error (transport,
/// post-retry 429, non-404/422 status). Node routes it through the big
/// catch; Rust answers the scope=internet cache fallback itself and proxies
/// everything else (Node owns that answer).
pub(super) struct LiveErr(
    /// true = the post-retry failure was a 429 (Node: RATE_LIMIT_EXCEEDED).
    pub(super) bool,
);

/// Node-free sentinel errors for the live-merge failure arms Node answers
/// itself (`throw new Error('RATE_LIMIT_EXCEEDED' | 'UPSTREAM_UNAVAILABLE')`
/// with nothing cached). Carried through the single-flight slot as an Err so
/// every waiter sees the same verdict; the handler maps them to the route
/// catch's 429/503 bodies. Hybrid mode never produces them (it proxies).
pub(super) const LIVE_RATE_LIMIT: &str = "\u{0}node0:RATE_LIMIT_EXCEEDED";
pub(super) const LIVE_UNAVAILABLE: &str = "\u{0}node0:UPSTREAM_UNAVAILABLE";

/// The route catch's answer for a live-merge sentinel (None = not one).
pub(super) fn live_sentinel_response(e: &str) -> Option<Response> {
    if e == LIVE_RATE_LIMIT {
        Some(json_error(StatusCode::TOO_MANY_REQUESTS, "Rate limit exceeded"))
    } else if e == LIVE_UNAVAILABLE {
        Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "Card API is having trouble. Try again in a moment."))
    } else {
        None
    }
}

/// `langSearch(q, lang)`: English adds nothing (the old query string stays
/// byte-identical); anything else appends ` lang:code` and requires
/// include_multilingual.
pub(super) fn lang_search(q: &str, code: &str) -> (String, bool) {
    if code == "en" {
        (q.to_string(), false)
    } else {
        (format!("{q} lang:{code}"), true)
    }
}

pub(super) enum PageFetch {
    Page(RawPage),
    /// tryQuery's 404/422 catch: the window is empty, meta.total untouched.
    Mismatch,
    /// true = 429 after scryGetRetried's retries.
    Failed(bool),
}

/// `scryPage` — one /cards/search page through the shared Scry client.
/// Node builds `/cards/search?q=…&page=N[&include_multilingual=true][&order=…]`
/// relative to SCRYFALL_BASE_URL and lets scryUrl swap to the sidecar; the
/// Scry client's `resolve` performs the same swap for a relative path.
pub(super) async fn scry_page_live(
    st: &AppState,
    scoped_q: &str,
    lang_key: &str,
    multilingual: bool,
    page: i64,
    order: Option<&str>,
) -> PageFetch {
    let key = format!("{scoped_q}\u{0}{lang_key}\u{0}{page}\u{0}{}", order.unwrap_or(""));
    if let Some((exp, p)) = raw_pages().guard().get(&key) {
        if *exp > now_ms() {
            return PageFetch::Page(RawPage { data: p.data.clone(), total: p.total, has_more: p.has_more });
        }
    }
    let mut url = format!(
        "/cards/search?q={}&page={}{}",
        sidecar::encode_uri_component(scoped_q),
        page,
        if multilingual { "&include_multilingual=true" } else { "" }
    );
    if let Some(o) = order {
        url.push_str(&format!("&order={o}"));
    }
    match st.scry.get_retried(&url, &crate::scryfall::ScryOpts::default(), 4).await {
        Ok(v) => {
            let value = RawPage {
                data: v
                    .as_ref()
                    .and_then(|v| v.get("data"))
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default(),
                total: v
                    .as_ref()
                    .and_then(|v| v.get("total_cards"))
                    .filter(|v| !v.is_null())
                    .and_then(|v| v.as_u64()),
                has_more: v
                    .as_ref()
                    .and_then(|v| v.get("has_more"))
                    .map(|v| truthy(v))
                    .unwrap_or(false),
            };
            let mut c = raw_pages().guard();
            c.insert(
                key,
                (now_ms() + RAW_PAGE_TTL_MS, RawPage { data: value.data.clone(), total: value.total, has_more: value.has_more }),
            );
            if c.len() > 400 {
                let now = now_ms();
                c.retain(|_, (exp, _)| *exp > now);
            }
            PageFetch::Page(value)
        }
        Err(e) if e.status == Some(404) || e.status == Some(422) => PageFetch::Mismatch,
        Err(e) => PageFetch::Failed(e.is_status(429)),
    }
}

/// `fetchWindow` — the [offset, offset+limit) window over the 175-card
/// pages, RAW cards (tryQuery normalizes on the way out).
pub(super) async fn fetch_window(
    st: &AppState,
    q: &str,
    lang_key: &str,
    code: &str,
    offset: i64,
    limit: i64,
    order: Option<&str>,
) -> Result<(Vec<Value>, Option<u64>), LiveErr> {
    let (scoped, multilingual) = lang_search(q, code);
    let mut page = offset.div_euclid(SCRY_PAGE_SIZE) + 1;
    let mut skip = offset.rem_euclid(SCRY_PAGE_SIZE) as usize;
    let mut out: Vec<Value> = Vec::new();
    let mut total: Option<u64> = None;
    while (out.len() as i64) < limit {
        let p = match scry_page_live(st, &scoped, lang_key, multilingual, page, order).await {
            PageFetch::Page(p) => p,
            PageFetch::Mismatch => return Ok((Vec::new(), None)),
            PageFetch::Failed(rl) => return Err(LiveErr(rl)),
        };
        if p.total.is_some() {
            total = p.total;
        }
        out.extend(p.data.into_iter().skip(skip));
        skip = 0;
        if !p.has_more {
            break;
        }
        page += 1;
    }
    out.truncate(limit as usize);
    Ok((out, total))
}

/// MVP standalone (no Node upstream): runSearch's raw-`q` leg for the
/// database/internet scopes (`if (cleanRaw)` block, scryfallApi.js) — the
/// Add Cards search box. In hybrid mode this leg proxies to Node (its
/// parser, shared/scryfallQuery.js, is not ported); with Node gone the
/// proxy answered 502 for every Add Cards search. Served here:
///   * upstream query: collq::walk_base's exact toScryfall subset when the
///     query is in its accepted subset, else the trimmed query VERBATIM —
///     Node's own sidecar-mode behaviour for queries its parser rejects
///     (Scryfall is the grammar authority). Known divergence: the Scrybox
///     `is:<type>` extension is not rewritten to `t:`;
///   * `(q)` language scoping + langSearch, fetchWindow over 175-card pages;
///   * 404/422 → [], 400 → INVALID_QUERY, 429 → rate limit, else 503
///     (Node's answerLocally fallback for data-backed queries is not ported);
///   * cacheCards, attachOwnedQty, mergeSearchPrices on scope=internet,
///     X-Total-Count / X-Source headers.
#[derive(Debug, Clone, PartialEq)]
pub struct RawQ {
    pub user_id: i64,
    pub q: String,
    pub internet: bool,
    pub lang: Option<String>,
    pub page: i64,
    pub limit: i64,
}

pub fn standalone_raw_q_plan(user_id: i64, raw_query: Option<&str>) -> Option<RawQ> {
    let pairs: Vec<(String, String)> = raw_query
        .map(|q| form_urlencoded::parse(q.as_bytes()).into_owned().collect())
        .unwrap_or_default();
    for k in ["name", "number", "set", "q", "scope", "lang", "prints", "image", "page", "limit"] {
        if pairs.iter().filter(|(kk, _)| kk == k).count() > 1 {
            return None;
        }
    }
    let first = |k: &str| pairs.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.clone());
    let q = first("q")?.trim().to_string();
    if q.is_empty() {
        return None;
    }
    let scope = first("scope").unwrap_or_else(|| "database".to_string());
    if scope == "collection"
        || first("prints").as_deref() == Some("1")
        || first("image").is_some_and(|s| !s.is_empty())
    {
        return None;
    }
    let page = parse_page(&first);
    let limit = parse_limit(&first, 250);
    Some(RawQ { user_id, q, internet: scope == "internet", lang: first("lang"), page, limit })
}

pub(super) async fn serve_raw_q_standalone(st: &AppState, pool: &Arc<DbPool>, rq: RawQ) -> Response {
    let lang_name = to_name(rq.lang.as_deref());
    // Upstream mode: a query the parser rejects is INVALID_QUERY without a
    // request (local-scryfall's parser via scryq decides).
    // analyze(cleanRaw): a QuerySyntaxError is INVALID_QUERY in upstream
    // mode; in sidecar mode the query rides verbatim (parsed = null).
    let parsed = match crate::scryq::analyze(&rq.q) {
        Ok(a) => Some(a),
        Err(_) if !st.local_scrayfall => return json_error(StatusCode::BAD_REQUEST, "INVALID_QUERY"),
        Err(_) => None,
    };
    // analyze(q).mode === 'local' (inside the ported leaf subset): the
    // card_cache answer — first in upstream mode for database scope when
    // the language has cached rows, and the fallback when the engine fails.
    let local_leaves: Option<crate::scryq::Node> = parsed.as_ref().filter(|a| a.local).map(|a| a.ast.clone());
    if let Some(leaves) = &local_leaves {
        if !st.local_scrayfall && !rq.internet {
            let pool2 = Arc::clone(pool);
            let ln = lang_name.clone();
            let has_lang = tokio::task::spawn_blocking(move || -> bool {
                pool2
                    .get()
                    .ok()
                    .and_then(|c| {
                        c.query_row("SELECT COUNT(*) AS n FROM card_cache WHERE language = ?", [ln], |r| r.get::<_, i64>(0)).ok()
                    })
                    .unwrap_or(0)
                    > 0
            })
            .await
            .unwrap_or(false);
            if has_lang {
                return raw_answer_locally(st, pool, &rq, leaves, &lang_name).await;
            }
        }
    }
    let (_code, scry_code) = lang_codes(rq.lang.as_deref());
    // `parsed ? toScryfall(parsed.ast) : cleanRaw`, parenthesised off-English.
    let upstream = parsed.as_ref().map(|a| crate::scryq::to_scryfall(&a.ast)).unwrap_or_else(|| rq.q.clone());
    let upstream = if scry_code == "en" { upstream } else { format!("({upstream})") };
    let (scoped, multilingual) = lang_search(&upstream, &scry_code);
    let offset = (rq.page - 1).saturating_mul(rq.limit);
    let mut page = offset.div_euclid(SCRY_PAGE_SIZE) + 1;
    let mut skip = offset.rem_euclid(SCRY_PAGE_SIZE) as usize;
    let mut raw: Vec<Value> = Vec::new();
    let mut total: Option<u64> = None;
    let mut empty = false;
    while (raw.len() as i64) < rq.limit {
        let url = format!(
            "/cards/search?q={}&page={}{}",
            sidecar::encode_uri_component(&scoped),
            page,
            if multilingual { "&include_multilingual=true" } else { "" }
        );
        match st.scry.get_retried(&url, &crate::scryfall::ScryOpts::default(), 4).await {
            Ok(Some(v)) => {
                if let Some(t) = v.get("total_cards").and_then(Value::as_u64) {
                    total = Some(t);
                }
                let data = v.get("data").and_then(Value::as_array).cloned().unwrap_or_default();
                raw.extend(data.into_iter().skip(skip));
                skip = 0;
                if !v.get("has_more").map(truthy).unwrap_or(false) {
                    break;
                }
                page += 1;
            }
            Ok(None) => {
                empty = true;
                break;
            }
            Err(e) if e.status == Some(404) || e.status == Some(422) => {
                empty = true;
                break;
            }
            Err(e) if e.status == Some(400) => {
                return json_error(StatusCode::BAD_REQUEST, "INVALID_QUERY");
            }
            Err(e) if local_leaves.is_some() => {
                // Upstream down: a data-backed query is answered from the
                // cache (checked before the 429 arm, exactly like Node).
                tracing::error!("Scryfall raw query failed: {}", e.message);
                // INFALLIBLE: the guard above (local_leaves.is_some()) guarantees the Some arm
                let leaves = local_leaves.as_ref().expect("local_leaves proven Some by guard");
                return raw_answer_locally(st, pool, &rq, leaves, &lang_name).await;
            }
            Err(e) if e.status == Some(429) => {
                return json_error(StatusCode::TOO_MANY_REQUESTS, "Rate limit exceeded");
            }
            Err(e) => {
                tracing::error!("Scryfall raw query failed: {}", e.message);
                return json_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Card API is having trouble. Try again in a moment.",
                );
            }
        }
    }
    if empty {
        raw.clear();
        total = None;
    }
    raw.truncate(rq.limit as usize);
    let maps: Vec<Map<String, Value>> = raw.iter().map(|r| sidecar::normalize_card(r, &lang_name)).collect();
    let pool2 = Arc::clone(pool);
    let user_id = rq.user_id;
    let cards = tokio::task::spawn_blocking(move || -> Result<Vec<Value>, String> {
        let conn = pool2.get().map_err(|e| e.to_string())?;
        if !maps.is_empty() {
            if let Err(e) = crate::card_cache::cache_normalized_cards(&conn, &maps) {
                return Err(e.to_string());
            }
        }
        let mut cards: Vec<Value> = maps.into_iter().map(Value::Object).collect();
        attach_owned_qty(&conn, &mut cards[..], user_id)?;
        Ok(cards)
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r);
    let mut cards = match cards {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("raw q search failed: {e}");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed");
        }
    };
    if rq.internet {
        merge_search_prices(st, pool, &mut cards).await;
    }
    let source = if st.local_scrayfall { "sidecar" } else { "scryfall" };
    let mut res = axum::response::IntoResponse::into_response((StatusCode::OK, axum::Json(Value::Array(cards))));
    let h = res.headers_mut();
    if let Some(t) = total {
        // INFALLIBLE: i64::to_string() is ASCII digits (optional leading '-'), always a legal header value
        h.insert("x-total-count", HeaderValue::from_str(&t.to_string()).expect("ascii integer header value"));
    }
    h.insert("x-source", HeaderValue::from_static(source));
    h.insert("access-control-expose-headers", HeaderValue::from_static("X-Total-Count, X-Source"));
    res
}

/// runSearch's raw-q `answerLocally` + the route tail: compileRawQuery
/// rows (parseCardRow), COUNT → meta.total, meta.source 'cache', the
/// floating stale refresh, then attachOwnedQty / mergeSearchPrices.
pub(super) async fn raw_answer_locally(
    st: &AppState,
    pool: &Arc<DbPool>,
    rq: &RawQ,
    ast: &crate::scryq::Node,
    lang_name: &str,
) -> Response {
    let offset = (rq.page - 1).saturating_mul(rq.limit);
    let (sql, params, count_sql, count_params) = match crate::scryq::compile_raw_query(ast, lang_name, rq.limit, offset) {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("raw q compile failed: {e}");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed");
        }
    };
    let pool2 = Arc::clone(pool);
    let user_id = rq.user_id;
    let built = tokio::task::spawn_blocking(move || -> Result<(Vec<Value>, Vec<Value>, Option<u64>), String> {
        let conn = pool2.get().map_err(|e| e.to_string())?;
        let rows = crate::decks_reads::rows_map(&conn, &sql, &params).map_err(|e| e.to_string())?;
        let n: Option<i64> = conn
            .query_row(&count_sql, rusqlite::params_from_iter(count_params.iter()), |r| r.get::<_, Option<i64>>(0))
            .map_err(|e| e.to_string())?;
        let now = now_ms();
        let stale: Vec<Value> = rows
            .iter()
            .filter(|r| is_stale_row(now, r))
            .map(|r| Value::Object(r.clone()))
            .collect();
        let mut cards: Vec<Value> = Vec::with_capacity(rows.len());
        for r in &rows {
            cards.push(Value::Object(crate::decks_reads::parse_card_row(r).map_err(|_| "bad card row".to_string())?));
        }
        attach_owned_qty(&conn, &mut cards[..], user_id)?;
        Ok((cards, stale, n.map(|n| n.max(0) as u64)))
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r);
    let (mut cards, stale, total) = match built {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("raw q local answer failed: {e}");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed");
        }
    };
    if st.stale_refresh && !stale.is_empty() {
        let st_bg = st.clone();
        tokio::spawn(async move { bulk_refresh_stale(&st_bg, &stale).await });
    }
    if rq.internet {
        merge_search_prices(st, pool, &mut cards).await;
    }
    let mut res = axum::response::IntoResponse::into_response((StatusCode::OK, axum::Json(Value::Array(cards))));
    let h = res.headers_mut();
    if let Some(t) = total {
        // INFALLIBLE: i64::to_string() is ASCII digits (optional leading '-'), always a legal header value
        h.insert("x-total-count", HeaderValue::from_str(&t.to_string()).expect("ascii integer header value"));
    }
    h.insert("x-source", HeaderValue::from_static("cache"));
    h.insert("access-control-expose-headers", HeaderValue::from_static("X-Total-Count, X-Source"));
    res
}

/// Marker extension: a Node-free internal re-dispatch of `/api/search`
/// (standalone_search) — the limiter already counted the outer request and
/// the canonical query never re-enters standalone_search.
#[derive(Clone, Copy, Debug)]
pub(crate) struct InternalSearch;


/// Node-free twin of the searchCards legs hybrid mode leaves to Node:
/// POST bodies the field gate cannot model, `prints=1` (scanner
/// allPrints), `image` (cvScan.scoreCards ranking), repeated query keys.
/// The merged query is reduced to the canonical single-valued GET query
/// Node's code effectively reads, which the native GET planner then
/// answers through an internal re-dispatch; prints and image wrap it.
#[expect(clippy::too_many_arguments, reason = "request-scoped args forwarded verbatim from handle()'s POST/GET q leg; a params struct would only rename the same fields (tracked alongside the lane's SB010 cleanups)")]
pub(super) async fn standalone_search(
    st: &AppState,
    pool: &Arc<DbPool>,
    user_id: i64,
    is_post: bool,
    raw_query: Option<&str>,
    body: Option<&Map<String, Value>>,
    headers: &HeaderMap,
    cc: ConnectInfo<std::net::SocketAddr>,
) -> Response {
    let m = merged_query(raw_query, body);
    let get = |k: &str| m.get(k);
    let str_of = |k: &str| match get(k) {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    };
    let q = str_of("q").unwrap_or_default();
    let scope = str_of("scope");
    let coll_q = scope.as_deref() == Some("collection") && !q.trim().is_empty();
    // runSearch's `(x || '').trim()` / parseSetList `.split` on a truthy
    // non-string throws inside the route try → generic 500.
    let truthy_non_string = |k: &str| match get(k) {
        None | Some(Value::String(_)) => false,
        Some(v) => truthy(v),
    };
    if !coll_q {
        let mut crashers = vec!["name", "number"];
        if q.trim().is_empty() {
            crashers.push("set");
        }
        if crashers.iter().any(|k| truthy_non_string(k)) {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed");
        }
    }
    let image = str_of("image").filter(|s| !s.is_empty());
    let cropped = get("cropped").map(truthy).unwrap_or(false);
    let prints_is_1 = str_of("prints").as_deref() == Some("1");
    let lang: Option<String> = get("lang").filter(|v| truthy(v)).map(crate::precons::js_string);

    // Canonical single-valued query (qs-array keys reduce exactly as Node
    // reads them: name/number/set crashed above, q/scope/count/snapshot
    // must be strings, page/limit/lang are String()-coerced).
    let canonical = {
        let mut ser = form_urlencoded::Serializer::new(String::new());
        for k in ["name", "number", "set", "q", "scope", "count", "snapshot"] {
            if let Some(v) = str_of(k) {
                ser.append_pair(k, &v);
            }
        }
        if let Some(l) = &lang {
            ser.append_pair("lang", l);
        }
        for k in ["page", "limit"] {
            match get(k) {
                None | Some(Value::Null) => {}
                Some(v) => {
                    ser.append_pair(k, &crate::precons::js_string(v));
                }
            }
        }
    ser.finish()
    };

    let lang_name = to_name(lang.as_deref());
    let page = parse_page(|k| get(k).map(crate::precons::js_string));
    let limit = parse_limit(|k| get(k).map(crate::precons::js_string), if coll_q { 2000 } else { 250 });
    let inm = if is_post { None } else { headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).map(str::to_string) };
    let ae = headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).map(str::to_string);

    // allPrints leg (`allPrints && cleanName && scope !== 'collection'`,
    // only reached when no raw q took the request first).
    let clean_name = str_of("name").unwrap_or_default().trim().to_string();
    if prints_is_1 && q.trim().is_empty() && !clean_name.is_empty() && scope.as_deref() != Some("collection") {
        let set_list: Vec<String> = str_of("set")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let pq = if set_list.is_empty() {
            format!("!\"{clean_name}\" unique:prints -is:digital")
        } else {
            let scry_set = if set_list.len() == 1 {
                format!("set:{}", set_list[0])
            } else {
                format!("({})", set_list.iter().map(|s| format!("set:{s}")).collect::<Vec<_>>().join(" or "))
            };
            format!("!\"{clean_name}\" {scry_set} unique:prints -is:digital")
        };
        let code = lang_codes(lang.as_deref()).1;
        let offset = (page - 1).saturating_mul(limit);
        if let Ok((raw, total)) =
            fetch_window(st, &pq, lang.as_deref().unwrap_or(""), &code, offset, limit, None).await
        {
            if !raw.is_empty() {
                let maps: Vec<Map<String, Value>> = raw.iter().map(|r| sidecar::normalize_card(r, &lang_name)).collect();
                let internet = scope.as_deref() == Some("internet");
                let source = if st.local_scrayfall { "sidecar" } else { "scryfall" };
                let res = finish_live_cards(st, pool, maps, true, total, Some(source), user_id, internet, image.as_deref(), cropped, &lang_name).await;
                return express_json(res, inm.as_deref(), ae.as_deref());
            }
        }
        // No exact-name match / error — fall through to the normal search.
    }

    // Re-dispatch the canonical GET through the native planner.
    let mut rb = axum::http::Request::builder()
        .method(Method::GET)
        .uri(if canonical.is_empty() { "/api/search".to_string() } else { format!("/api/search?{canonical}") });
    for (k, v) in headers.iter() {
        if k == header::CONTENT_LENGTH || k == header::CONTENT_TYPE || k == header::TRANSFER_ENCODING {
            continue;
        }
        if (is_post || image.is_some()) && k == header::IF_NONE_MATCH {
            continue;
        }
        if image.is_some() && k == header::ACCEPT_ENCODING {
            continue;
        }
        rb = rb.header(k, v);
    }
    let mut req = rb.body(Body::empty()).unwrap_or_else(|_| Request::new(Body::empty()));
    req.extensions_mut().insert(InternalSearch);
    let res = handle_boxed(st.clone(), cc, req).await;
    match image {
        Some(img) => rank_response(res, &img, cropped, &lang_name, inm.as_deref(), ae.as_deref()).await,
        None => res,
    }
}

/// Type-erased GET re-dispatch into `handle` (breaks the async recursion
/// cycle: standalone_search awaits a declared `dyn Future + Send`).
pub(super) fn handle_boxed(
    st: AppState,
    cc: ConnectInfo<std::net::SocketAddr>,
    req: Request,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>> {
    Box::pin(handle(Method::GET, State(st), cc, req))
}

/// A finished card list as Node's route emits it after runSearch: cvScan
/// ranking (image), attachOwnedQty, mergeSearchPrices on scope=internet,
/// X-Total-Count / X-Source headers. `cache` = runSearch's cacheCards.
#[expect(clippy::too_many_arguments, reason = "the live-merge response assembly mirrors runSearch's cacheCards/price/total pipeline one arg per Node variable; reordering into structs obscures the Node parity mapping")]
pub(super) async fn finish_live_cards(
    st: &AppState,
    pool: &Arc<DbPool>,
    maps: Vec<Map<String, Value>>,
    cache: bool,
    total: Option<u64>,
    source: Option<&'static str>,
    user_id: i64,
    internet: bool,
    image: Option<&str>,
    cropped: bool,
    lang_name: &str,
) -> Result<(Vec<Value>, Option<u64>, Option<&'static str>), Response> {
    let pool2 = Arc::clone(pool);
    let mut cards: Vec<Value> = if cache && !maps.is_empty() {
        let maps2 = maps.clone();
        let wrote = tokio::task::spawn_blocking(move || -> Result<(), String> {
            let conn = pool2.get().map_err(|e| e.to_string())?;
            crate::card_cache::cache_normalized_cards(&conn, &maps2).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r);
        if let Err(e) = wrote {
            tracing::error!("search cacheCards failed: {e}");
            return Err(json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed"));
        }
        maps.into_iter().map(Value::Object).collect()
    } else {
        maps.into_iter().map(Value::Object).collect()
    };
    if let Some(img) = image {
        cards = score_image(cards, img, cropped, lang_name).await;
    }
    let pool3 = Arc::clone(pool);
    let attached = tokio::task::spawn_blocking(move || -> Result<Vec<Value>, String> {
        let conn = pool3.get().map_err(|e| e.to_string())?;
        attach_owned_qty(&conn, &mut cards[..], user_id)?;
        Ok(cards)
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r);
    let mut cards = match attached {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("search attachOwnedQty failed: {e}");
            return Err(json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed"));
        }
    };
    if internet {
        merge_search_prices(st, pool, &mut cards).await;
    }
    Ok((cards, total, source))
}

/// res.json for a finished card list: headers set before send, Express's
/// default weak ETag, conditional 304 on GET, compression() gzip.
pub(super) fn express_json(
    built: Result<(Vec<Value>, Option<u64>, Option<&'static str>), Response>,
    inm: Option<&str>,
    ae: Option<&str>,
) -> Response {
    let (cards, total, source) = match built {
        Ok(v) => v,
        Err(res) => return res,
    };
    let body = serde_json::to_vec(&Value::Array(cards)).unwrap_or_else(|_| b"[]".to_vec());
    let mut extra: Vec<(&'static str, String)> = Vec::new();
    if let Some(t) = total {
        extra.push(("x-total-count", t.to_string()));
        extra.push(("access-control-expose-headers", "X-Total-Count".into()));
    }
    if let Some(src) = source {
        extra.retain(|(k, _)| *k != "access-control-expose-headers");
        extra.push(("x-source", src.to_string()));
        extra.push(("access-control-expose-headers", "X-Total-Count, X-Source".into()));
    }
    emit_json(StatusCode::OK, body, extra, inm, ae)
}

pub(super) fn emit_json(
    status: StatusCode,
    body: Vec<u8>,
    extra: Vec<(&'static str, String)>,
    inm: Option<&str>,
    ae: Option<&str>,
) -> Response {
    let tag = body_etag(&body);
    let mut b = Response::builder().status(status);
    for (k, v) in &extra {
        if let Ok(h) = HeaderValue::from_str(v) {
            b = b.header(*k, h);
        }
    }
    if status == StatusCode::OK && etag_matches(inm, &tag) {
        // INFALLIBLE: headers above are inserted from validated values only, so the builder chain is in Ok state
        return b.status(StatusCode::NOT_MODIFIED).header(header::ETAG, tag).body(Body::empty()).expect("response builder in Ok state");
    }
    b = b
        .header(header::CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"))
        .header(header::ETAG, tag);
    if wants_encoding(ae, "gzip", body.len()) {
        let gz = gzip_bytes(&body);
        return b
            .header(header::CONTENT_ENCODING, "gzip")
            .header(header::VARY, "Accept-Encoding")
            .body(Body::from(gz))
            // INFALLIBLE: headers above are inserted from validated/static values only, so the builder chain is in Ok state
            .expect("response builder in Ok state");
    }
    // INFALLIBLE: headers above are inserted from validated/static values only, so the builder chain is in Ok state
    b.body(Body::from(body)).expect("response builder in Ok state")
}

/// `image.replace(/^data:image\/\w+;base64,/, '')` → Buffer → scoreCards.
pub(super) async fn score_image(cards: Vec<Value>, image: &str, cropped: bool, lang_name: &str) -> Vec<Value> {
    let b64 = strip_data_url(image);
    if b64.is_empty() {
        return cards;
    }
    let buf = crate::cvscan::node_base64_decode(b64);
    let lang = lang_name.to_string();
    let fallback = cards.clone();
    tokio::task::spawn_blocking(move || crate::cvscan::score_cards(&buf, "mtg", cards, &lang, cropped))
        .await
        .unwrap_or(fallback)
}

pub(super) fn strip_data_url(image: &str) -> &str {
    if let Some(rest) = image.strip_prefix("data:image/") {
        let word = rest.bytes().take_while(|b| b.is_ascii_alphanumeric() || *b == b'_').count();
        if word > 0 {
            if let Some(tail) = rest[word..].strip_prefix(";base64,") {
                return tail;
            }
        }
    }
    image
}

/// Image ranking over an already-built native search answer: re-order the
/// 200 JSON array (owned_qty stays last — Node attaches it after ranking)
/// and re-emit with a fresh ETag / gzip / conditional answer.
pub(super) async fn rank_response(
    res: Response,
    image: &str,
    cropped: bool,
    lang_name: &str,
    inm: Option<&str>,
    ae: Option<&str>,
) -> Response {
    if res.status() != StatusCode::OK || res.headers().contains_key(header::CONTENT_ENCODING) {
        return res;
    }
    let (parts, body) = res.into_parts();
    let bytes = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(b) => b,
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed"),
    };
    let cards = match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Array(a)) if a.len() > 1 => a,
        _ => return Response::from_parts(parts, Body::from(bytes)),
    };
    let ranked = score_image(cards, image, cropped, lang_name).await;
    let body = serde_json::to_vec(&Value::Array(ranked)).unwrap_or_else(|_| b"[]".to_vec());
    let mut extra: Vec<(&'static str, String)> = Vec::new();
    for k in ["x-total-count", "x-source", "x-catalog-complete", "x-catalog-upstream-total", "x-catalog-cache", "x-catalog-snapshot", "access-control-expose-headers"] {
        if let Some(v) = parts.headers.get(k).and_then(|v| v.to_str().ok()) {
            extra.push((k, v.to_string()));
        }
    }
    emit_json(StatusCode::OK, body, extra, inm, ae)
}

/// The merge block's `tryQuery`: a window, normalized, with the catch
/// rules. `meta` is meta.total — only the broad query's non-null total
/// reaches it (the specific set+cn probe would report its own tiny count),
/// and an errored/404 window leaves it untouched.
#[expect(clippy::too_many_arguments, reason = "one arg per scryGetRetried request component, kept flat to mirror Node's liveMerge call site; three call sites pass the same positional shape")]
pub(super) async fn try_query_live(
    st: &AppState,
    q: &str,
    lang_key: &str,
    code: &str,
    lang_name: &str,
    off: i64,
    limit: i64,
    order: Option<&str>,
    broad_q: &Option<String>,
    meta: &mut Option<u64>,
) -> Result<Vec<Map<String, Value>>, LiveErr> {
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let (raw, total) = fetch_window(st, q, lang_key, code, off, limit, order).await?;
    if broad_q.as_deref() == Some(q) && total.is_some() {
        *meta = total;
    }
    Ok(raw.iter().map(|r| sidecar::normalize_card(r, lang_name)).collect())
}

/// id of a normalized card, as the JS dedup/sort sees it (`c.id`).
pub(super) fn card_id_of(c: &Map<String, Value>) -> String {
    c.get("id").map(|v| crate::precons::js_string(v)).unwrap_or_default()
}

pub struct LiveOutcome {
    pub cards: Vec<Value>,
    pub total: Option<u64>,
    pub source: &'static str,
    /// Whether the caller must cacheCards() the subset: Node writes on the
    /// success path only — never for the merged-empty cache answer nor for
    /// the catch fallback's rows.
    pub cache: bool,
}

/// The merge block itself. `meta` (meta.total) is threaded through so the
/// caller's error path still sees the total a successful broad fetch
/// reported before a later window threw, like Node's shared `meta`.
pub(super) async fn live_merge(
    st: &AppState,
    p: &SearchQuery,
    meta: &mut Option<u64>,
) -> Result<LiveOutcome, LiveErr> {
    let set_list: Vec<String> =
        p.set.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    let scry_set = if set_list.len() == 1 {
        format!("set:{}", set_list[0])
    } else {
        format!("({})", set_list.iter().map(|s| format!("set:{s}")).collect::<Vec<_>>().join(" or "))
    };
    // `cleanNumber.replace(/^0+/, '') || cleanNumber`
    let stripped = {
        let t = p.number.trim_start_matches('0').to_string();
        if t.is_empty() {
            p.number.clone()
        } else {
            t
        }
    };
    let specific: Option<String> = if !set_list.is_empty() && !stripped.is_empty() {
        Some(format!("{scry_set} cn:{stripped}"))
    } else if !p.name.is_empty() && !stripped.is_empty() {
        Some(format!("{} cn:{stripped}", p.name))
    } else {
        None
    };
    let set_constraint = if !set_list.is_empty() { format!(" {scry_set}") } else { String::new() };
    let broad: Option<String> = if !p.name.is_empty() {
        Some(format!("{}{set_constraint}{LIVE_PRINTS}", p.name))
    } else if !set_list.is_empty() {
        Some(format!("{scry_set}{LIVE_PRINTS}"))
    } else {
        None
    };
    // Last resort: first word only ("Adamant" from "Adamant Will").
    let first_word = sidecar::first_word(&p.name).to_string();
    let fallback: Option<String> = if !first_word.is_empty() && first_word != p.name {
        Some(format!("{first_word}{set_constraint}{LIVE_PRINTS}"))
    } else {
        None
    };
    // A set browse pages by collector number; a name search keeps Scryfall's
    // relevance order so the typed card stays on page 1.
    let order: Option<&str> =
        if p.name.is_empty() && !set_list.is_empty() { Some("set") } else { None };
    let code = lang_codes(p.lang.as_deref()).1;
    let lang_key = p.lang.as_deref().unwrap_or("");
    let offset = (p.page - 1).saturating_mul(p.limit);

    let mut exact: Vec<Map<String, Value>> = Vec::new();
    if p.page == 1 {
        if let Some(sq) = &specific {
            exact =
                try_query_live(st, sq, lang_key, &code, &p.lang_name, 0, p.limit, order, &broad, meta)
                    .await?;
        }
    }
    // A set + collector number identifies ONE card: pairing it with the
    // broad set browse would bury it, so the browse only runs as a fallback.
    let number_pinned = p.name.is_empty() && !stripped.is_empty() && !exact.is_empty();
    let mut broad_cards: Vec<Map<String, Value>> = Vec::new();
    if !number_pinned {
        if let Some(bq) = &broad {
            if specific.as_deref() != Some(bq.as_str()) {
                broad_cards = try_query_live(
                    st, bq, lang_key, &code, &p.lang_name, offset, p.limit, order, &broad, meta,
                )
                .await?;
            }
        }
    }
    if number_pinned {
        *meta = Some(exact.len() as u64);
    }
    if exact.is_empty() && broad_cards.is_empty() {
        if let Some(fq) = &fallback {
            broad_cards = try_query_live(
                st, fq, lang_key, &code, &p.lang_name, offset, p.limit, order, &broad, meta,
            )
            .await?;
        }
    }
    // `merged = [...exact, ...broad.filter(c => !seen.has(c.id))]` — `seen`
    // is built from exact ONLY and never extended during the filter (broad
    // rows duplicating each other survive; Node's filter closes over the
    // exact set).
    let seen: std::collections::HashSet<String> = exact.iter().map(card_id_of).collect();
    let mut merged: Vec<Map<String, Value>> = exact.clone();
    merged.extend(broad_cards.into_iter().filter(|c| !seen.contains(&card_id_of(c))));
    if merged.is_empty() {
        // Node returns `localResults.map(parseCardRow)` — [] for both scopes
        // that can reach this leg (database answered nothing from the cache,
        // internet never queried it). An empty result IS the answer.
        return Ok(LiveOutcome { cards: Vec::new(), total: *meta, source: "cache", cache: false });
    }
    let mut cards: Vec<Value> =
        merged.into_iter().take(p.limit as usize).map(Value::Object).collect();
    if !p.name.is_empty() || !stripped.is_empty() {
        // Stable sort (V8's sort is stable; Rust's sort_by is too): exact
        // matches first, then alternatives by `parseInt(number, 10) || 0`.
        let exact_ids: std::collections::HashSet<String> = exact.iter().map(card_id_of).collect();
        cards.sort_by(|a, b| {
            let rank = |c: &Value| {
                if c.as_object().map(card_id_of).map(|id| exact_ids.contains(&id)).unwrap_or(false)
                {
                    0
                } else {
                    1
                }
            };
            let num = |c: &Value| {
                c.as_object()
                    .and_then(|m| m.get("number"))
                    .and_then(|v| v.as_str())
                    .and_then(js_parse_int)
                    .unwrap_or(0)
            };
            rank(a).cmp(&rank(b)).then(num(a).cmp(&num(b)))
        });
    }
    Ok(LiveOutcome { cards, total: *meta, source: "scryfall", cache: true })
}

/// The merge catch's scope=internet fallback: `await queryLocal()` rows in
/// parseCardRow shape (owned_qty is attached by the caller, as the route
/// does for every non-collection response).
pub(super) fn query_local_rows(pool: &DbPool, p: &SearchQuery) -> Result<Vec<Value>, String> {
    let conn = pool.get().map_err(|e| e.to_string())?;
    let (sql, params) = local_cache_query(p, None);
    let mut stmt = conn.prepare_cached(&sql).map_err(|e| e.to_string())?;
    let mut rows =
        stmt.query(rusqlite::params_from_iter(params.iter())).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        out.push(Value::Object(row_to_object(row)?));
    }
    Ok(out)
}
