//! LANE A — iter-39: cards-meta group (route switch `cards_meta`).
//! Port of the five small Scryfall-backed card routes:
//!
//!   POST /api/cards/highlight            (routes/stats.js:629)
//!   GET  /api/cards/:id/decks            (routes/stats.js:670)
//!   GET  /api/cards/:id/price-history    (routes/stats.js:695)
//!   GET  /api/stats/commander-of-the-day (routes/stats.js:775)
//!   GET  /api/suggest                    (routes/collection.js:238)
//!
//! All five sit behind the global `app.use('/api', authenticateToken)`
//! mount: handlers self-check group+method and proxy everything else.
//!
//! Sidecar legs. highlight and commander-of-the-day answer natively ONLY
//! in `LOCAL_SCRYFALL` mode (the Node twin's fetchWindow → scryPage walk
//! onto the scryfall-local mirror, duplicated page-for-page from
//! `scryfallApi.js` incl. scryGetRetried's 4×-on-429 retry). Upstream mode
//! — where the same calls go through the shared axios limiter queue, the
//! per-endpoint gaps and the 429 cooldown — replays the whole untouched
//! request to Node instead of modelling that queue a second time.
//! GET /api/suggest is sidecar-only by nature (Node short-circuits to
//! `{suggestions: []}` without `LOCAL_SCRYFALL`, so that gate is verbatim,
//! not a divergence).
//!
//! highlight and the `analyze` gate. The Node twin runs the user query
//! through shared/`scryfallQuery`.analyze purely to VALIDATE it (400 with
//! the `QuerySyntaxError` message on bad grammar). Modelling the whole
//! Scryfall grammar in Rust is out of scope (same ruling as collq's
//! free-text-only port): a query that survives the bare-word gate below
//! provably cannot make analyze throw (no punctuation, no /or|and/i
//! keywords — tokenize.js can only produce bare name leaves), so those
//! queries answer natively; everything else replays to Node (`Node-free` →
//! 400 from the engine's own parser via `collq::syntax_reject`).
//!
//! Shared twins reused from sibling ports: `auth::{authenticate,
//! bearer_token}`, `collection_writes::{read_parts, too_large,
//! sql_is_basic_land_expr, BODY_NORMAL, parse_body}`,
//! `parse_sqlite_utc` + `stats::iso_utc_ms` (new `Date(...).getTime()` /
//! `toISOString`), collection's `json_num`/`body_etag`/`etag_matches`/
//! `wants_encoding`/`gzip_bytes` (Express default `ETag` + compression
//! middleware), `lists_reads::qs_get` (req.query), `mfx_payload::js_truthy`,
//! `decks_reads::js_trim`, `sidecar::encode_uri_component`.

mod cotd;
mod decks;
mod highlight;
mod price_history;
mod suggest;

pub use cotd::{day_hash, eastern_day, edhrec_slug, handle_cotd};
pub use decks::handle_card_decks;
pub use highlight::{handle_highlight, provable_syntax_error, safe_free_text};
pub use price_history::handle_price_history;
pub use suggest::handle_suggest;

use std::sync::Arc;

use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, HeaderMap, Method, StatusCode},
    response::Response,
};
use http_body_util::BodyExt;
use serde_json::{Map, Value};

use crate::auth::{authenticate, bearer_token};
use crate::collection::{body_etag, etag_matches, gzip_bytes, json_num, wants_encoding};
use crate::db::DbPool;
use crate::lists_reads::{qs_get, QsVal};
use crate::mfx_payload::js_truthy;
use crate::sidecar::encode_uri_component;
use crate::AppState;

/// `scryfallApi.js` `SCRY_PAGE_SIZE`.
const SCRY_PAGE_SIZE: i64 = 175;
/// Transport budget for the sidecar pages: every failure shape maps to a
/// Node-observable answer that never surfaces the reason, so the exact ms
/// are invisible (Node's own axios timeout is 6000 ms).
const PAGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Express' default `res.json` content type.
const JSON_CT: &str = "application/json; charset=utf-8";

// ---------------------------------------------------------------------------
// shared JS micro-semantics
// ---------------------------------------------------------------------------

/// JS `\s` (what /\s/ and String#split(/\s+/) agree on).
fn is_js_ws(c: char) -> bool {
    matches!(
        c,
        ' ' | '\t'
            | '\n'
            | '\u{0b}'
            | '\u{0c}'
            | '\r'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

/// UTF-16 code-unit length (JS `String#length`).
fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// JS `String(v)` for the JSON shapes a sidecar/db value can have.
fn js_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Array(_) | Value::Object(_) => "[object object]".into(),
    }
}

