//! POST /api/cardscan/frame and POST /api/cardscan (+ /scan) — the two
//! sidecar legs sharing the `card_cache` hydrate hop.

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use serde_json::{Map, Value};

use crate::collection_writes::node_exact;
use crate::util::now_ms_u64 as now_ms;
use crate::AppState;

use super::detect::missing_image;
use super::{
    forward_or_500, hydrate_results_leg, owns, post_auth, read_post_body, sidecar_reject,
    sidecar_service_error, CachedMark, ScanLeg,
};
use crate::cardscan::body::{parse_outer_json, parse_raw_image};
use crate::cardscan::hydrate::{fetch_ids_of, js_or_array, prefetch_ids, MissPolicy};
use crate::cardscan::js::{is_word_or, sanitize, truthy};
use crate::cardscan::respond::{js_stringify, res_json};
use crate::cardscan::standalone;
use crate::cardscan::upstream::{
    call_bytes, call_json, upstream_error, Up, MIN_IMAGE_BYTES, TIMEOUT,
};

/// The frame/scan arm selector: a row the DB does not hold forwards to Node
/// in hybrid mode, answers from the local null arms in standalone.
fn miss_policy(st: &AppState) -> MissPolicy {
    if standalone(st) {
        MissPolicy::AnswerLocally
    } else {
        MissPolicy::FetchUpstream
    }
}

