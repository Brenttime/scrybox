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
use crate::util::{js_parse_int, json_error, now_ms};
use crate::{
    collection::{body_etag, etag_matches, gzip_bytes, truthy, wants_encoding},
    db::DbPool,
    sidecar, AppState,
};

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
    /// true = the post-retry failure was a 429 (Node: `RATE_LIMIT_EXCEEDED`).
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
        Some(json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Rate limit exceeded",
        ))
    } else if e == LIVE_UNAVAILABLE {
        Some(json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Card API is having trouble. Try again in a moment.",
        ))
    } else {
        None
    }
}

/// `langSearch(q, lang)`: English adds nothing (the old query string stays
/// byte-identical); anything else appends ` lang:code` and requires
/// `include_multilingual`.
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

/// One language-scoped upstream search: the `langSearch` output plus the
/// cache-key language and the optional Scryfall `order`.
pub(super) struct ScopedQuery<'a> {
    pub(super) q: &'a str,
    pub(super) multilingual: bool,
    pub(super) lang_key: &'a str,
    pub(super) order: Option<&'a str>,
}

/// `/cards/search?q=…&page=N[&include_multilingual=true]` (no `order`).
fn search_url(sq: &ScopedQuery<'_>, page: i64) -> String {
    format!(
        "/cards/search?q={}&page={}{}",
        sidecar::encode_uri_component(sq.q),
        page,
        if sq.multilingual {
            "&include_multilingual=true"
        } else {
            ""
        }
    )
}