/// JS truthiness for numbers: only NaN, 0 and -0 are falsy (`-0.0 == 0.0`
/// in Rust mirrors JS `-0` falsiness, and infinities stay truthy).
#[expect(
    clippy::float_cmp,
    reason = "exact compare with 0.0 is the point: mirrors JS `x || 0` falsiness for ±0/NaN; no arithmetic is involved"
)]
#[expect(
    clippy::eq_op,
    reason = "`f == f` is the NaN check itself; both operands are intentionally the same value"
)]
fn js_number_truthy(f: f64) -> bool {
    f == f && f != 0.0
}

/// `String(x || fallback)` after qs shapes: arrays join on ',', objects
/// stringify '[object object]', the empty string is falsy, `[]` is TRUTHY
/// (so `String([])` = '' wins over the fallback).
fn qs_or(q: Option<&str>, key: &str, fallback: &str) -> String {
    match qs_get(q, key) {
        QsVal::Missing => fallback.to_string(),
        QsVal::Scalar(s) => {
            if s.is_empty() {
                fallback.to_string()
            } else {
                s
            }
        }
        QsVal::Array(a) if a.is_empty() => String::new(),
        QsVal::Array(a) => {
            let j = a.join(",");
            if j.is_empty() {
                fallback.to_string() // ['',''] joins to '' — falsy → fallback
            } else {
                j
            }
        }
        QsVal::Obj => "[object object]".into(),
    }
}

// ---------------------------------------------------------------------------
// scryPage / fetchWindow twin (LOCAL sidecar mode only)
// ---------------------------------------------------------------------------

pub enum WinErr {
    /// Non-2xx after scryGetRetried's 4×-429 loop; the caller templates the
    /// axios message 'Request failed with status code N'.
    Status(u16),
    /// Transport/timeout: Node's axios message is environment-specific, and
    /// both ported routes answer 502 without surfacing it.
    Transport,
}

struct Win {
    cards: Vec<Value>,
    total: Option<f64>,
}

/// `scryGetRetried(scryGet('/cards/search?q=…&page=N[&order=…]'))` against
/// the sidecar base. 429 retries up to 4 attempts, every other error
/// throws immediately. A non-JSON (or JSON-scalar/array) 200 body leaves
/// axios with `resp.data` as a string: `resp.data.data` is undefined → the
/// page reads as empty, `has_more` false, `total` null.
async fn scry_page(
    st: &AppState,
    base: &str,
    q: &str,
    page: i64,
    order: Option<&str>,
) -> Result<(Vec<Value>, bool, Option<f64>), WinErr> {
    let mut uri = format!(
        "{base}/cards/search?q={}&page={}",
        encode_uri_component(q),
        page
    );
    if let Some(o) = order {
        uri.push_str("&order=");
        uri.push_str(o);
    }
    if base.is_empty() {
        // Upstream leg (Node-free, no sidecar): scryGetRetried through the
        // shared paced client.
        return scry_page_upstream(st, &uri).await;
    }
    scry_page_sidecar(st, &uri).await
}

/// Upstream leg: scryGetRetried through the paced client; a non-object 200
/// body leaves `resp.data.data` undefined → empty page.
async fn scry_page_upstream(
    st: &AppState,
    uri: &str,
) -> Result<(Vec<Value>, bool, Option<f64>), WinErr> {
    match st
        .scry
        .get_retried(uri, &crate::scryfall::ScryOpts::default(), 4)
        .await
    {
        Ok(Some(json @ Value::Object(_))) => Ok(page_from_json(&json)),
        Ok(_) => Ok((Vec::new(), false, None)),
        Err(e) => match e.status {
            Some(s) => Err(WinErr::Status(s)),
            None => Err(WinErr::Transport),
        },
    }
}

/// Object page body → `(data, has_more, total_cards)`. A truthy `non-number`
/// total passes `!= null` and later %s into NaN; unreachable from
/// scryfall-local, treated as no update.
fn page_from_json(json: &Value) -> (Vec<Value>, bool, Option<f64>) {
    let page_cards = json
        .get("data")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let has_more = json.get("has_more").is_some_and(|v| js_truthy(Some(v)));
    let total = json.get("total_cards").and_then(Value::as_f64);
    (page_cards, has_more, total)
}

