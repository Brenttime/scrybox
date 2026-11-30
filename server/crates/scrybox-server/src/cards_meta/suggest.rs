// ---------------------------------------------------------------------------
// GET /api/suggest
// ---------------------------------------------------------------------------

use std::collections::HashSet;

use axum::{
    body::Body,
    extract::{Request, State},
    http::Method,
    response::Response,
};
use http_body_util::BodyExt;
use serde_json::{Map, Value};

use crate::decks_reads::js_trim;
use crate::mfx_payload::js_truthy;
use crate::sidecar::encode_uri_component;
use crate::AppState;

use super::{gate_core, js_len, local_base, obj, qs_or, res_json};

pub async fn handle_suggest(State(st): State<AppState>, req: Request) -> Response {
    if !st.owns("cards_meta") || req.method() != Method::GET || st.db.is_none() {
        return crate::proxy(State(st), req).await;
    }
    let query = req.uri().query().map(str::to_string);
    let headers = req.headers().clone();
    let (_pool, cond, _uid) = match gate_core(&st, &headers, &Method::GET) {
        Ok(v) => v,
        Err(res) => return *res,
    };
    let empty = || res_json(&obj(&[("suggestions", Value::Array(vec![]))]), &cond);
    // const q = String(req.query.q || '').trim()
    let q = js_trim(&qs_or(query.as_deref(), "q", "")).to_string();
    if js_len(&q) < 2 {
        return empty();
    }
    // if (!scryfallApi.LOCAL_SCRYFALL) return { suggestions: [] }
    let Some(base) = local_base(&st) else {
        return empty();
    };
    // q.slice(0, 80) — UTF-16 code units. A slice that splits a surrogate
    // pair leaves a lone surrogate in JS, where encodeURIComponent THROWS
    // URIError → the route's catch → {suggestions: []}. Same verdict here.
    let units: Vec<u16> = q.encode_utf16().take(80).collect();
    let Ok(clipped) = String::from_utf16(&units) else {
        return empty();
    };
    let Some(sugg) = suggest_sidecar(&st, &base, &clipped).await else {
        return empty();
    };
    let Some(arr) = suggestion_entries(sugg) else {
        return empty();
    };
    res_json(&obj(&[("suggestions", Value::Array(arr))]), &cond)
}

/// The sidecar `GET /api/suggest?q=…` leg: 2500 ms `AbortController`, any
/// timeout/transport/non-2xx/parse failure lands on the same
/// {suggestions: []} (None).
async fn suggest_sidecar(st: &AppState, base: &str, clipped: &str) -> Option<Vec<Value>> {
    let uri = format!("{base}/api/suggest?q={}", encode_uri_component(clipped));
    let uri = uri.parse::<hyper::Uri>().ok()?;
    let hreq = hyper::Request::get(uri).body(Body::empty()).ok()?;
    let Ok(Ok(res)) = tokio::time::timeout(
        std::time::Duration::from_millis(2500),
        crate::lsf::send(&st.client, hreq),
    )
    .await
    else {
        return None;
    };
    if !res.status().is_success() {
        return None;
    }
    let bytes = BodyExt::collect(res.into_body()).await.ok()?.to_bytes();
    let body_json: Value = serde_json::from_slice(&bytes).ok()?;
    body_json
        .get("suggestions")
        .and_then(|v| v.as_array())
        .cloned()
}

/// `filter`: s && s.name && !seen.has(lower) && seen.add(lower); slice 8;
/// `map`: `{name, set||'', type_line||'', image_small||'', id||''}`.
/// None = the JS catch fired (a truthy non-string name throws in
/// `.toLowerCase()`), which the route answers as {suggestions: []}.
fn suggestion_entries(sugg: Vec<Value>) -> Option<Vec<Value>> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<(Value /*name*/, Map<String, Value>)> = Vec::new();
    for s in sugg {
        let name_v = match &s {
            Value::Object(m) => m.get("name").cloned(),
            _ => None, // s non-object (incl. null): s.name undefined → skip
        };
        let name = match &name_v {
            Some(Value::String(n)) if !n.is_empty() => n.clone(),
            // truthy non-string name → .toLowerCase() throws → whole catch → []
            Some(v) if js_truthy(Some(v)) => return None,
            _ => continue,
        };
        let key = name.to_lowercase();
        if !seen.insert(key) {
            continue;
        }
        out.push((
            name_v.clone().unwrap_or(Value::String(String::new())),
            s.as_object().cloned().unwrap_or_default(),
        ));
        if out.len() == 8 {
            break;
        }
    }
    Some(
        out.into_iter()
            .map(|(name, m)| {
                let pick = |k: &str| -> Value {
                    match m.get(k) {
                        Some(v) if js_truthy(Some(v)) => v.clone(),
                        _ => Value::String(String::new()),
                    }
                };
                obj(&[
                    ("name", name),
                    ("set", pick("set")),
                    ("type_line", pick("type_line")),
                    ("image_small", pick("image_small")),
                    ("id", pick("id")),
                ])
            })
            .collect(),
    )
}
