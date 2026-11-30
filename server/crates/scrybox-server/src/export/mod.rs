//! LANE A — iter-38: export group (route switch `export`).
//! Port of `backend/src/routes/importExport.js` (+ its utils/csvExporters,
//! utils/csvMappers, utils/priceHelpers legs).
//!
//!   GET  /api/export?format=&ecosystem=     whole collection as CSV/JSON
//!   POST /api/export {`entry_ids`,...}      "current view" subset
//!   POST /api/import {format,data}          CSV/JSON payload → collection
//!
//! Byte-parity surface (BRIEF rule 1): the CSV/JSON attachment bytes
//! themselves, `Content-Type` (express `res.send` appends charset=utf-8 to
//! the header sendExport sets), `Content-Disposition`, Express's default
//! body `ETag` (+ 304 replay) and the JSON key ORDER of the /import replies.
//!
//! Node quirks ported VERBATIM (they are the contract; all were re-derived
//! from the running container, not from the file's comments):
//!   * exportRows drops `entry_id`, `price_trend`, `price_normal` and
//!     `price_holofoil` from every row (destructure-rest, order PRESERVED —
//!     `serde_json`'s `Map::remove` is `swap_remove`, so we filter-construct);
//!     `market_price` is appended LAST.
//!   * resolveCardPrice (utils/priceHelpers.js) is proxy-first: `is_proxy`
//!     TRUTHY → 0 regardless of prices; else Holofoil/Normal pick their
//!     per-printing price when `!== null && > 0`; else `price_trend || 0`.
//!     It NEVER returns undefined — the JSON export always carries
//!     `market_price`. The internal CSV strategy reads
//!     `price_trend || market_price || 0` on the destructured rows, so the
//!     resolved number wins there too.
//!   * Import validation reads fields straight off the parsed item — for
//!     CSV that is the ONCE-strategy-mapped row (parseThirdPartyCSV runs at
//!     parse time only; there is NO second mapping pass). Any single
//!     rejected row ABORTS the whole import (`No rows were imported.`) —
//!     all-or-nothing. Uncached rows must resolve through Scryfall; a row
//!     with no usable identifier is rejected with
//!     `"card has no MTG identifier Scryfall can validate"`. Only
//!     bulk-resolved matches go through cacheCards — a cached row is used
//!     verbatim and NEVER rewritten.
//!   * `item.game`/`item.printing`/every INSERT column is read from the
//!     parsed item (`item.quantity || 1`, …) — for JSON that is the raw
//!     body item; for CSV the once-mapped strategy row.
//!   * CSV parser (route-local): `"` toggles quote mode and is CONSUMED
//!     (never emitted), `,` splits outside quotes, every field is trimmed,
//!     then each header/value runs `replace(/^"|"$/g,'')` — a no-op after
//!     quote consumption but ported anyway.
//!   * `lookup` (the Scryfall identifier) reads `item.set_code||item.set_id`
//!     and `item.collector_number||item.number` — `snake_case` only.
//!
//! Forward policy: any answer whose bytes Node could not produce identically
//! from the Rust side replays the WHOLE untouched request to Node BEFORE any
//! local write — a SQLite error on the `card_cache` probe/tx (the sqlite3
//! error text is driver-specific), a Scryfall client error from the shared
//! bulk resolver, a body value Node's driver would reject at bind time, and
//! the JSON-mode `JSON.parse(data)` failure (V8's message text is
//! unreproducible from serde). V8-deterministic throws (null item,
//! `format.toLowerCase`) are answered natively with the pinned message.

mod csv;
mod import_route;
mod routes;
mod v8json;

pub use import_route::route_import;
pub use routes::{route_export, route_export_post};

use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode},
    response::Response,
};
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value};

use crate::collection::truthy;
use crate::precons::{js_string, js_trim};
use crate::AppState;

// ---------------------------------------------------------------------------
// JS value helpers local to this group
// ---------------------------------------------------------------------------

/// First truthy value among `keys`, else `fallback` (`a || b || c`).
fn orf(item: &Map<String, Value>, keys: &[&str], fallback: Value) -> Value {
    for k in keys {
        if let Some(v) = item.get(*k) {
            if truthy(v) {
                return v.clone();
            }
        }
    }
    fallback
}

