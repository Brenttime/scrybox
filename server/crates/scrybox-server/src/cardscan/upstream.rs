//! Upstream (sidecar / in-process engine) call lane: the axios-instance twin
//! (timeout, 40MB caps, validateStatus-always), the `Up` outcome enum, the
//! 503/502 `upstreamError` mapping and the `compression()` middleware twin.

use std::sync::OnceLock;
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use http_body_util::BodyExt;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use serde_json::Value;

use super::respond::res_json;

/// `const BASE = (process.env.CARDSCAN_URL || 'http://cardscan:8321')
/// .replace(/\/+$/, '')` — module-load snapshot, same here.
fn base_url() -> &'static str {
    static BASE: OnceLock<String> = OnceLock::new();
    BASE.get_or_init(|| {
        let raw = std::env::var("CARDSCAN_URL")
            .ok()
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| "http://cardscan:8321".to_string());
        // Node: .replace(/\/+$/, '') — strip AT MOST one trailing slash.
        if let Some(s) = raw.strip_suffix('/') {
            s.to_string()
        } else {
            raw
        }
    })
    .as_str()
}

pub(super) const TIMEOUT: Duration = Duration::from_secs(20); // axios instance timeout

/// axios instance `maxContentLength`/`maxBodyLength` (40 mb) — the ceiling
/// `finish()` enforces on every sidecar reply.
const MAX_UPSTREAM_BODY: usize = 40 * 1024 * 1024;
/// `compression()`'s default `threshold`: bodies below this stay identity.
const COMPRESS_MIN_BYTES: usize = 1024;
/// Node's `req.body.length < 100` arm on the raw image legs.
pub(super) const MIN_IMAGE_BYTES: usize = 100;
/// `http.get('/api/health', { timeout: 2500 })` — health.js probe timeout.
pub(super) const SIDECAR_HEALTH_PROBE_TIMEOUT: Duration = Duration::from_millis(2500);

type JsonClient = Client<HttpConnector, String>;
type BytesClient = Client<HttpConnector, http_body_util::Full<axum::body::Bytes>>;

fn json_client() -> &'static JsonClient {
    static C: OnceLock<JsonClient> = OnceLock::new();
    C.get_or_init(|| Client::builder(hyper_util::rt::TokioExecutor::new()).build_http::<String>())
}

fn bytes_client() -> &'static BytesClient {
    static C: OnceLock<BytesClient> = OnceLock::new();
    C.get_or_init(|| {
        Client::builder(hyper_util::rt::TokioExecutor::new())
            .build_http::<http_body_util::Full<axum::body::Bytes>>()
    })
}

// ---------------------------------------------------------------------------
// axios twins
// ---------------------------------------------------------------------------

/// One upstream leg's request bundle: everything `call_inproc` needs as a
/// single unit (keeps the call core under the parameter budget).
pub(super) struct InprocCall<'a> {
    method: &'static str,
    path: &'a str,
    body: Vec<u8>,
    content_type: &'a str,
    extra: &'a [(&'static str, String)],
    timeout: Duration,
}

/// Outcome of an upstream call. `Down` = the `ECONNREFUSED`/`ENOTFOUND`/`EAI_AGAIN`
/// family (503 arm); `Failed` = every other axios rejection (502 arm);
/// `Resp` = a completed exchange, status carried through (`validateStatus`
/// always-true). JSON bodies are parsed the way axios auto-parses
/// application/json; a parse failure is an axios `SyntaxError` → `Failed`.
pub(super) enum Up {
    Resp { status: u16, json: Option<Value> },
    Down,
    Failed,
}

/// Node maps axios codes `ECONNREFUSED`/`ENOTFOUND`/`EAI_AGAIN` to the 503 'not
/// running' arm. hyper surfaces the same conditions as a connect error
/// whose IO source says 'Connection refused' or a DNS name-lookup failure.
/// Connect-error source strings hyper surfaces for the axios 'not running'
/// family (`ECONNREFUSED`/`ENOTFOUND`/`EAI_AGAIN` and their DNS phrasings).
const DOWN_ERROR_TEXTS: [&str; 8] = [
    "connection refused",
    "failed to lookup",
    "name or service not known",
    "temporary failure in name resolution",
    "no such host",
    "econnrefused",
    "enotfound",
    "eai_again",
];

