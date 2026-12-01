//! POST /api/cardscan/cards and POST /api/cardscan/choices — the two
//! card_cache-only routes (no sidecar leg).

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use serde_json::{Map, Value};

use crate::collection_writes::node_exact;
use crate::db::DbPool;
use crate::mfx_payload::js_to_string;
use crate::AppState;

use super::{forward_or_500, owns, post_auth, read_post_body, replay};
use crate::cardscan::body::parse_outer_json;
use crate::cardscan::hydrate::{hydrate, hydrate_ids, prefetch_ids, Choices, Hydrate, MissPolicy};
use crate::cardscan::js::scry_id_ok;
use crate::cardscan::respond::res_json;
use crate::cardscan::standalone;

/// POST /api/cardscan/cards — client-read results, `card_cache` only.
pub async fn handle_cards(State(st): State<AppState>, req: Request) -> Response {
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
    let (parts, bytes, headers) = (post.parts, post.bytes, post.headers);
    let Ok(body) = parse_outer_json(&parts.headers, &bytes) else {
        return forward_or_500(&st, replay(parts, bytes, headers)).await;
    };
    let Some(items) = client_results_arg(&body) else {
        return res_json(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({"ok":false,"error":"Expected 1-8 results"}),
        );
    };
    let Ok(ids) = client_result_ids(&items) else {
        return res_json(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({"ok":false,"error":"Invalid card id"}),
        );
    };
    let miss = if standalone(&st) {
        MissPolicy::AnswerLocally
    } else {
        MissPolicy::FetchUpstream
    };
    if miss == MissPolicy::AnswerLocally {
        prefetch_ids(&st, &ids).await;
    }
    // M5 (REVIEW): checkout + hydrate loop in ONE blocking-pool leg
    // (cardscan_park cards pin).
    let leg = cards_hydrate_leg(pool, items, miss).await;
    let results: Vec<Value> = match leg {
        Ok(r) => r,
        Err(()) => return forward_or_500(&st, replay(parts, bytes, headers)).await,
    };
    let mut body = Map::new();
    body.insert("ok".into(), Value::Bool(true));
    body.insert("results".into(), Value::Array(results));
    res_json(StatusCode::OK, &Value::Object(body))
}

/// The `{results:[...]}` gate: a non-empty array of at most 8 entries.
fn client_results_arg(body: &Value) -> Option<Vec<Value>> {
    match body.get("results") {
        Some(Value::Array(a)) if !a.is_empty() && a.len() <= 8 => Some(a.clone()),
        _ => None,
    }
}

/// Every item must carry a valid scryfall id (Err = the 400 'Invalid card
/// id' arm); returns the stringified ids in item order.
fn client_result_ids(items: &[Value]) -> Result<Vec<String>, ()> {
    let mut ids = Vec::with_capacity(items.len());
    for x in items {
        let idv = x
            .as_object()
            .and_then(|o| o.get("scryfallId"))
            .cloned()
            .unwrap_or(Value::Null);
        if x.is_null() || !scry_id_ok(&idv) {
            return Err(());
        }
        ids.push(js_to_string(&idv));
    }
    Ok(ids)
}

/// The /cards hydrate loop on one blocking-pool leg; Err = the Forward
/// arm (pool fault, hydrate Forward/Throw, or a join failure).
async fn cards_hydrate_leg(
    pool: Arc<DbPool>,
    items: Vec<Value>,
    miss: MissPolicy,
) -> Result<Vec<Value>, ()> {
    tokio::task::spawn_blocking(move || -> Result<Vec<Value>, ()> {
        let conn = pool
            .get()
            .map_err(|e| tracing::debug!(error = %e, "cardscan pool checkout failed"))?;
        let mut results: Vec<Value> = Vec::with_capacity(items.len());
        // Node maps each item through the SAME hydrate() with a synthetic
        // result: {ok:true, scene_number:x.number, title:x.title,
        // card:{id:x.scryfallId}, footer_ocr:{resolved_by:x.via}} — and
        // getCardById is NOT a plain cache read: a miss enters the Scryfall
        // fetch lane (`scryGet` + `cacheCards`),
        // whose outcome is observable (resolved card vs the 'not in the
        // card database yet' row). fetch_on_miss = true: any miss hands the
        // whole request to Node, which runs that fetch itself.
        for item in &items {
            match hydrate(&conn, &synthetic_card_result(item), miss) {
                Ok(Hydrate::Done(m)) => results.push(Value::Object(m)),
                Ok(Hydrate::Forward | Hydrate::Throw) | Err(_) => return Err(()),
            }
        }
        Ok(results)
    })
    .await
    .map_err(|e| tracing::debug!(error = %e, "cardscan hydrate leg join failed"))?
}

