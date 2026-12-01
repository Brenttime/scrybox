//! The `res.json` twin (weak `ETag` over re-serialised bytes), the 304
//! freshness helpers and the `JSON.stringify`/time formatting twins.

use axum::body::Body;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use serde_json::{Map, Number, Value};

use crate::collection::body_etag;
use crate::util::now_ms_u64 as now_ms;

/// `res.status(N).json(r.data)` — res.json runs `JSON.stringify` on the value
/// (production express: no `json spaces`, so compact) and res.send stamps
/// the weak `ETag` over the shipped bytes. The body is therefore the
/// re-serialised form, NOT the sidecar's original bytes: `JSON.stringify`
/// canonicalises numbers (1.0 → 1, 1e3 → 1000), which is what the
/// `js_stringify` below reproduces.
pub(crate) fn res_json(status: StatusCode, v: &Value) -> Response {
    let body = js_stringify(v);
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::ETAG, body_etag(body.as_bytes()))
        .body(Body::from(body))
        // Infallible: status is a StatusCode constant, the header names are
        // static, and body_etag returns a quoted hex digest (a valid field
        // value), so the builder can never return Err here.
        // INFALLIBLE: static status/headers + quoted-hex ETag are valid HTTP parts
        .expect("res_json: static status/headers + quoted-hex ETag are valid HTTP parts")
}

/// `fresh` twin (shared with rules.rs): a request Cache-Control carrying the
/// standalone `no-cache` directive disables the `ETag` 304.
pub(super) fn fresh_allows_304(headers: &HeaderMap) -> bool {
    match headers
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
    {
        Some(cc) => !cc.split(',').any(|d| d.trim() == "no-cache"),
        None => true,
    }
}

/// res.send's conditional-GET arm (GET/HEAD only): matching If-None-Match →
/// 304 with the `ETag` and no entity headers.
pub(super) fn not_modified(tag: &str) -> Response {
    Response::builder()
        .status(StatusCode::NOT_MODIFIED)
        .header(header::ETAG, tag)
        .body(Body::empty())
        // Infallible: `tag` originates from body_etag (quoted hex) and the
        // status is a constant.
        // INFALLIBLE: constant status + body_etag value are valid HTTP parts
        .expect("not_modified: constant status + body_etag value are valid HTTP parts")
}

/// `JSON.stringify` twin over the JSON value space: `serde_json` keeps the
/// ORIGINAL literal for non-canonical floats ("1.0", "1e3"), JS always
/// re-emits the shortest round-trip form (integer-valued doubles print
/// without a fraction: 1.0 → "1"). Canonicalise every float through
/// `Number::from_f64` (and integral doubles through the integer path) so the
/// bytes match what `JSON.stringify` ships. Exponent-form extremes
/// (|f| ≥ 1e21 / < 1e-6) remain a serde-vs-JS formatting edge — the
/// sidecar's timings/confidence values never reach it.
pub(super) fn js_stringify(v: &Value) -> String {
    serde_json::to_string(&canonical(v)).unwrap_or_else(|_| "{}".into())
}

fn canonical(v: &Value) -> Value {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                return Value::Number(i.into());
            }
            if let Some(u) = n.as_u64() {
                return Value::Number(u.into());
            }
            // Integer-valued DOUBLEs (1.0, 1e3) print without a fraction in
            // JS, but serde keeps them on the float path (as_i64 → None).
            if let Some(f) = n.as_f64() {
                if f.fract() == 0.0 && f.is_finite() {
                    if f >= 0.0 && f <= u64::MAX as f64 {
                        return Value::Number(Number::from(f as u64));
                    }
                    if f >= i64::MIN as f64 && f <= i64::MAX as f64 {
                        return Value::Number(Number::from(f as i64));
                    }
                }
                return n
                    .as_f64()
                    .and_then(Number::from_f64)
                    .map_or(Value::Null, Value::Number);
            }
            Value::Null
        }
        Value::Array(a) => Value::Array(a.iter().map(canonical).collect()),
        Value::Object(o) => {
            let mut m = Map::with_capacity(o.len());
            for (k, x) in o {
                m.insert(k.clone(), canonical(x));
            }
            Value::Object(m)
        }
        other => other.clone(),
    }
}

fn iso_utc(ms: u64) -> String {
    // Date.now() -> new Date().toISOString() (civil-date from days-since-epoch).
    let days = (ms / 86_400_000) as i64;
    let rem = (ms % 86_400_000) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mth = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mth <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        mth,
        d,
        rem / 3_600_000,
        (rem / 60_000) % 60,
        (rem / 1000) % 60,
        rem % 1000
    )
}

pub(super) fn chrono_day() -> String {
    iso_utc(now_ms()).chars().take(10).collect()
}

/// Public day getter (YYYY-MM-DD, UTC) for the telemetry filename pin.
pub fn cardscan_day() -> String {
    chrono_day()
}

pub(super) fn chrono_iso() -> String {
    iso_utc(now_ms())
}