/// `String(v)` where a MISSING property is 'undefined' (`js_string` renders
/// the present-value forms; undefined has no Value).
fn js_to_string_opt(v: Option<&Value>) -> String {
    match v {
        Some(v) => js_string(v),
        None => "undefined".into(),
    }
}

/// `String(v || '')`.
fn str_or_empty(v: Option<&Value>) -> String {
    match v {
        Some(v) if truthy(v) => js_string(v),
        _ => String::new(),
    }
}

/// `parseInt(s, 10)` over `String(v)`; None = NaN (overflow included —
/// `crate::util`'s non-saturating arm, matching the old local copy).
fn js_parse_int_str(v: &Value) -> Option<i64> {
    crate::util::js_parse_int_nonsat(&js_string(v))
}

/// `parseFloat(s) || 0` for the (unused-in-the-write-path) CSV strategy.
fn js_parse_float(v: &str) -> Option<f64> {
    let t = v.trim_start();
    let bytes = t.as_bytes();
    let mut pos = 0usize;
    let neg = pos < bytes.len() && bytes[pos] == b'-';
    if pos < bytes.len() && (bytes[pos] == b'+' || bytes[pos] == b'-') {
        pos += 1;
    }
    if t[pos..].starts_with("Infinity") {
        return Some(if neg {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        });
    }
    let d0 = pos;
    let mut end = pos;
    while end < bytes.len() && (bytes[end] as char).is_ascii_digit() {
        end += 1;
    }
    if end < bytes.len() && bytes[end] == b'.' {
        let dot = end;
        end += 1;
        let f0 = end;
        while end < bytes.len() && (bytes[end] as char).is_ascii_digit() {
            end += 1;
        }
        if end == f0 && end == dot + 1 && dot == d0 {
            end = dot;
        }
    }
    if end == d0 {
        // no digits after optional sign
        return None;
    }
    if end < bytes.len() && (bytes[end] | 0x20) == b'e' {
        let mut expo = end + 1;
        if expo < bytes.len() && (bytes[expo] == b'+' || bytes[expo] == b'-') {
            expo += 1;
        }
        let expo_start = expo;
        while expo < bytes.len() && (bytes[expo] as char).is_ascii_digit() {
            expo += 1;
        }
        if expo > expo_start {
            end = expo;
        }
    }
    if end == 0 {
        return None;
    }
    // V8 accepts the '.5' / '5.' / '5.e3' StrUnsignedDecimalLiteral shapes
    // Rust's parse rejects — normalise before handing it over.
    let mut literal = t[..end].to_string();
    if literal.starts_with('.') {
        literal.insert(0, '0');
    }
    if literal.contains(".e") || literal.contains(".E") {
        literal = literal.replace(".e", ".0e").replace(".E", ".0E");
    }
    if let Some(stripped) = literal.strip_suffix('.') {
        literal = stripped.to_string();
    }
    literal.parse::<f64>().ok()
}

/// Number(x) for the JS map(Number) step: strings trim+parse, '' → 0,
/// booleans 1/0, null → 0, arrays of one scalar → its Number, else NaN.
fn js_number_as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Null => Some(0.0),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let t = js_trim(s);
            if t.is_empty() {
                Some(0.0)
            } else if t.len() > 2 && (t.starts_with("0x") || t.starts_with("0X")) {
                // Number('0x1f') === 31 — hex literal support.
                i64::from_str_radix(&t[2..], 16).map(|i| i as f64).ok()
            } else {
                t.parse::<f64>().ok()
            }
        }
        Value::Array(a) => match a.as_slice() {
            [] => Some(0.0),
            [x] => js_number_as_f64(x),
            _ => None,
        },
        Value::Object(_) => None,
    }
}

// ---------------------------------------------------------------------------
// Forward helpers (whole-request replay to Node, pre-write)
// ---------------------------------------------------------------------------

async fn replay_get(
    st: AppState,
    headers: &HeaderMap,
    path: &str,
    query: Option<String>,
) -> Response {
    let uri = match query {
        Some(q) => format!("{path}?{q}"),
        None => path.to_string(),
    };
    let mut rb = Request::builder().method(Method::GET).uri(uri);
    for (k, v) in headers {
        if k != axum::http::header::CONTENT_LENGTH {
            rb = rb.header(k, v);
        }
    }
    let req = rb
        .body(Body::empty())
        .unwrap_or_else(|_| Request::new(Body::empty()));
    crate::proxy(State(st), req).await
}