/// POST /api/cardscan/frame — raw image → /api/scan-frame + hydration.
pub async fn handle_frame(State(st): State<AppState>, req: Request) -> Response {
    if req.method() != Method::POST || !owns(&st) {
        return crate::proxy(State(st), req).await;
    }
    // M5 (REVIEW): auth via get_async (idle-pop / blocking-pool hop, never
    // a worker park) — iter-83/84 marketplace shape, cardscan_park pins.
    let (pool, uid) = match post_auth(&st, req.headers()).await {
        Ok(v) => v,
        Err(res) => return node_exact(res).await,
    };
    let headers = req.headers().clone();
    // REVIEW-auth H1: capped stream read at the route's Node parser ceiling.
    let post = match read_post_body(req).await {
        Ok(p) => p,
        Err(res) => return res,
    };
    let raw = match parse_raw_image(&post.parts.headers, &post.bytes) {
        Ok(Some(b)) if b.len() >= MIN_IMAGE_BYTES => b,
        // req.body not a Buffer → Missing image — but only when the outer
        // bigJson actually parsed it: a json-CT body that bigJson chokes on
        // (binary junk) is Node's own 500, so Forward and let it answer.
        // A short raw image is Node's `req.body.length < 100` arm.
        Ok(Some(_)) => return missing_image(),
        Ok(None) if parse_outer_json(&post.parts.headers, &post.bytes).is_ok() => {
            return missing_image()
        }
        // bigJson SyntaxError → global 500 (raw Err is unreachable: 413 above).
        _ => return forward_or_500(&st, post.clone_for_forward()).await,
    };
    let mut extra: Vec<(&'static str, String)> = Vec::new();
    push_scan_identity(&headers, uid, &mut extra);
    let t0 = now_ms();
    match call_bytes("/api/scan-frame", raw, "image/jpeg", &extra).await {
        Up::Resp {
            status: 200,
            json: Some(v),
            ..
        } if truthy(v.get("ok")) => frame_success(&st, pool, v, post, t0).await,
        Up::Resp { status, json, .. } => sidecar_reject(status, json),
        up => upstream_error(&up),
    }
}

/// The frame success leg: hydrate every sidecar result (one blocking-pool
/// hop), rebuild the candidates rows and answer
/// `{ok, frame?, candidates, results, timings(+proxy_ms)}`.
async fn frame_success(
    st: &AppState,
    pool: std::sync::Arc<crate::db::DbPool>,
    v: Value,
    post: super::PostBody,
    t0: u64,
) -> Response {
    // Node: r.data?.ok truthy on a non-object then .map on
    // undefined → TypeError → catch → 502 arm.
    let Value::Object(fields) = &v else {
        return sidecar_service_error();
    };
    let Ok(results_in) = js_or_array(&v, "results") else {
        return sidecar_service_error();
    };
    let miss = miss_policy(st);
    if miss == MissPolicy::AnswerLocally {
        let ids: Vec<String> = results_in.iter().flat_map(fetch_ids_of).collect();
        prefetch_ids(st, &ids).await;
    }
    // M5 (REVIEW): the checkout + hydrate loop is ONE blocking-pool
    // leg — db.rs get() parks on the live-cap Condvar, which must
    // never happen on a worker (cardscan_park frame pin).
    let results: Vec<Value> =
        match hydrate_results_leg(pool, results_in, miss, CachedMark::Keep).await {
            ScanLeg::Done(r) => r,
            ScanLeg::Pool | ScanLeg::Throw => return sidecar_service_error(),
            ScanLeg::Forward => {
                // Standalone: Hydrate::Forward cannot occur (fetch_on_miss is
                // false); only a SQLite fault lands here.
                return forward_or_500(st, post.into_request()).await;
            }
        };
    let Ok(cands) = js_or_array(&v, "candidates") else {
        return sidecar_service_error();
    };
    // c.number on null → TypeError → catch → 502 arm.
    let Some(candidates) = candidate_rows(&cands) else {
        return sidecar_service_error();
    };
    let mut timings = match fields.get("timings") {
        Some(Value::Object(t)) => t.clone(),
        _ => Map::new(),
    };
    timings.insert("proxy_ms".into(), Value::from(now_ms() as i64 - t0 as i64));
    let mut body = Map::new();
    body.insert("ok".into(), Value::Bool(true));
    // `JSON.stringify` drops undefined: frame rides only when present.
    if let Some(f) = fields.get("frame") {
        body.insert("frame".into(), f.clone());
    }
    body.insert("candidates".into(), Value::Array(candidates));
    body.insert("results".into(), Value::Array(results));
    body.insert("timings".into(), Value::Object(timings));
    res_json(StatusCode::OK, &Value::Object(body))
}

/// X-Scan-Client / X-Scan-Session forwarded on the frame leg, sanitized the
/// way Node's `sanitize()` calls do (session gets the `{uid}-` prefix).
fn push_scan_identity(
    headers: &axum::http::HeaderMap,
    uid: i64,
    extra: &mut Vec<(&'static str, String)>,
) {
    let via = sanitize(
        headers
            .get("x-scan-client")
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
        &|c| is_word_or(c, &[' ', '.', ':', '=', ',', '/', '-']),
        120,
    );
    if !via.is_empty() {
        extra.push(("x-scan-client", via));
    }
    let session_raw = headers
        .get("x-scan-session")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let session = sanitize(session_raw, &|c| is_word_or(c, &[]), 40);
    if !session.is_empty() {
        extra.push(("x-scan-session", format!("{uid}-{session}")));
    }
}

/// `candidates.map(c => ({number, box, quad, eligible, status}))` — reading
/// `c.number` off a null element throws (JS `TypeError` → route catch → 502),
/// which is what the `None` return models.
fn candidate_rows(cands: &[Value]) -> Option<Vec<Value>> {
    let mut candidates: Vec<Value> = Vec::with_capacity(cands.len());
    for c in cands {
        if c.is_null() {
            return None;
        }
        let mut m = Map::new();
        for k in ["number", "box", "quad", "eligible", "status"] {
            if let Some(x) = c.get(k) {
                m.insert(k.into(), x.clone());
            }
        }
        candidates.push(Value::Object(m));
    }
    Some(candidates)
}

/// POST /api/cardscan — `{cards:[...]}` → /api/scan-scene + the shared
/// `hydrate()` leg; a miss on a scryfall id forwards the whole request to Node
/// (its `getCardById` owns the Scryfall fetch lane).
pub async fn handle_scan(State(st): State<AppState>, req: Request) -> Response {
    if req.method() != Method::POST || !owns(&st) {
        return crate::proxy(State(st), req).await;
    }
    // M5 (REVIEW): auth via get_async (iter-83/84 marketplace shape).
    let (pool, _uid) = match post_auth(&st, req.headers()).await {
        Ok(v) => v,
        Err(res) => return node_exact(res).await,
    };
    // REVIEW-auth H1: capped stream read at the route's Node parser ceiling.
    let post = match read_post_body(req).await {
        Ok(p) => p,
        Err(res) => return res,
    };
    let Ok(body) = parse_outer_json(&post.parts.headers, &post.bytes) else {
        return forward_or_500(&st, post.clone_for_forward()).await;
    };
    let Some(cards) = scan_cards_arg(&body) else {
        return res_json(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({"ok":false,"error":"Expected 1-8 cards"}),
        );
    };
    // axios `JSON.stringify`s the object it POSTs; the client body was
    // parsed through strict express.json, so numbers are in JS-canonical
    // form on the Node leg too — `js_stringify` reproduces that exactly.
    let payload = js_stringify(&serde_json::json!({ "cards": cards }));
    match call_json(
        "/api/scan-scene",
        payload,
        "application/json",
        &[("x-scene-protocol", "3".into())],
        TIMEOUT,
    )
    .await
    {
        Up::Resp {
            status: 200,
            json: Some(v),
            ..
        } if truthy(v.get("ok")) => scan_success(&st, pool, v, post).await,
        Up::Resp { status, json, .. } => sidecar_reject(status, json),
        up => upstream_error(&up),
    }
}

/// The `{cards:[...]}` gate: a non-empty array of at most 8 entries.
fn scan_cards_arg(body: &Value) -> Option<Vec<Value>> {
    match body.get("cards") {
        Some(Value::Array(a)) if !a.is_empty() && a.len() <= 8 => Some(a.clone()),
        _ => None,
    }
}

/// The scan success leg: hydrate every result (one blocking-pool hop, no
/// `cached` slot) and answer `{ok, results, timings?}`.
async fn scan_success(
    st: &AppState,
    pool: std::sync::Arc<crate::db::DbPool>,
    v: Value,
    post: super::PostBody,
) -> Response {
    let Value::Object(fields) = &v else {
        return sidecar_service_error();
    };
    let Ok(results_in) = js_or_array(&v, "results") else {
        return sidecar_service_error();
    };
    let miss = miss_policy(st);
    if miss == MissPolicy::AnswerLocally {
        let ids: Vec<String> = results_in.iter().flat_map(fetch_ids_of).collect();
        prefetch_ids(st, &ids).await;
    }
    // M5 (REVIEW): checkout + hydrate loop in ONE blocking-pool leg
    // (cardscan_park scan pin).
    let results: Vec<Value> =
        match hydrate_results_leg(pool, results_in, miss, CachedMark::Skip).await {
            ScanLeg::Done(r) => r,
            ScanLeg::Pool | ScanLeg::Throw => return sidecar_service_error(),
            ScanLeg::Forward => {
                // Standalone: Hydrate::Forward cannot occur (fetch_on_miss is
                // false); only a SQLite fault lands here.
                return forward_or_500(st, post.into_request()).await;
            }
        };
    let mut body = Map::new();
    body.insert("ok".into(), Value::Bool(true));
    body.insert("results".into(), Value::Array(results));
    // `res.json` drops the undefined timings slot entirely.
    if let Some(t) = fields.get("timings") {
        body.insert("timings".into(), t.clone());
    }
    // fire-and-forget scene-complete (Node `.catch(() => {})`)
    tokio::spawn(async move {
        let _sent = call_json(
            "/api/scene-complete",
            "{}".into(),
            "application/json",
            &[],
            TIMEOUT,
        )
        .await;
    });
    res_json(StatusCode::OK, &Value::Object(body))
}