/// The page fields of a Scryfall search answer (`Ok(None)` reads as empty).
fn raw_page_of(v: Option<&Value>) -> RawPage {
    RawPage {
        data: v
            .and_then(|v| v.get("data"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        total: v
            .and_then(|v| v.get("total_cards"))
            .filter(|v| !v.is_null())
            .and_then(Value::as_u64),
        has_more: v.and_then(|v| v.get("has_more")).is_some_and(truthy),
    }
}

/// `scryPage` — one /cards/search page through the shared Scry client.
/// Node builds `/cards/search?q=…&page=N[&include_multilingual=true][&order=…]`
/// relative to `SCRYFALL_BASE_URL` and lets scryUrl swap to the sidecar; the
/// Scry client's `resolve` performs the same swap for a relative path.
pub(super) async fn scry_page_live(st: &AppState, sq: &ScopedQuery<'_>, page: i64) -> PageFetch {
    let key = format!(
        "{}\u{0}{}\u{0}{page}\u{0}{}",
        sq.q,
        sq.lang_key,
        sq.order.unwrap_or("")
    );
    if let Some((exp, p)) = raw_pages().guard().get(&key) {
        if *exp > now_ms() {
            return PageFetch::Page(RawPage {
                data: p.data.clone(),
                total: p.total,
                has_more: p.has_more,
            });
        }
    }
    let mut url = search_url(sq, page);
    if let Some(o) = sq.order {
        url.push_str("&order=");
        url.push_str(o);
    }
    match st
        .scry
        .get_retried(&url, &crate::scryfall::ScryOpts::default(), 4)
        .await
    {
        Ok(v) => {
            let value = raw_page_of(v.as_ref());
            let mut c = raw_pages().guard();
            c.insert(
                key,
                (
                    now_ms() + RAW_PAGE_TTL_MS,
                    RawPage {
                        data: value.data.clone(),
                        total: value.total,
                        has_more: value.has_more,
                    },
                ),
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

/// A `fetchWindow` request before language scoping: the raw query, its
/// cache-key language, the Scryfall language code and the optional order.
pub(super) struct WindowQuery<'a> {
    pub(super) q: &'a str,
    pub(super) lang_key: &'a str,
    pub(super) code: &'a str,
    pub(super) order: Option<&'a str>,
}

/// `fetchWindow` — the [offset, offset+limit) window over the 175-card
/// pages, RAW cards (tryQuery normalizes on the way out).
pub(super) async fn fetch_window(
    st: &AppState,
    wq: &WindowQuery<'_>,
    offset: i64,
    limit: i64,
) -> Result<(Vec<Value>, Option<u64>), LiveErr> {
    let (scoped, multilingual) = lang_search(wq.q, wq.code);
    let sq = ScopedQuery {
        q: &scoped,
        multilingual,
        lang_key: wq.lang_key,
        order: wq.order,
    };
    let mut page = offset.div_euclid(SCRY_PAGE_SIZE) + 1;
    let mut skip = offset.rem_euclid(SCRY_PAGE_SIZE) as usize;
    let mut out: Vec<Value> = Vec::new();
    let mut total: Option<u64> = None;
    while (out.len() as i64) < limit {
        let p = match scry_page_live(st, &sq, page).await {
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
///   * upstream query: `collq::walk_base`'s exact toScryfall subset when the
///     query is in its accepted subset, else the trimmed query VERBATIM —
///     Node's own sidecar-mode behaviour for queries its parser rejects
///     (Scryfall is the grammar authority). Known divergence: the Scrybox
///     `is:<type>` extension is not rewritten to `t:`;
///   * `(q)` language scoping + langSearch, fetchWindow over 175-card pages;
///   * 404/422 → [], 400 → `INVALID_QUERY`, 429 → rate limit, else 503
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
    for k in [
        "name", "number", "set", "q", "scope", "lang", "prints", "image", "page", "limit",
    ] {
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
    let page = parse_page(first);
    let limit = parse_limit(first, 250);
    Some(RawQ {
        user_id,
        q,
        internet: scope == "internet",
        lang: first("lang"),
        page,
        limit,
    })
}

/// Whether `card_cache` holds any row in `lang_name` (pool or query
/// failures read as "no").
async fn cache_has_language(pool: &Arc<DbPool>, lang_name: String) -> bool {
    let pool2 = Arc::clone(pool);
    tokio::task::spawn_blocking(move || -> bool {
        pool2
            .get()
            .ok()
            .and_then(|c| {
                c.query_row(
                    "SELECT COUNT(*) AS n FROM card_cache WHERE language = ?",
                    [lang_name],
                    |r| r.get::<_, i64>(0),
                )
                .ok()
            })
            .unwrap_or(0)
            > 0
    })
    .await
    .unwrap_or(false)
}

/// The raw-`q` page walk: the cards in the requested window and the
/// upstream total (an empty/404/422 answer is `([], None)`), or the first
/// real upstream failure.
async fn fetch_raw_window(
    st: &AppState,
    sq: &ScopedQuery<'_>,
    offset: i64,
    limit: i64,
) -> Result<(Vec<Value>, Option<u64>), crate::scryfall::ScryError> {
    let mut page = offset.div_euclid(SCRY_PAGE_SIZE) + 1;
    let mut skip = offset.rem_euclid(SCRY_PAGE_SIZE) as usize;
    let mut raw: Vec<Value> = Vec::new();
    let mut total: Option<u64> = None;
    while (raw.len() as i64) < limit {
        let url = search_url(sq, page);
        match st
            .scry
            .get_retried(&url, &crate::scryfall::ScryOpts::default(), 4)
            .await
        {
            Ok(Some(v)) => {
                if let Some(t) = v.get("total_cards").and_then(Value::as_u64) {
                    total = Some(t);
                }
                let page_cards = v
                    .get("data")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                raw.extend(page_cards.into_iter().skip(skip));
                skip = 0;
                if !v.get("has_more").is_some_and(truthy) {
                    break;
                }
                page += 1;
            }
            Ok(None) => return Ok((Vec::new(), None)),
            Err(e) if e.status == Some(404) || e.status == Some(422) => {
                return Ok((Vec::new(), None))
            }
            Err(e) => return Err(e),
        }
    }
    raw.truncate(limit as usize);
    Ok((raw, total))
}

/// The raw-`q` catch ladder for a real upstream failure: 400 →
/// `INVALID_QUERY`; a data-backed query falls back to the cache (checked
/// before the 429 arm, exactly like Node); 429 → rate limit; else 503.
async fn raw_failure_response(
    st: &AppState,
    pool: &Arc<DbPool>,
    rq: &RawQ,
    local_leaves: Option<&crate::scryq::Node>,
    e: &crate::scryfall::ScryError,
) -> Response {
    if e.status == Some(400) {
        return json_error(StatusCode::BAD_REQUEST, "INVALID_QUERY");
    }
    if let Some(leaves) = local_leaves {
        tracing::error!("Scryfall raw query failed: {}", e.message);
        return raw_answer_locally(st, pool, rq, leaves, &to_name(rq.lang.as_deref())).await;
    }
    if e.status == Some(429) {
        return json_error(StatusCode::TOO_MANY_REQUESTS, "Rate limit exceeded");
    }
    tracing::error!("Scryfall raw query failed: {}", e.message);
    json_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Card API is having trouble. Try again in a moment.",
    )
}

/// cacheCards (non-empty only) then attachOwnedQty, off the runtime.
async fn cache_and_attach(
    pool: &Arc<DbPool>,
    maps: Vec<Map<String, Value>>,
    user_id: i64,
) -> Result<Vec<Value>, String> {
    let pool2 = Arc::clone(pool);
    tokio::task::spawn_blocking(move || -> Result<Vec<Value>, String> {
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
    .and_then(|r| r)
}

/// The raw-`q` 200 answer: the card array plus X-Total-Count / X-Source.
fn raw_cards_response(cards: Vec<Value>, total: Option<u64>, source: &'static str) -> Response {
    let mut res = axum::response::IntoResponse::into_response((
        StatusCode::OK,
        axum::Json(Value::Array(cards)),
    ));
    let h = res.headers_mut();
    if let Some(t) = total {
        // INFALLIBLE: i64::to_string() is ASCII digits (optional leading '-'), always a legal header value
        h.insert(
            "x-total-count",
            HeaderValue::from_str(&t.to_string()).expect("ascii integer header value"),
        );
    }
    h.insert("x-source", HeaderValue::from_static(source));
    h.insert(
        "access-control-expose-headers",
        HeaderValue::from_static("X-Total-Count, X-Source"),
    );
    res
}

pub(super) async fn serve_raw_q_standalone(
    st: &AppState,
    pool: &Arc<DbPool>,
    rq: RawQ,
) -> Response {
    let lang_name = to_name(rq.lang.as_deref());
    // Upstream mode: a query the parser rejects is INVALID_QUERY without a
    // request (local-scryfall's parser via scryq decides).
    // analyze(cleanRaw): a QuerySyntaxError is INVALID_QUERY in upstream
    // mode; in sidecar mode the query rides verbatim (parsed = null).
    let parsed = crate::scryq::analyze(&rq.q).ok();
    if parsed.is_none() && !st.local_scrayfall {
        return json_error(StatusCode::BAD_REQUEST, "INVALID_QUERY");
    }
    // analyze(q).mode === 'local' (inside the ported leaf subset): the
    // card_cache answer — first in upstream mode for database scope when
    // the language has cached rows, and the fallback when the engine fails.
    let local_leaves: Option<crate::scryq::Node> =
        parsed.as_ref().filter(|a| a.local).map(|a| a.ast.clone());
    if let Some(leaves) = &local_leaves {
        if !st.local_scrayfall && !rq.internet && cache_has_language(pool, lang_name.clone()).await
        {
            return raw_answer_locally(st, pool, &rq, leaves, &lang_name).await;
        }
    }
    let (_code, scry_code) = lang_codes(rq.lang.as_deref());
    // `parsed ? toScryfall(parsed.ast) : cleanRaw`, parenthesised off-English.
    let upstream = parsed
        .as_ref()
        .map_or_else(|| rq.q.clone(), |a| crate::scryq::to_scryfall(&a.ast));
    let upstream = if scry_code == "en" {
        upstream
    } else {
        format!("({upstream})")
    };
    let (scoped, multilingual) = lang_search(&upstream, &scry_code);
    let sq = ScopedQuery {
        q: &scoped,
        multilingual,
        lang_key: "",
        order: None,
    };
    let offset = (rq.page - 1).saturating_mul(rq.limit);
    let (raw, total) = match fetch_raw_window(st, &sq, offset, rq.limit).await {
        Ok(v) => v,
        Err(e) => return raw_failure_response(st, pool, &rq, local_leaves.as_ref(), &e).await,
    };
    let maps: Vec<Map<String, Value>> = raw
        .iter()
        .map(|r| sidecar::normalize_card(r, &lang_name))
        .collect();
    let mut cards = match cache_and_attach(pool, maps, rq.user_id).await {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("raw q search failed: {e}");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed");
        }
    };
    if rq.internet {
        merge_search_prices(st, pool, &mut cards).await;
    }
    let source = if st.local_scrayfall {
        "sidecar"
    } else {
        "scryfall"
    };
    raw_cards_response(cards, total, source)
}

/// compileRawQuery's output: page SQL + params, COUNT SQL + params.
type CompiledRaw = (
    String,
    Vec<rusqlite::types::Value>,
    String,
    Vec<rusqlite::types::Value>,
);

/// The local raw-`q` answer: parsed cards (with `owned_qty`), the stale raw
/// rows for the background refresh, and the COUNT total.
type LocalAnswer = (Vec<Value>, Vec<Value>, Option<u64>);

/// Runs the compiled raw query on a pooled connection (blocking).
fn build_local_answer(
    pool: &DbPool,
    compiled: &CompiledRaw,
    user_id: i64,
) -> Result<LocalAnswer, String> {
    let (sql, params, count_sql, count_params) = compiled;
    let conn = pool.get().map_err(|e| e.to_string())?;
    let rows = crate::decks_reads::rows_map(&conn, sql, params).map_err(|e| e.to_string())?;
    let n: Option<i64> = conn
        .query_row(
            count_sql,
            rusqlite::params_from_iter(count_params.iter()),
            |r| r.get::<_, Option<i64>>(0),
        )
        .map_err(|e| e.to_string())?;
    let now = now_ms();
    let stale: Vec<Value> = rows
        .iter()
        .filter(|r| is_stale_row(now, r))
        .map(|r| Value::Object(r.clone()))
        .collect();
    let mut cards: Vec<Value> = Vec::with_capacity(rows.len());
    for r in &rows {
        // The parse error detail is deliberately not surfaced: the caller
        // logs one fixed reason and answers the generic 500.
        let Ok(card) = crate::decks_reads::parse_card_row(r) else {
            return Err("bad card row".to_string());
        };
        cards.push(Value::Object(card));
    }
    attach_owned_qty(&conn, &mut cards[..], user_id)?;
    Ok((cards, stale, n.map(|n| n.max(0) as u64)))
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
    let compiled: CompiledRaw =
        match crate::scryq::compile_raw_query(ast, lang_name, rq.limit, offset) {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("raw q compile failed: {e}");
                return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed");
            }
        };
    let pool2 = Arc::clone(pool);
    let user_id = rq.user_id;
    let built = tokio::task::spawn_blocking(move || build_local_answer(&pool2, &compiled, user_id))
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
    raw_cards_response(cards, total, "cache")
}

/// Marker extension: a Node-free internal re-dispatch of `/api/search`
/// (`standalone_search`) — the limiter already counted the outer request and
/// the canonical query never re-enters `standalone_search`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct InternalSearch;

/// The string value of merged-query key `k` (non-strings read as absent).
fn str_of(m: &Map<String, Value>, k: &str) -> Option<String> {
    match m.get(k) {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

/// runSearch's `(x || '').trim()` / parseSetList `.split` on a truthy
/// non-string throws inside the route try → generic 500.
fn crashes_on_non_string(m: &Map<String, Value>, q: &str) -> bool {
    let truthy_non_string = |k: &str| match m.get(k) {
        None | Some(Value::String(_)) => false,
        Some(v) => truthy(v),
    };
    let mut crashers = vec!["name", "number"];
    if q.trim().is_empty() {
        crashers.push("set");
    }
    crashers.iter().any(|k| truthy_non_string(k))
}

/// Canonical single-valued query (qs-array keys reduce exactly as Node
/// reads them: name/number/set crashed above, q/scope/count/snapshot
/// must be strings, page/limit/lang are String()-coerced).
fn canonical_query(m: &Map<String, Value>, lang: Option<&str>) -> String {
    let mut ser = form_urlencoded::Serializer::new(String::new());
    for k in ["name", "number", "set", "q", "scope", "count", "snapshot"] {
        if let Some(v) = str_of(m, k) {
            ser.append_pair(k, &v);
        }
    }
    if let Some(l) = lang {
        ser.append_pair("lang", l);
    }
    for k in ["page", "limit"] {
        match m.get(k) {
            None | Some(Value::Null) => {}
            Some(v) => {
                ser.append_pair(k, &crate::precons::js_string(v));
            }
        }
    }
    ser.finish()
}

/// The request's conditional/encoding headers as the final answer sees
/// them (`If-None-Match` is ignored for POST).
pub(super) struct ReplyHeaders {
    inm: Option<String>,
    ae: Option<String>,
}

/// cvScan ranking inputs: the probe image and how it was captured.
pub(super) struct ImageProbe<'a> {
    pub(super) image: &'a str,
    pub(super) crop: crate::cvscan::CropMode,
    pub(super) lang_name: &'a str,
}

/// The parsed merged query the standalone legs read.
struct StandaloneArgs {
    q: String,
    clean_name: String,
    set: Option<String>,
    scope: Option<String>,
    image: Option<String>,
    crop: crate::cvscan::CropMode,
    lang: Option<String>,
    lang_name: String,
    page: i64,
    limit: i64,
}

impl StandaloneArgs {
    fn image_probe(&self) -> Option<ImageProbe<'_>> {
        self.image.as_deref().map(|image| ImageProbe {
            image,
            crop: self.crop,
            lang_name: &self.lang_name,
        })
    }
}

/// The Scryfall set filter: `set:x` for one set, `(set:a or set:b)` else.
fn scry_set_filter(set_list: &[String]) -> String {
    if set_list.len() == 1 {
        format!("set:{}", set_list[0])
    } else {
        format!(
            "({})",
            set_list
                .iter()
                .map(|s| format!("set:{s}"))
                .collect::<Vec<_>>()
                .join(" or ")
        )
    }
}

/// allPrints leg (`allPrints && cleanName && scope !== 'collection'`,
/// only reached when no raw q took the request first). `None` = no
/// exact-name match / error — fall through to the normal search.
async fn all_prints_leg(
    st: &AppState,
    pool: &Arc<DbPool>,
    user_id: i64,
    args: &StandaloneArgs,
    reply: &ReplyHeaders,
) -> Option<Response> {
    let clean_name = &args.clean_name;
    let set_list: Vec<String> = args
        .set
        .clone()
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let pq = if set_list.is_empty() {
        format!("!\"{clean_name}\" unique:prints -is:digital")
    } else {
        let scry_set = scry_set_filter(&set_list);
        format!("!\"{clean_name}\" {scry_set} unique:prints -is:digital")
    };
    let code = lang_codes(args.lang.as_deref()).1;
    let offset = (args.page - 1).saturating_mul(args.limit);
    let wq = WindowQuery {
        q: &pq,
        lang_key: args.lang.as_deref().unwrap_or(""),
        code: &code,
        order: None,
    };
    let (raw, total) = fetch_window(st, &wq, offset, args.limit).await.ok()?;
    if raw.is_empty() {
        return None;
    }
    let maps: Vec<Map<String, Value>> = raw
        .iter()
        .map(|r| sidecar::normalize_card(r, &args.lang_name))
        .collect();
    let finish = FinishLive {
        total,
        source: Some(if st.local_scrayfall {
            "sidecar"
        } else {
            "scryfall"
        }),
        user_id,
        internet: args.scope.as_deref() == Some("internet"),
        image: args.image_probe(),
    };
    Some(finish_live_cards(st, pool, maps, &finish, reply).await)
}

/// Which request headers the internal re-dispatch drops.
struct HeaderSkip {
    if_none_match: bool,
    accept_encoding: bool,
}

/// The canonical internal GET `/api/search[?canonical]`, carrying the
/// outer request's headers minus the body framing and `skip`.
fn internal_get(headers: &HeaderMap, canonical: &str, skip: &HeaderSkip) -> Request {
    let mut rb = axum::http::Request::builder()
        .method(Method::GET)
        .uri(if canonical.is_empty() {
            "/api/search".to_string()
        } else {
            format!("/api/search?{canonical}")
        });
    for (k, v) in headers {
        if k == header::CONTENT_LENGTH
            || k == header::CONTENT_TYPE
            || k == header::TRANSFER_ENCODING
        {
            continue;
        }
        if skip.if_none_match && k == header::IF_NONE_MATCH {
            continue;
        }
        if skip.accept_encoding && k == header::ACCEPT_ENCODING {
            continue;
        }
        rb = rb.header(k, v);
    }
    let mut req = rb
        .body(Body::empty())
        .unwrap_or_else(|_| Request::new(Body::empty()));
    req.extensions_mut().insert(InternalSearch);
    req
}

/// A header value as an owned string (non-UTF-8 reads as absent).
fn header_string(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// Node-free twin of the searchCards legs hybrid mode leaves to Node:
/// POST bodies the field gate cannot model, `prints=1` (scanner
/// allPrints), `image` (cvScan.scoreCards ranking), repeated query keys.
/// The merged query is reduced to the canonical single-valued GET query
/// Node's code effectively reads, which the native GET planner then
/// answers through an internal re-dispatch; prints and image wrap it.
/// Whether the standalone search came in as a POST (body merged over the
/// query string; conditional GET headers ignored) or a GET.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SearchVerb {
    Get,
    Post,
}

/// One standalone search request, as handed over by `search/handler`.
pub(super) struct StandaloneReq<'a> {
    pub st: &'a AppState,
    pub pool: &'a Arc<DbPool>,
    pub user_id: i64,
    pub verb: SearchVerb,
    pub raw_query: Option<&'a str>,
    pub body: Option<&'a Map<String, Value>>,
    pub headers: &'a HeaderMap,
    pub cc: ConnectInfo<std::net::SocketAddr>,
}

pub(super) async fn standalone_search(req: StandaloneReq<'_>) -> Response {
    let StandaloneReq {
        st,
        pool,
        user_id,
        verb,
        raw_query,
        body,
        headers,
        cc,
    } = req;
    let is_post = verb == SearchVerb::Post;
    let m = merged_query(raw_query, body);
    let q = str_of(&m, "q").unwrap_or_default();
    let scope = str_of(&m, "scope");
    let coll_q = scope.as_deref() == Some("collection") && !q.trim().is_empty();
    if !coll_q && crashes_on_non_string(&m, &q) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed");
    }
    let prints_is_1 = str_of(&m, "prints").as_deref() == Some("1");
    let lang: Option<String> = m
        .get("lang")
        .filter(|v| truthy(v))
        .map(crate::precons::js_string);
    let canonical = canonical_query(&m, lang.as_deref());
    let args = StandaloneArgs {
        clean_name: str_of(&m, "name").unwrap_or_default().trim().to_string(),
        set: str_of(&m, "set"),
        image: str_of(&m, "image").filter(|s| !s.is_empty()),
        crop: crate::cvscan::CropMode::from(m.get("cropped").is_some_and(truthy)),
        lang_name: to_name(lang.as_deref()),
        page: parse_page(|k| m.get(k).map(crate::precons::js_string)),
        limit: parse_limit(
            |k| m.get(k).map(crate::precons::js_string),
            if coll_q { 2000 } else { 250 },
        ),
        q,
        scope,
        lang,
    };
    let reply = ReplyHeaders {
        inm: if is_post {
            None
        } else {
            header_string(headers, header::IF_NONE_MATCH)
        },
        ae: header_string(headers, header::ACCEPT_ENCODING),
    };
    if prints_is_1
        && args.q.trim().is_empty()
        && !args.clean_name.is_empty()
        && args.scope.as_deref() != Some("collection")
    {
        if let Some(res) = all_prints_leg(st, pool, user_id, &args, &reply).await {
            return res;
        }
    }
    // Re-dispatch the canonical GET through the native planner.
    let skip = HeaderSkip {
        if_none_match: is_post || args.image.is_some(),
        accept_encoding: args.image.is_some(),
    };
    let res = handle_boxed(st.clone(), cc, internal_get(headers, &canonical, &skip)).await;
    match args.image_probe() {
        Some(probe) => rank_response(res, &probe, &reply).await,
        None => res,
    }
}

/// Type-erased GET re-dispatch into `handle` (breaks the async recursion
/// cycle: `standalone_search` awaits a declared `dyn Future + Send`).
pub(super) fn handle_boxed(
    st: AppState,
    cc: ConnectInfo<std::net::SocketAddr>,
    req: Request,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>> {
    Box::pin(handle(Method::GET, State(st), cc, req))
}

/// A finished card list: the cards, meta.total and meta.source.
pub(super) type LiveCards = (Vec<Value>, Option<u64>, Option<&'static str>);

/// The route-tail inputs for a finished live card list.
pub(super) struct FinishLive<'a> {
    pub(super) total: Option<u64>,
    pub(super) source: Option<&'static str>,
    pub(super) user_id: i64,
    pub(super) internet: bool,
    pub(super) image: Option<ImageProbe<'a>>,
}

/// runSearch's cacheCards write, off the runtime.
async fn cache_cards(pool: &Arc<DbPool>, maps: Vec<Map<String, Value>>) -> Result<(), String> {
    let pool2 = Arc::clone(pool);
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let conn = pool2.get().map_err(|e| e.to_string())?;
        crate::card_cache::cache_normalized_cards(&conn, &maps).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r)
}

/// attachOwnedQty for `user_id`, off the runtime.
async fn attach_owned(
    pool: &Arc<DbPool>,
    mut cards: Vec<Value>,
    user_id: i64,
) -> Result<Vec<Value>, String> {
    let pool3 = Arc::clone(pool);
    tokio::task::spawn_blocking(move || -> Result<Vec<Value>, String> {
        let conn = pool3.get().map_err(|e| e.to_string())?;
        attach_owned_qty(&conn, &mut cards[..], user_id)?;
        Ok(cards)
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r)
}

/// cacheCards, cvScan ranking (image), then attachOwnedQty. Err is the
/// failed step's log line.
async fn ranked_owned_cards(
    pool: &Arc<DbPool>,
    maps: Vec<Map<String, Value>>,
    finish: &FinishLive<'_>,
) -> Result<Vec<Value>, String> {
    if !maps.is_empty() {
        cache_cards(pool, maps.clone())
            .await
            .map_err(|e| format!("search cacheCards failed: {e}"))?;
    }
    let mut cards: Vec<Value> = maps.into_iter().map(Value::Object).collect();
    if let Some(probe) = &finish.image {
        cards = score_image(cards, probe).await;
    }
    attach_owned(pool, cards, finish.user_id)
        .await
        .map_err(|e| format!("search attachOwnedQty failed: {e}"))
}

/// A finished card list as Node's route emits it after runSearch:
/// cacheCards, cvScan ranking (image), attachOwnedQty, mergeSearchPrices
/// on scope=internet, then [`express_json`] with X-Total-Count / X-Source.
pub(super) async fn finish_live_cards(
    st: &AppState,
    pool: &Arc<DbPool>,
    maps: Vec<Map<String, Value>>,
    finish: &FinishLive<'_>,
    reply: &ReplyHeaders,
) -> Response {
    let mut cards = match ranked_owned_cards(pool, maps, finish).await {
        Ok(c) => c,
        Err(msg) => {
            tracing::error!("{msg}");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed");
        }
    };
    if finish.internet {
        merge_search_prices(st, pool, &mut cards).await;
    }
    express_json((cards, finish.total, finish.source), reply)
}

/// res.json for a finished card list: headers set before send, Express's
/// default weak `ETag`, conditional 304 on GET, `compression()` gzip.
pub(super) fn express_json(built: LiveCards, reply: &ReplyHeaders) -> Response {
    let (cards, total, source) = built;
    let body = serde_json::to_vec(&Value::Array(cards)).unwrap_or_else(|_| b"[]".to_vec());
    let mut extra: Vec<(&'static str, String)> = Vec::new();
    if let Some(t) = total {
        extra.push(("x-total-count", t.to_string()));
        extra.push(("access-control-expose-headers", "X-Total-Count".into()));
    }
    if let Some(src) = source {
        extra.retain(|(k, _)| *k != "access-control-expose-headers");
        extra.push(("x-source", src.to_string()));
        extra.push((
            "access-control-expose-headers",
            "X-Total-Count, X-Source".into(),
        ));
    }
    emit_json(StatusCode::OK, body, &extra, reply)
}

pub(super) fn emit_json(
    status: StatusCode,
    body: Vec<u8>,
    extra: &[(&'static str, String)],
    reply: &ReplyHeaders,
) -> Response {
    let tag = body_etag(&body);
    let mut b = Response::builder().status(status);
    for (k, v) in extra {
        if let Ok(h) = HeaderValue::from_str(v) {
            b = b.header(*k, h);
        }
    }
    if status == StatusCode::OK && etag_matches(reply.inm.as_deref(), &tag) {
        // INFALLIBLE: headers above are inserted from validated values only, so the builder chain is in Ok state
        return b
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, tag)
            .body(Body::empty())
            .expect("response builder in Ok state");
    }
    b = b
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        )
        .header(header::ETAG, tag);
    if wants_encoding(reply.ae.as_deref(), "gzip", body.len()) {
        let gz = gzip_bytes(&body);
        return b
            .header(header::CONTENT_ENCODING, "gzip")
            .header(header::VARY, "Accept-Encoding")
            .body(Body::from(gz))
            // INFALLIBLE: headers above are inserted from validated/static values only, so the builder chain is in Ok state
            .expect("response builder in Ok state");
    }
    // INFALLIBLE: headers above are inserted from validated/static values only, so the builder chain is in Ok state
    b.body(Body::from(body))
        .expect("response builder in Ok state")
}

/// `image.replace(/^data:image\/\w+;base64,/, '')` → Buffer → scoreCards.
pub(super) async fn score_image(cards: Vec<Value>, probe: &ImageProbe<'_>) -> Vec<Value> {
    let b64 = strip_data_url(probe.image);
    if b64.is_empty() {
        return cards;
    }
    let buf = crate::cvscan::node_base64_decode(b64);
    let lang = probe.lang_name.to_string();
    let crop = probe.crop;
    let fallback = cards.clone();
    tokio::task::spawn_blocking(move || crate::cvscan::score_cards(&buf, "mtg", cards, &lang, crop))
        .await
        .unwrap_or(fallback)
}

pub(super) fn strip_data_url(image: &str) -> &str {
    if let Some(rest) = image.strip_prefix("data:image/") {
        let word = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count();
        if word > 0 {
            if let Some(tail) = rest[word..].strip_prefix(";base64,") {
                return tail;
            }
        }
    }
    image
}

/// Image ranking over an already-built native search answer: re-order the
/// 200 JSON array (`owned_qty` stays last — Node attaches it after ranking)
/// and re-emit with a fresh `ETag` / gzip / conditional answer.
pub(super) async fn rank_response(
    res: Response,
    probe: &ImageProbe<'_>,
    reply: &ReplyHeaders,
) -> Response {
    if res.status() != StatusCode::OK || res.headers().contains_key(header::CONTENT_ENCODING) {
        return res;
    }
    let (parts, body) = res.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed");
    };
    let cards = match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Array(a)) if a.len() > 1 => a,
        _ => return Response::from_parts(parts, Body::from(bytes)),
    };
    let ranked = score_image(cards, probe).await;
    let body = serde_json::to_vec(&Value::Array(ranked)).unwrap_or_else(|_| b"[]".to_vec());
    let mut extra: Vec<(&'static str, String)> = Vec::new();
    for k in [
        "x-total-count",
        "x-source",
        "x-catalog-complete",
        "x-catalog-upstream-total",
        "x-catalog-cache",
        "x-catalog-snapshot",
        "access-control-expose-headers",
    ] {
        if let Some(v) = parts.headers.get(k).and_then(|v| v.to_str().ok()) {
            extra.push((k, v.to_string()));
        }
    }
    emit_json(StatusCode::OK, body, &extra, reply)
}

/// The per-request constants every `tryQuery` window of one merge shares.
pub(super) struct MergeLeg<'a> {
    pub(super) lang_key: &'a str,
    pub(super) code: &'a str,
    pub(super) lang_name: &'a str,
    pub(super) limit: i64,
    pub(super) order: Option<&'a str>,
    /// The broad query: only its non-null total reaches meta.total.
    pub(super) broad_q: Option<&'a str>,
}

/// The merge block's `tryQuery`: a window, normalized, with the catch
/// rules. `meta` is meta.total — only the broad query's non-null total
/// reaches it (the specific set+cn probe would report its own tiny count),
/// and an errored/404 window leaves it untouched.
pub(super) async fn try_query_live(
    st: &AppState,
    leg: &MergeLeg<'_>,
    q: &str,
    off: i64,
    meta: &mut Option<u64>,
) -> Result<Vec<Map<String, Value>>, LiveErr> {
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let wq = WindowQuery {
        q,
        lang_key: leg.lang_key,
        code: leg.code,
        order: leg.order,
    };
    let (raw, total) = fetch_window(st, &wq, off, leg.limit).await?;
    if leg.broad_q == Some(q) && total.is_some() {
        *meta = total;
    }
    Ok(raw
        .iter()
        .map(|r| sidecar::normalize_card(r, leg.lang_name))
        .collect())
}

/// id of a normalized card, as the JS dedup/sort sees it (`c.id`).
pub(super) fn card_id_of(c: &Map<String, Value>) -> String {
    c.get("id")
        .map(crate::precons::js_string)
        .unwrap_or_default()
}

pub struct LiveOutcome {
    pub cards: Vec<Value>,
    pub total: Option<u64>,
    pub source: &'static str,
    /// Whether the caller must `cacheCards()` the subset: Node writes on the
    /// success path only — never for the merged-empty cache answer nor for
    /// the catch fallback's rows.
    pub cache: bool,
}

/// The merge block's three upstream queries, its order and the
/// zero-stripped collector number.
struct MergeQueries {
    specific: Option<String>,
    broad: Option<String>,
    fallback: Option<String>,
    order: Option<&'static str>,
    stripped: String,
}

fn merge_queries(p: &SearchQuery) -> MergeQueries {
    let set_list: Vec<String> = p
        .set
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let scry_set = scry_set_filter(&set_list);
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
    let set_constraint = if set_list.is_empty() {
        String::new()
    } else {
        format!(" {scry_set}")
    };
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
    let order: Option<&'static str> = if p.name.is_empty() && !set_list.is_empty() {
        Some("set")
    } else {
        None
    };
    MergeQueries {
        specific,
        broad,
        fallback,
        order,
        stripped,
    }
}

/// Stable sort (V8's sort is stable; Rust's `sort_by` is too): exact
/// matches first, then alternatives by `parseInt(number, 10) || 0`.
fn sort_exact_first(cards: &mut [Value], exact: &[Map<String, Value>]) {
    let exact_ids: std::collections::HashSet<String> = exact.iter().map(card_id_of).collect();
    cards.sort_by(|a, b| {
        let rank = |c: &Value| {
            u8::from(
                !c.as_object()
                    .is_some_and(|m| exact_ids.contains(&card_id_of(m))),
            )
        };
        let num = |c: &Value| {
            c.as_object()
                .and_then(|m| m.get("number"))
                .and_then(Value::as_str)
                .and_then(js_parse_int)
                .unwrap_or(0)
        };
        rank(a).cmp(&rank(b)).then(num(a).cmp(&num(b)))
    });
}

/// The merge block's windows: the page-1 exact (set+cn) probe, then the
/// broad browse unless the number pinned one card, then the first-word
/// fallback when both came back empty. Returns `(exact, broad)`.
async fn merge_windows(
    st: &AppState,
    leg: &MergeLeg<'_>,
    mq: &MergeQueries,
    p: &SearchQuery,
    meta: &mut Option<u64>,
) -> Result<(Vec<Map<String, Value>>, Vec<Map<String, Value>>), LiveErr> {
    let offset = (p.page - 1).saturating_mul(p.limit);
    let mut exact: Vec<Map<String, Value>> = Vec::new();
    if p.page == 1 {
        if let Some(sq) = &mq.specific {
            exact = try_query_live(st, leg, sq, 0, meta).await?;
        }
    }
    // A set + collector number identifies ONE card: pairing it with the
    // broad set browse would bury it, so the browse only runs as a fallback.
    let number_pinned = p.name.is_empty() && !mq.stripped.is_empty() && !exact.is_empty();
    let mut broad_cards: Vec<Map<String, Value>> = Vec::new();
    if !number_pinned {
        if let Some(bq) = &mq.broad {
            if mq.specific.as_deref() != Some(bq.as_str()) {
                broad_cards = try_query_live(st, leg, bq, offset, meta).await?;
            }
        }
    }
    if number_pinned {
        *meta = Some(exact.len() as u64);
    }
    if exact.is_empty() && broad_cards.is_empty() {
        if let Some(fq) = &mq.fallback {
            broad_cards = try_query_live(st, leg, fq, offset, meta).await?;
        }
    }
    Ok((exact, broad_cards))
}

/// The merge block itself. `meta` (meta.total) is threaded through so the
/// caller's error path still sees the total a successful broad fetch
/// reported before a later window threw, like Node's shared `meta`.
pub(super) async fn live_merge(
    st: &AppState,
    p: &SearchQuery,
    meta: &mut Option<u64>,
) -> Result<LiveOutcome, LiveErr> {
    let mq = merge_queries(p);
    let code = lang_codes(p.lang.as_deref()).1;
    let leg = MergeLeg {
        lang_key: p.lang.as_deref().unwrap_or(""),
        code: &code,
        lang_name: &p.lang_name,
        limit: p.limit,
        order: mq.order,
        broad_q: mq.broad.as_deref(),
    };
    let (exact, broad_cards) = merge_windows(st, &leg, &mq, p, meta).await?;
    // `merged = [...exact, ...broad.filter(c => !seen.has(c.id))]` — `seen`
    // is built from exact ONLY and never extended during the filter (broad
    // rows duplicating each other survive; Node's filter closes over the
    // exact set).
    let seen: std::collections::HashSet<String> = exact.iter().map(card_id_of).collect();
    let mut merged: Vec<Map<String, Value>> = exact.clone();
    merged.extend(
        broad_cards
            .into_iter()
            .filter(|c| !seen.contains(&card_id_of(c))),
    );
    if merged.is_empty() {
        // Node returns `localResults.map(parseCardRow)` — [] for both scopes
        // that can reach this leg (database answered nothing from the cache,
        // internet never queried it). An empty result IS the answer.
        return Ok(LiveOutcome {
            cards: Vec::new(),
            total: *meta,
            source: "cache",
            cache: false,
        });
    }
    let mut cards: Vec<Value> = merged
        .into_iter()
        .take(p.limit as usize)
        .map(Value::Object)
        .collect();
    if !p.name.is_empty() || !mq.stripped.is_empty() {
        sort_exact_first(&mut cards, &exact);
    }
    Ok(LiveOutcome {
        cards,
        total: *meta,
        source: "scryfall",
        cache: true,
    })
}

/// The merge catch's scope=internet fallback: `await queryLocal()` rows in
/// parseCardRow shape (`owned_qty` is attached by the caller, as the route
/// does for every non-collection response).
pub(super) fn query_local_rows(pool: &DbPool, p: &SearchQuery) -> Result<Vec<Value>, String> {
    let conn = pool.get().map_err(|e| e.to_string())?;
    let (sql, params) = local_cache_query(p, None);
    let mut stmt = conn.prepare_cached(&sql).map_err(|e| e.to_string())?;
    let mut rows = stmt
        .query(rusqlite::params_from_iter(params.iter()))
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        out.push(Value::Object(row_to_object(row)?));
    }
    Ok(out)
}