/// The synthetic sidecar result the /cards arm feeds `hydrate()` per client
/// item. `scene_number` must be ABSENT (not null) when the client omitted
/// number — hydrate's `JSON.stringify` then drops out.number, like
/// Node's `number: result.scene_number` with an undefined source.
fn synthetic_card_result(item: &Value) -> Value {
    let mut synth = Map::new();
    synth.insert("ok".into(), Value::Bool(true));
    if let Some(n) = item.get("number") {
        synth.insert("scene_number".into(), n.clone());
    }
    synth.insert(
        "title".into(),
        item.get("title").cloned().unwrap_or(Value::Null),
    );
    synth.insert(
        "card".into(),
        serde_json::json!({ "id": item.get("scryfallId").cloned().unwrap_or(Value::Null) }),
    );
    synth.insert(
        "footer_ocr".into(),
        serde_json::json!({ "resolved_by": item.get("via").cloned().unwrap_or(Value::Null) }),
    );
    Value::Object(synth)
}

/// POST /api/cardscan/choices — printing picker rows.
pub async fn handle_choices(State(st): State<AppState>, req: Request) -> Response {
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
    let (parts, bytes, headers) = (post.parts, post.bytes, post.headers);
    let Ok(body) = parse_outer_json(&parts.headers, &bytes) else {
        return forward_or_500(&st, replay(parts, bytes, headers)).await;
    };
    let ids: Vec<String> = match body.get("ids") {
        Some(Value::Array(a)) => a.iter().map(js_to_string).collect(),
        _ => vec![],
    };
    let is_standalone = standalone(&st);
    if is_standalone
        && ids.len() >= 2
        && ids.len() <= 8
        && ids.iter().all(|id| scry_id_ok(&Value::String(id.clone())))
    {
        prefetch_ids(&st, &ids).await;
    }
    // M5 (REVIEW): checkout + hydrate_choices in ONE blocking-pool leg
    // (cardscan_park choices pin).
    let outcome = choices_hydrate_leg(pool, ids).await;
    match outcome {
        Ok(Ok(Choices::Cards(cards))) => {
            let mut m = Map::new();
            m.insert("ok".into(), Value::Bool(true));
            m.insert("cards".into(), Value::Array(cards));
            res_json(StatusCode::OK, &Value::Object(m))
        }
        Ok(Ok(Choices::Null)) => res_json(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({"ok":false,"error":"Expected 2-8 card ids that exist"}),
        ),
        // Standalone: the fetch already ran — a still-missing id is
        // `hydrateChoices`' `cards.every(Boolean) ? cards : null` → 400.
        Ok(Ok(Choices::NeedsFetch)) if is_standalone => res_json(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({"ok":false,"error":"Expected 2-8 card ids that exist"}),
        ),
        Ok(Ok(Choices::NeedsFetch) | Err(())) | Err(()) => {
            forward_or_500(&st, replay(parts, bytes, headers)).await
        }
    }
}

/// The /choices hydrate leg on one blocking-pool hop.
async fn choices_hydrate_leg(
    pool: Arc<DbPool>,
    ids: Vec<String>,
) -> Result<Result<Choices, ()>, ()> {
    tokio::task::spawn_blocking(move || -> Result<Choices, ()> {
        let conn = pool
            .get()
            .map_err(|e| tracing::debug!(error = %e, "cardscan pool checkout failed"))?;
        hydrate_ids(&conn, &ids)
            .map_err(|e| tracing::debug!(error = %e, "choices hydrate_choices failed"))
    })
    .await
    .map_err(|e| tracing::debug!(error = %e, "cardscan hydrate leg join failed"))
}