fn is_down_error_text(t: &str) -> bool {
    let l = t.to_ascii_lowercase();
    DOWN_ERROR_TEXTS.iter().any(|p| l.contains(p))
}

/// TOTORO mono scan2: without an explicit `CARDSCAN_URL` the sidecar's five
/// endpoints are served in-process (`scan_engine::handle`) on the blocking
/// pool; an engine that cannot load (no `SCRYBOX_CARDSCAN_DATA` / model) maps
/// to the same 503 'not running' arm a missing sidecar produced.
pub(super) async fn call_inproc(call: InprocCall<'_>) -> Up {
    let InprocCall {
        method,
        path,
        body,
        content_type,
        extra,
        timeout,
    } = call;
    let mut headers: Vec<(String, String)> =
        vec![("content-type".into(), content_type.to_string())];
    headers.extend(extra.iter().map(|(k, v)| (k.to_string(), v.clone())));
    let path = path.to_string();
    let job = tokio::task::spawn_blocking(move || {
        crate::scan_engine::handle(method, &path, &headers, &body)
    });
    match tokio::time::timeout(timeout, job).await {
        Ok(Ok(Some((status, json)))) => Up::Resp {
            status,
            json: Some(json),
        },
        Ok(Ok(None)) => Up::Down,
        _ => Up::Failed,
    }
}

