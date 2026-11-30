//! GET /api/cardscan/status — the sidecar health probe with Express `ETag`
//! / conditional-GET semantics.

use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::{header, Method, StatusCode};
use axum::response::Response;
use serde_json::{Map, Value};

use crate::collection::{body_etag, etag_matches};
use crate::collection_writes::node_exact;
use crate::AppState;

use super::{authed, owns, Access};
use crate::cardscan::respond::{fresh_allows_304, js_stringify, not_modified, res_json};
use crate::cardscan::upstream::{call_get, upstream_error, Up, SIDECAR_HEALTH_PROBE_TIMEOUT};

/// GET /api/cardscan/status — http.get('/api/health', {timeout:2500}).
pub async fn handle_status(State(st): State<AppState>, req: Request) -> Response {
    if req.method() != Method::GET || !owns(&st) {
        return crate::proxy(State(st), req).await;
    }
    let (parts, _body) = req.into_parts();
    if let Err(res) = authed(&st, &parts.headers, Access::ReadOnly).await {
        return node_exact(res).await;
    }
    // In-process: the probe may wait out the lazy engine load (BUG-2).
    let probe = if crate::scan_engine::http_mode() {
        SIDECAR_HEALTH_PROBE_TIMEOUT
    } else {
        crate::scan_engine::STATUS_LOAD_WAIT + Duration::from_secs(2)
    };
    match call_get("/api/health", probe).await {
        Up::Resp { status, json, .. } => build_status_reply(&parts.headers, status, json),
        up => upstream_error(&up),
    }
}

/// The health-reply twin: `{ok, ...spread}` body, weak `ETag` + 304 on a
/// matching If-None-Match, 200/503 by sidecar status.
fn build_status_reply(headers: &header::HeaderMap, status: u16, json: Option<Value>) -> Response {
    let mut body = Map::new();
    body.insert("ok".into(), Value::Bool(status == 200));
    match json {
        // Node: `...(typeof r.data === 'object' ? r.data : {})` —
        // typeof [] === 'object', so array health bodies spread
        // their entries under numeric-string keys.
        Some(Value::Object(o)) => {
            for (k, v) in o {
                body.insert(k, v);
            }
        }
        Some(Value::Array(a)) => {
            for (i, v) in a.iter().enumerate() {
                body.insert(i.to_string(), v.clone());
            }
        }
        _ => {}
    }
    let v = Value::Object(body);
    let tag = body_etag(js_stringify(&v).as_bytes());
    let inm = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|x| x.to_str().ok());
    if fresh_allows_304(headers) && etag_matches(inm, &tag) {
        return not_modified(&tag);
    }
    res_json(
        if status == 200 {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        &v,
    )
}
