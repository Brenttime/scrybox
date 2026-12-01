//! POST /api/cardscan/detect — raw image → /api/detect-cards passthrough.

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::Response;

use crate::collection_writes::node_exact;
use crate::AppState;

use super::{authed, forward_or_500, owns, replay, Access};
use crate::cardscan::body::{parse_outer_json, parse_raw_image};
use crate::cardscan::respond::res_json;
use crate::cardscan::upstream::{
    call_bytes, passthrough_json, upstream_error, Up, MIN_IMAGE_BYTES,
};

/// POST /api/cardscan/detect — raw image → /api/detect-cards passthrough.
pub async fn handle_detect(State(st): State<AppState>, req: Request) -> Response {
    if req.method() != Method::POST || !owns(&st) {
        return crate::proxy(State(st), req).await;
    }
    if let Err(res) = authed(&st, req.headers(), Access::Write).await {
        return node_exact(res).await;
    }
    // REVIEW-auth H1: capped stream read at the route's Node parser ceiling.
    let (parts, bytes, oversize) =
        crate::cards_tags::read_body(req, crate::collection_writes::BODY_BIG).await;
    if oversize && crate::cardscan::body::oversize_ct_is_parsed(&parts.headers) {
        return crate::collection_writes::too_large();
    }
    let headers = parts.headers.clone();
    let raw = match parse_raw_image(&parts.headers, &bytes) {
        Ok(Some(b)) if b.len() >= MIN_IMAGE_BYTES => b,
        // bigJson (outer, /api/cardscan) runs before the route: a json-CT
        // body it rejects never reaches 'Missing image' — global 500.
        Ok(None) if parse_outer_json(&parts.headers, &bytes).is_err() => {
            return forward_or_500(&st, replay(parts, bytes, headers)).await
        }
        Ok(_) => return missing_image(),
        // Unreachable: oversize raw bodies 413 above (read cap == raw limit).
        Err(()) => return forward_or_500(&st, replay(parts, bytes, headers)).await,
    };
    // Node pins BOTH Content-Type and X-Scan-Source on the detect leg.
    match call_bytes(
        "/api/detect-cards",
        raw,
        "image/jpeg",
        &[("x-scan-source", "browser-camera".into())],
    )
    .await
    {
        up @ Up::Resp { .. } => passthrough_json(&up),
        up => upstream_error(&up),
    }
}

/// The `req.body.length < 100` (or non-buffer) arm both raw-image routes
/// answer identically.
pub(super) fn missing_image() -> Response {
    res_json(
        StatusCode::BAD_REQUEST,
        &serde_json::json!({"ok":false,"error":"Missing image"}),
    )
}