async fn replay_post(st: AppState, headers: &HeaderMap, path: &str, body: &Value) -> Response {
    let mut rb = Request::builder().method(Method::POST).uri(path);
    for (k, v) in headers {
        if k != axum::http::header::CONTENT_LENGTH {
            rb = rb.header(k, v);
        }
    }
    let req = rb
        .body(Body::from(body.to_string()))
        .unwrap_or_else(|_| Request::new(Body::empty()));
    crate::proxy(State(st), req).await
}

// ---------------------------------------------------------------------------
// GET /api/export
// ---------------------------------------------------------------------------

/// `String(item.game ?? '')` — ?? folds null AND undefined to ''.
fn str_or_empty_coalesce(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(v) => js_string(v),
    }
}

fn rejected_row(index: usize, reason: &str) -> Value {
    let mut m = Map::new();
    m.insert("index".into(), Value::from(index as i64));
    m.insert("reason".into(), Value::String(reason.to_string()));
    Value::Object(m)
}

// ---------------------------------------------------------------------------
// Standalone (no Node upstream) error-text twins
// ---------------------------------------------------------------------------

/// node-sqlite3's `err.message`: `${codeName}: ${sqlite3_errmsg}` with the
/// PRIMARY result-code name (extended codes are not enabled by node-sqlite3).
pub(crate) fn node_sqlite_message(e: &rusqlite::Error) -> String {
    const NAMES: [&str; 27] = [
        "SQLITE_OK",
        "SQLITE_ERROR",
        "SQLITE_INTERNAL",
        "SQLITE_PERM",
        "SQLITE_ABORT",
        "SQLITE_BUSY",
        "SQLITE_LOCKED",
        "SQLITE_NOMEM",
        "SQLITE_READONLY",
        "SQLITE_INTERRUPT",
        "SQLITE_IOERR",
        "SQLITE_CORRUPT",
        "SQLITE_NOTFOUND",
        "SQLITE_FULL",
        "SQLITE_CANTOPEN",
        "SQLITE_PROTOCOL",
        "SQLITE_EMPTY",
        "SQLITE_SCHEMA",
        "SQLITE_TOOBIG",
        "SQLITE_CONSTRAINT",
        "SQLITE_MISMATCH",
        "SQLITE_MISUSE",
        "SQLITE_NOLFS",
        "SQLITE_AUTH",
        "SQLITE_FORMAT",
        "SQLITE_RANGE",
        "SQLITE_NOTADB",
    ];
    match e {
        rusqlite::Error::SqliteFailure(f, msg) => {
            let primary = (f.extended_code & 0xff) as usize;
            let name = NAMES.get(primary).copied().unwrap_or("SQLITE_ERROR");
            let text = msg.clone().unwrap_or_else(|| {
                // SAFETY: sqlite3_errstr returns a pointer to a static,
                // NUL-terminated English message owned by SQLite for any
                // result code.
                let msg_ptr = unsafe { rusqlite::ffi::sqlite3_errstr(f.extended_code) };
                // SAFETY: msg_ptr is the static, NUL-terminated message
                // documented above; it is never freed.
                unsafe { std::ffi::CStr::from_ptr(msg_ptr) }
                    .to_string_lossy()
                    .into_owned()
            });
            format!("{name}: {text}")
        }
        other => format!("SQLITE_ERROR: {other}"),
    }
}

