//! Body-parser twins: the outer bigJson, `express.raw` image arms and
//! telemetry's `express.json` arm, with Node's parse-order verdicts.

use axum::http::{header, HeaderMap};
use serde_json::{Map, Value};

/// The route parsers' `limit` on the post-auth bodies (15 mb raw / bigJson).
const MAX_POST_AUTH_BODY: usize = 15 * 1024 * 1024;
/// telemetry's own `express.json({ limit: '512kb' })`.
const MAX_TELEMETRY_JSON_BODY: usize = 512 * 1024;

pub(super) fn content_type(headers: &HeaderMap) -> String {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

pub(super) fn ct_is(headers: &HeaderMap, ty: &str) -> bool {
    content_type(headers)
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case(ty)
}

/// Content types the app-level parsers would have consumed (outer bigJson
/// for `application/json`, the route-level `express.raw` for `image/jpeg` /
/// `application/octet-stream`). Only an oversize body under one of these
/// types produces Node's 413 (entity.too.large → global rewrite); any other
/// type was never parsed, so there is no size error to reproduce.
pub(super) fn oversize_ct_is_parsed(headers: &HeaderMap) -> bool {
    let first = content_type(headers)
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(
        first.as_str(),
        "application/json" | "image/jpeg" | "application/octet-stream"
    )
}

// Body-parse failures never produce a locally-authored error: Node's own
// express parsers are the authority (entity.too.large is rewritten by the
// global handler at server.js:638 to the 'Upload too large...' 413; strict
// JSON SyntaxErrors render as express's HTML 400 page). Every parse failure
// here therefore FORWARDS the untouched request, byte-for-byte, so Node
// answers exactly as it would if it owned the route.

/// Outer bigJson for JSON content-types (auth already ran). A failure is
/// Forward: let Node run the SAME express parser over the untouched stream
/// — its error body (the entity.too.large rewrite, the strict-mode HTML
/// `SyntaxError` page) is authoritative and we must not re-author it.
pub(crate) fn parse_outer_json(headers: &HeaderMap, bytes: &[u8]) -> Result<Value, ()> {
    if !ct_is(headers, "application/json") {
        return Ok(Value::Object(Map::new())); // outer skipped; handlers read {}
    }
    if bytes.len() > MAX_POST_AUTH_BODY {
        return Err(());
    }
    if bytes.is_empty() {
        // body-parser hands an empty body through as {}.
        return Ok(Value::Object(Map::new()));
    }
    // strict:true: only objects/arrays are bodies. Scalars, bare `null` and
    // whitespace-only payloads are SyntaxErrors Node renders itself (HTML
    // 400 page) — verified against the container's body-parser. Forward and
    // let Node answer.
    let v = serde_json::from_slice::<Value>(bytes).map_err(|e| {
        tracing::debug!(error = %e, "cardscan outer bigJson rejected");
    })?;
    if !v.is_object() && !v.is_array() {
        return Err(());
    }
    Ok(v)
}

/// `express.raw({type:['image/jpeg','application/octet-stream'],limit:'15mb'})`
/// — returns Some(bytes) only for a RAW-eligible content-type.
pub(super) fn parse_raw_image(headers: &HeaderMap, bytes: &[u8]) -> Result<Option<Vec<u8>>, ()> {
    let ct = content_type(headers);
    let first = ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if first != "image/jpeg" && first != "application/octet-stream" {
        return Ok(None); // outer express.json ate it → req.body not a Buffer
    }
    if bytes.len() > MAX_POST_AUTH_BODY {
        // raw's limit error has NO type:'entity.too.large', so Node's global
        // handler falls through to 500 {error:'Internal server error'} —
        // Forward, Node renders it.
        return Err(());
    }
    Ok(Some(bytes.to_vec()))
}

/// `express.json({limit:'512kb', type:['application/json','text/plain']})`.
pub(super) fn parse_telemetry_body(headers: &HeaderMap, bytes: &[u8]) -> Result<Value, ()> {
    if !ct_is(headers, "application/json") && !ct_is(headers, "text/plain") {
        return Ok(Value::Object(Map::new()));
    }
    if bytes.len() > MAX_TELEMETRY_JSON_BODY {
        return Err(()); // entity.too.large → global 413 rewrite, Node's job
    }
    if bytes.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    // strict:true — scalars/whitespace-only are Node's own parse failures.
    let v = serde_json::from_slice::<Value>(bytes).map_err(|e| {
        tracing::debug!(error = %e, "cardscan telemetry bigJson rejected");
    })?;
    if !v.is_object() && !v.is_array() {
        return Err(());
    }
    Ok(v)
}