pub(super) async fn call_json(
    path: &str,
    body: String,
    content_type: &str,
    extra: &[(&'static str, String)],
    timeout: Duration,
) -> Up {
    if !crate::scan_engine::http_mode() {
        return call_inproc(InprocCall {
            method: "POST",
            path,
            body: body.into_bytes(),
            content_type,
            extra,
            timeout,
        })
        .await;
    }
    let mut builder = hyper::Request::post(format!("{}{}", base_url(), path))
        .header(header::CONTENT_TYPE, content_type);
    for (k, v) in extra {
        if let Ok(hv) = HeaderValue::from_str(v) {
            builder = builder.header(*k, hv);
        }
    }
    let Ok(req) = builder.body(body) else {
        return Up::Failed;
    };
    match tokio::time::timeout(timeout, json_client().request(req)).await {
        Ok(Ok(res)) => finish(res).await,
        Ok(Err(e)) => map_err(&e),
        Err(_) => Up::Failed, // axios timeout → 'timeout of 20000ms exceeded'
    }
}

pub(super) async fn call_bytes(
    path: &str,
    body: Vec<u8>,
    content_type: &str,
    extra: &[(&'static str, String)],
) -> Up {
    if !crate::scan_engine::http_mode() {
        return call_inproc(InprocCall {
            method: "POST",
            path,
            body,
            content_type,
            extra,
            timeout: TIMEOUT,
        })
        .await;
    }
    let mut builder = hyper::Request::post(format!("{}{}", base_url(), path))
        .header(header::CONTENT_TYPE, content_type);
    for (k, v) in extra {
        if let Ok(hv) = HeaderValue::from_str(v) {
            builder = builder.header(*k, hv);
        }
    }
    let Ok(req) = builder.body(http_body_util::Full::from(axum::body::Bytes::from(body))) else {
        return Up::Failed;
    };
    match tokio::time::timeout(TIMEOUT, bytes_client().request(req)).await {
        Ok(Ok(res)) => finish(res).await,
        Ok(Err(e)) => map_err(&e),
        Err(_) => Up::Failed,
    }
}

pub(super) async fn call_get(path: &str, timeout: Duration) -> Up {
    if !crate::scan_engine::http_mode() {
        return call_inproc(InprocCall {
            method: "GET",
            path,
            body: vec![],
            content_type: "",
            extra: &[],
            timeout,
        })
        .await;
    }
    let Ok(req) = hyper::Request::get(format!("{}{}", base_url(), path)).body(String::new()) else {
        return Up::Failed;
    };
    match tokio::time::timeout(timeout, json_client().request(req)).await {
        Ok(Ok(res)) => finish(res).await,
        Ok(Err(e)) => map_err(&e),
        Err(_) => Up::Failed,
    }
}

async fn finish(res: hyper::Response<hyper::body::Incoming>) -> Up {
    let status = res.status().as_u16();
    let Ok(raw) = BodyExt::collect(res.into_body()).await else {
        return Up::Failed;
    };
    let raw = raw.to_bytes().to_vec();
    if raw.len() > MAX_UPSTREAM_BODY {
        return Up::Failed; // maxContentLength
    }
    // axios tryParse() attempts JSON.parse on ANY stringy body (content-type
    // is not consulted); a parse throw surfaces as an axios error → 502 arm.
    match serde_json::from_slice::<Value>(&raw) {
        Ok(v) => Up::Resp {
            status,
            json: Some(v),
        },
        Err(_) => Up::Failed,
    }
}

fn map_err(e: &hyper_util::client::legacy::Error) -> Up {
    // Walk the source chain: legacy::Error displays as 'client error' and
    // nests the connect::Error -> hyper_util::Error -> io::Error.
    let mut chain = format!("{e}");
    let mut src = std::error::Error::source(e);
    while let Some(s0) = src {
        chain.push_str(": ");
        chain.push_str(&s0.to_string());
        src = s0.source();
    }
    if is_down_error_text(&chain) {
        Up::Down
    } else {
        Up::Failed
    }
}

/// `upstreamError(res, e)` twin.
pub(super) fn upstream_error(up: &Up) -> Response {
    match up {
        Up::Down => res_json(
            StatusCode::SERVICE_UNAVAILABLE,
            &serde_json::json!({"ok":false,"unavailable":true,"error":"Scanner service is not running"}),
        ),
        _ => res_json(
            StatusCode::BAD_GATEWAY,
            &serde_json::json!({"ok":false,"unavailable":false,"error":"Scanner service error"}),
        ),
    }
}

/// `res.status(r.status).json(r.data)` — res.json re-stringifies the value
/// axios parsed (see `res_json`); an unparsed body never reaches here
/// (`finish()` maps a `JSON.parse` throw to Failed → the 502 arm).
pub(super) fn passthrough_json(up: &Up) -> Response {
    match up {
        Up::Resp {
            status,
            json: Some(v),
            ..
        } => res_json(StatusCode::from_u16(*status).unwrap_or(StatusCode::OK), v),
        up => upstream_error(up),
    }
}

// ---------------------------------------------------------------------------
// compression() twin
// ---------------------------------------------------------------------------

/// app-level `compression()` (threshold 1kb, filter compressible('json')) as
/// a route-scoped layer. Node's compression runs OUTSIDE the route: it only
/// touches replies that reach it with a compressible Content-Type and an
/// uncompressed body ≥ threshold; on gzip it adds Content-Encoding +
/// Vary: Accept-Encoding and DELETES Content-Length (node http then chunks —
/// same strip-CL-via-data-stream trick as spa.rs, live-pinned on :3312).
/// `ETag` stays over the plain entity bytes (express set it before the
/// compressor ran) — verified against the gzipped cards reply on :3312.
pub(crate) async fn compress(req: Request, next: axum::middleware::Next) -> Response {
    let ae = req
        .headers()
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let resp = next.run(req).await;
    let (mut parts, body) = resp.into_parts();
    if parts.headers.contains_key(header::CONTENT_ENCODING) {
        return Response::from_parts(parts, body); // already encoded upstream
    }
    let compressible = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("application/json"));
    if !compressible
        || !ae
            .as_deref()
            .is_some_and(|a| a.to_ascii_lowercase().contains("gzip"))
    {
        return Response::from_parts(parts, body);
    }
    let Ok(raw) = BodyExt::collect(body).await else {
        return Response::from_parts(parts, Body::empty());
    };
    let raw = raw.to_bytes();
    if raw.len() < COMPRESS_MIN_BYTES {
        return Response::from_parts(parts, Body::from(raw)); // below threshold, identity
    }
    let gz = crate::collection::gzip_bytes(&raw);
    parts
        .headers
        .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    parts
        .headers
        .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    parts.headers.remove(header::CONTENT_LENGTH);
    let b = Body::from(gz);
    Response::from_parts(parts, Body::from_stream(b.into_data_stream()))
}