/// node-sqlite3 6.x parameter binding for a JSON-derived JS value: objects
/// and arrays bind as `String(v)` = '[object Object]' text (verified on
/// sqlite3 6.0.1), booleans as 0/1, int32 numbers as INTEGER, any other
/// number as REAL.
pub(crate) fn node_bind(v: &Value) -> SqlValue {
    match v {
        Value::Null => SqlValue::Null,
        Value::Bool(b) => SqlValue::Integer(i64::from(*b)),
        Value::Number(n) => match n.as_i64() {
            Some(i) if i32::try_from(i).is_ok() => SqlValue::Integer(i),
            _ => SqlValue::Real(n.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(s) => SqlValue::Text(s.clone()),
        Value::Object(_) | Value::Array(_) => SqlValue::Text("[object Object]".into()),
    }
}

/// axios `error.message` for a failed Scryfall call (client timeout 6000).
pub(crate) fn axios_message(err: &str) -> String {
    // ScryError Display: "<status>: <detail>" for HTTP-status failures.
    if let Some((code, _)) = err.split_once(": ") {
        if code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit()) {
            return format!("Request failed with status code {code}");
        }
    }
    let l = err.to_ascii_lowercase();
    if l.contains("timed out") || l.contains("timeout") {
        return "timeout of 6000ms exceeded".into();
    }
    err.to_string()
}

/// Node's handler throws OUTSIDE its try (async → unhandled rejection →
/// launch.js exits the process; the client sees a dropped connection). No
/// Node bytes exist to copy; standalone answers the generic error-handler
/// body instead of a dead-upstream 502 (documented divergence).
fn node_crash_divergence(what: &str) -> Response {
    tracing::warn!("{what}: Node would crash here (unhandled rejection); answering 500");
    crate::collection_writes::internal_error()
}

fn export_failed(message: &str) -> Response {
    let mut m = Map::new();
    m.insert("error".into(), Value::String("Export failed".into()));
    m.insert("message".into(), Value::String(message.to_string()));
    crate::precons::json_response(StatusCode::INTERNAL_SERVER_ERROR, &m)
}

fn import_failed(message: &str) -> Response {
    let mut m = Map::new();
    m.insert("error".into(), Value::String("Import failed".into()));
    m.insert("message".into(), Value::String(message.to_string()));
    crate::precons::json_response(StatusCode::INTERNAL_SERVER_ERROR, &m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_sqlite_message_and_bind_twins() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        let e = c.execute("SELECT * FROM nope", []).unwrap_err();
        assert_eq!(node_sqlite_message(&e), "SQLITE_ERROR: no such table: nope");
        c.execute_batch("CREATE TABLE t(a NOT NULL)").unwrap();
        let e = c.execute("INSERT INTO t VALUES (NULL)", []).unwrap_err();
        assert_eq!(
            node_sqlite_message(&e),
            "SQLITE_CONSTRAINT: NOT NULL constraint failed: t.a"
        );
        assert_eq!(
            node_bind(&serde_json::json!({"a":1})),
            SqlValue::Text("[object Object]".into())
        );
        assert_eq!(
            node_bind(&serde_json::json!([1, 2])),
            SqlValue::Text("[object Object]".into())
        );
        assert_eq!(node_bind(&serde_json::json!(true)), SqlValue::Integer(1));
        assert_eq!(
            node_bind(&serde_json::json!(5_000_000_000i64)),
            SqlValue::Real(5e9)
        );
        assert_eq!(
            axios_message("500: http://x/cards/collection -> 500"),
            "Request failed with status code 500"
        );
    }

    #[test]
    fn js_number_edge_forms() {
        assert_eq!(js_number_as_f64(&Value::String("0x1f".into())), Some(31.0));
        assert_eq!(js_number_as_f64(&Value::String(" 5 ".into())), Some(5.0));
        assert_eq!(js_number_as_f64(&Value::String(String::new())), Some(0.0));
        assert_eq!(js_number_as_f64(&Value::String("a".into())), None);
        assert_eq!(
            js_number_as_f64(&Value::Array(vec![Value::from(7)])),
            Some(7.0)
        );
        assert_eq!(js_number_as_f64(&Value::Array(vec![])), Some(0.0));
        assert_eq!(js_number_as_f64(&Value::Bool(true)), Some(1.0));
        assert_eq!(js_number_as_f64(&Value::Null), Some(0.0));
    }

    #[test]
    fn js_int_and_float_edge_forms() {
        assert_eq!(js_parse_int_str(&Value::String("2x".into())), Some(2));
        assert_eq!(
            js_parse_int_str(&Value::String(" -12abc".into())),
            Some(-12)
        );
        assert_eq!(js_parse_int_str(&Value::String("x".into())), None);
        assert_eq!(js_parse_float("2.5abc"), Some(2.5));
        assert_eq!(js_parse_float(""), None);
        assert_eq!(js_parse_float(".5"), Some(0.5));
    }
}