/// Sidecar leg: bounded GET loop with the scryGetRetried 429 retries.
async fn scry_page_sidecar(
    st: &AppState,
    uri: &str,
) -> Result<(Vec<Value>, bool, Option<f64>), WinErr> {
    let uri = uri.parse::<hyper::Uri>().map_err(|e| {
        tracing::debug!(error = %e, "cards_meta: sidecar page uri rejected");
        WinErr::Transport
    })?;
    let mut last: i32 = -1; // -1 = transport, else the last HTTP status
    for attempt in 0..4u8 {
        let req = hyper::Request::get(uri.clone())
            .header("user-agent", "Scrybox/1.0")
            .header("accept", "application/json")
            .body(Body::empty())
            .map_err(|e| {
                tracing::debug!(error = %e, "cards_meta: sidecar page request build failed");
                WinErr::Transport
            })?;
        let Ok(Ok(res)) =
            tokio::time::timeout(PAGE_TIMEOUT, crate::lsf::send(&st.client, req)).await
        else {
            // Transport/timeout: Node does NOT retry these, but a
            // bounded extra attempt cannot change the observable 502.
            last = -1;
            continue;
        };
        let status = res.status().as_u16();
        if status == 429 {
            last = 429;
            if attempt < 3 {
                continue; // scryGetRetried: `if (status === 429 && i < retries - 1) continue`
            }
            return Err(WinErr::Status(429));
        }
        if status != 200 {
            return Err(WinErr::Status(status));
        }
        let Ok(b) = BodyExt::collect(res.into_body()).await else {
            return Err(WinErr::Transport);
        };
        let bytes = b.to_bytes();
        let Ok(json @ Value::Object(_)) = serde_json::from_slice::<Value>(&bytes) else {
            // Non-object body: resp.data.data undefined → empty page.
            return Ok((Vec::new(), false, None));
        };
        return Ok(page_from_json(&json));
    }
    if last < 0 {
        Err(WinErr::Transport)
    } else {
        Err(WinErr::Status(last as u16))
    }
}

/// One fetchWindow walk. The six positional args (SB010/clippy) became a
/// named request so call sites read as fields.
struct WindowRequest<'a> {
    base: &'a str,
    q: &'a str,
    offset: i64,
    limit: i64,
    order: Option<&'a str>,
}

/// fetchWindow (`scryfallApi.js`:544) for the LOCAL sidecar base, English
/// (langSearch with no lang adds nothing).
async fn fetch_window(st: &AppState, req: &WindowRequest<'_>) -> Result<Win, WinErr> {
    let mut page = req.offset.div_euclid(SCRY_PAGE_SIZE) + 1;
    let first_page = page;
    let mut skip = req.offset.rem_euclid(SCRY_PAGE_SIZE) as usize;
    let mut out: Vec<Value> = Vec::new();
    let mut total: Option<f64> = None;
    let mut has_more = false;
    while (out.len() as i64) < req.limit {
        let (page_cards, hm, ptotal) = scry_page(st, req.base, req.q, page, req.order)
            .await
            // Only a first-page 404 means "no matches" (Scryfall's `not_found`);
            // on a continuation page it would truncate the window, so it fails.
            .map_err(|e| match e {
                WinErr::Status(404) if page > first_page => WinErr::Transport,
                e => e,
            })?;
        if ptotal.is_some() {
            total = ptotal;
        }
        out.extend(page_cards.into_iter().skip(skip));
        skip = 0;
        has_more = hm;
        if !has_more {
            break;
        }
        page += 1;
    }
    let _ = has_more; // fetchWindow recomputes hasMore for its own caller
    out.truncate(req.limit as usize);
    Ok(Win { cards: out, total })
}

// ---------------------------------------------------------------------------
// Express res.json twin (default ETag; freshness 304; gzip ≥ 1024 B)
// ---------------------------------------------------------------------------

fn json_bytes_of(v: &Value) -> Vec<u8> {
    serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec())
}

enum Cond {
    Get {
        inm: Option<String>,
        ae: Option<String>,
    },
    Post,
}

fn get_cond(headers: &HeaderMap) -> Cond {
    Cond::Get {
        inm: headers
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        ae: headers
            .get(header::ACCEPT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
    }
}

/// Whether the 200 body is gzip-encoded (compression middleware decision).
#[derive(Clone, Copy)]
enum Encoding {
    Plain,
    Gzip,
}

/// 200 JSON response with the Express `ETag`; `Encoding::Gzip` adds the
/// compression headers Express' compression middleware stamps.
fn ok_json_response(body: Body, etag: &str, encoding: Encoding) -> Response {
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, JSON_CT)
        .header(header::ETAG, etag);
    if matches!(encoding, Encoding::Gzip) {
        builder = builder
            .header(header::CONTENT_ENCODING, "gzip")
            .header(header::VARY, "Accept-Encoding");
    }
    // INFALLIBLE: constant status + visible-ASCII header values (ETag/static strings); Response::builder cannot fail
    builder.body(body).expect("valid response parts")
}

/// `res.json(payload)` on an OK path.
fn res_json(v: &Value, cond: &Cond) -> Response {
    let raw = json_bytes_of(v);
    let etag = body_etag(&raw);
    match cond {
        Cond::Get { inm, ae } => {
            if etag_matches(inm.as_deref(), &etag) {
                return Response::builder()
                    .status(StatusCode::NOT_MODIFIED)
                    .header(header::ETAG, etag.as_str())
                    .body(Body::empty())
                    // INFALLIBLE: constant status + visible-ASCII header values (ETag/static strings); Response::builder cannot fail
                    .expect("valid response parts");
            }
            if wants_encoding(ae.as_deref(), "gzip", raw.len()) {
                ok_json_response(Body::from(gzip_bytes(&raw)), &etag, Encoding::Gzip)
            } else {
                ok_json_response(Body::from(raw), &etag, Encoding::Plain)
            }
        }
        Cond::Post => ok_json_response(Body::from(raw), &etag, Encoding::Plain),
    }
}

/// `res.status(n).json(payload)` — Express stamps the `ETag` there too.
fn json_status(status: StatusCode, v: &Value) -> Response {
    let raw = json_bytes_of(v);
    let etag = body_etag(&raw);
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, JSON_CT)
        .header(header::ETAG, etag.as_str())
        .body(Body::from(raw))
        // INFALLIBLE: constant status + visible-ASCII header values (ETag/static strings); Response::builder cannot fail
        .expect("valid response parts")
}

fn err_json(status: StatusCode, msg: &str) -> Response {
    json_status(status, &obj(&[("error", Value::String(msg.into()))]))
}

fn obj(pairs: &[(&str, Value)]) -> Value {
    let mut m = Map::new();
    for (k, v) in pairs {
        m.insert((*k).to_string(), v.clone());
    }
    Value::Object(m)
}

/// rusqlite row value → JSON, the way Node's sqlite driver surfaces it to
/// the route: `INTEGER` → int Number, `REAL` → `json_num` (drops a trailing .0
/// exactly like V8's JSON.stringify), `TEXT` → String, `BLOB` (never produced
/// by these queries) → null.
fn sqlv_json(v: rusqlite::types::Value) -> Value {
    use rusqlite::types::Value as Sv;
    match v {
        Sv::Null | Sv::Blob(_) => Value::Null,
        Sv::Integer(i) => Value::from(i),
        Sv::Real(f) => json_num(f),
        Sv::Text(s) => Value::String(s),
    }
}

// ---------------------------------------------------------------------------
// shared entry gates
// ---------------------------------------------------------------------------

/// The (db, auth) prefix every route needs after the owns/method check.
/// Returns (pool, headers, cond, user id); auth errors return as Err.
/// `want` drives Node's GET-only API-key rule (middleware/auth.js:24-26:
/// `req.method !== 'GET'` + API key → 403 'API keys are read-only') —
/// REVIEW-auth.md H2.
fn gate_core(
    st: &AppState,
    headers: &HeaderMap,
    want: &Method,
) -> Result<(Arc<DbPool>, Cond, i64), Box<Response>> {
    let pool = st
        .db
        .clone()
        .ok_or_else(|| Box::new(Response::new(Body::empty())))?;
    let cond = if *want == Method::GET {
        get_cond(headers)
    } else {
        Cond::Post
    };
    let token = bearer_token(headers).map(str::to_string);
    let user = authenticate(&pool, token.as_deref(), *want == Method::GET)?;
    Ok((pool, cond, user.id))
}

fn local_base(st: &AppState) -> Option<String> {
    if st.scry.env().local {
        Some(st.scry.env().local_url.clone())
    } else if st.cfg.node_upstream.is_empty() {
        // Node-free: Node's fetchWindow would ask api.scryfall.com through
        // its paced queue; the empty base routes scry_page through the
        // shared Scry client (same pacing/429 cooldown, relative URL).
        Some(String::new())
    } else {
        None
    }
}

/// Whole-request GET replay to Node (headers captured before consuming).
async fn replay_get(
    st: &AppState,
    headers: &HeaderMap,
    path: &str,
    query: Option<String>,
) -> Response {
    let pq = match query {
        Some(q) => format!("{path}?{q}"),
        None => path.to_string(),
    };
    let mut rb = Request::builder().method(Method::GET).uri(pq);
    for (k, v) in headers {
        if k != header::CONTENT_LENGTH {
            rb = rb.header(k, v);
        }
    }
    let req = rb
        .body(Body::empty())
        .unwrap_or_else(|_| Request::new(Body::empty()));
    crate::proxy(State(st.clone()), req).await
}

/// Whole-request POST replay to Node with the ORIGINAL raw bytes.
async fn replay_post_raw(st: &AppState, headers: &HeaderMap, path: &str, body: &[u8]) -> Response {
    let mut rb = Request::builder().method(Method::POST).uri(path);
    for (k, v) in headers {
        if k != header::CONTENT_LENGTH {
            rb = rb.header(k, v);
        }
    }
    let req = rb
        .body(Body::from(body.to_vec()))
        .unwrap_or_else(|_| Request::new(Body::empty()));
    crate::proxy(State(st.clone()), req).await
}

#[cfg(test)]
mod tests;
