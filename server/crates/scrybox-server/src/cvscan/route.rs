//! POST /api/scan-match (routes/collection.js:279): the rate limiter, body
//! gates, the blocking match sweep, card-cache hydration legs, and warm-up.

// ---------------------------------------------------------------------------
// POST /api/scan-match (routes/collection.js:279)
// ---------------------------------------------------------------------------

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use std::net::SocketAddr;

use serde_json::{Map, Value};
use std::sync::{Arc, OnceLock};

use crate::auth::bearer_token;
use crate::cards_tags::read_body;
use crate::cardscan;
use crate::ip_limit::{self, FixedWindowLimiter};
use crate::AppState;

use super::catalog::{is_built, load_all};
use super::engine::node_base64_decode;
use super::match_pipeline::{match_scan, parse_set_list};
use super::TOP_K;

/// `searchLimiter` cap: 300 requests per client IP per window. The 429
/// `Retry-After: "300;w=900"` header in `handle_scan_match` must stay in
/// sync with these two constants.
const SEARCH_LIMIT_MAX: u64 = 300;
/// `searchLimiter` window: 15 minutes, in milliseconds.
const SEARCH_LIMIT_WINDOW_MS: u64 = 15 * 60 * 1000;

/// express-rate-limit v8 searchLimiter twin: 300 / 15 min per client IP.
pub(crate) fn search_limiter() -> &'static FixedWindowLimiter {
    static L: OnceLock<FixedWindowLimiter> = OnceLock::new();
    L.get_or_init(|| FixedWindowLimiter::new(SEARCH_LIMIT_MAX, SEARCH_LIMIT_WINDOW_MS))
}

pub(crate) use crate::util::now_ms_u64 as now_ms;

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0 && !f.is_nan()).unwrap_or(true),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

fn owns(st: &AppState) -> bool {
    st.owns("scan_match")
}

/// getCardById's cache leg only (SELECT * FROM card_cache WHERE id = ? then
/// parseCardRow). A miss means Node WOULD FETCH from Scryfall — unit-6a
/// hydration policy: Forward the whole request rather than half-answer.
enum Hydrate {
    Done(Map<String, Value>),
    Unchanged(Map<String, Value>),
    Forward,
}

fn hydrate_candidate(
    conn: &rusqlite::Connection,
    cand: &Map<String, Value>,
    lang_name: &str,
    fetch_exhausted: bool,
) -> Result<Hydrate, String> {
    use rusqlite::types::Value as SqlValue;
    let card_id = match cand.get("cardId") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => return Ok(Hydrate::Unchanged(cand.clone())),
    };
    let row = crate::decks_reads::one_row(conn, "SELECT * FROM card_cache WHERE id = ?1", &[SqlValue::Text(card_id.clone())])
        .map_err(|e| e.to_string())?;
    let Some(row) = row else {
        // Node would scryGet(/cards/<uuid>) + cacheCards → Forward. When the
        // fetch leg already ran here (standalone), a miss is Node's
        // `if (!card) return cand`.
        if fetch_exhausted {
            return Ok(Hydrate::Unchanged(cand.clone()));
        }
        return Ok(Hydrate::Forward);
    };
    let card = Value::Object(crate::decks_reads::parse_card_row(&row).map_err(|_| "parseCardRow".to_string())?);

    // getPrintingInLang(card.set_id, card.number, langName) — cache-only leg.
    let (_code, scry) = crate::search::lang_codes(Some(lang_name));
    let mut use_card = card.clone();
    if scry != "en" {
        let set_id = card.get("set_id").cloned().unwrap_or(Value::Null);
        let number = card.get("number").cloned().unwrap_or(Value::Null);
        let set_str = match &set_id {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => crate::mfx_payload::js_to_string(other),
        };
        if !set_str.is_empty() && truthy(Some(&number)) {
            let name = crate::search::to_name(Some(&scry));
            let number_str = if number.is_string() {
                number.as_str().unwrap_or_default().to_string()
            } else {
                crate::mfx_payload::js_to_string(&number)
            };
            let loc = crate::decks_reads::one_row(
                conn,
                "SELECT * FROM card_cache WHERE set_id = ?1 AND number = ?2 AND language = ?3 LIMIT 1",
                &[SqlValue::Text(set_str.to_lowercase()), SqlValue::Text(number_str), SqlValue::Text(name)],
            )
            .map_err(|e| e.to_string())?;
            match loc {
                Some(loc_row) => {
                    use_card = Value::Object(
                        crate::decks_reads::parse_card_row(&loc_row).map_err(|_| "parseCardRow".to_string())?,
                    );
                }
                None if fetch_exhausted => {
                    // getPrintingInLang null → `localized || card`.
                }
                None => {
                    // Node would scryGet the localized printing → Forward.
                    return Ok(Hydrate::Forward);
                }
            }
        }
    }

    // {...cand, name, set, number, card} — existing keys keep their position,
    // the four hydration keys append in this order.
    let mut out = cand.clone();
    out.insert("name".into(), use_card.get("name").cloned().unwrap_or(Value::Null));
    out.insert("set".into(), use_card.get("set_id").cloned().unwrap_or(Value::Null));
    out.insert("number".into(), use_card.get("number").cloned().unwrap_or(Value::Null));
    out.insert("card".into(), use_card);
    Ok(Hydrate::Done(out))
}

/// POST /api/scan-match — cvScan.match() twin: body/auth gates, rate limit,
/// data-URL image decode, `match_scan` on the blocking pool, candidate
/// hydration, and the res.json reply with the limiter headers.
pub async fn handle_scan_match(State(st): State<AppState>, cc: ConnectInfo<SocketAddr>, req: Request) -> Response {
    if req.method() != axum::http::Method::POST || !owns(&st) {
        return crate::proxy(State(st), req).await;
    }
    // authenticateToken (global /api gate, runs before bigJson + the limiter).
    // M5 (REVIEW) same-class (iter-55): auth via get_async (idle-pop /
    // blocking-pool hop, never a worker park) — marketplace iter-83/84 shape,
    // cardscan_park scan_match pin (red-before-fix measured).
    let pool = match st.db.as_ref() {
        Some(p) => p.clone(),
        None => return crate::proxy(State(st), req).await,
    };
    let token = bearer_token(req.headers()).map(|s| s.to_string());
    let user = match crate::auth::authenticate_async(&pool, token.as_deref(), false).await {
        Ok(u) => u,
        Err(res) => {
            // Auth failed with a body still queued: drain-and-discard with
            // Node-comparable bounds (REVIEW-auth.md H1 — the old
            // to_bytes(.., usize::MAX) "drain" buffered the whole stream).
            let (_parts, mut body) = req.into_parts();
            crate::drain_request_body(&mut body).await;
            return res;
        }
    };
    // Node bumps the user's stats generation on this authenticated POST
    // (invalidateOnWrite runs before the collection router).
    crate::stats::on_native_write(&st, user.id);

    // authenticateToken has passed; this is a bigJson path (server.js:461) —
    // the post-auth parser 413s on >15mb JSON, everything else rides the
    // parser-skip semantics with an empty body.
    let (parts, bytes, oversize) = read_body(req, crate::collection_writes::BODY_BIG).await;
    if oversize && crate::collection_writes::is_json_ct(&parts.headers) {
        return crate::collection_writes::too_large();
    }
    let headers = parts.headers.clone();
    let body = match cardscan::parse_outer_json(&headers, &bytes) {
        Ok(v) => v,
        // strict bigJson rejects scalars/null/oversize — Node's parser owns
        // that error page; replay the untouched request.
        // Node-zero: bigJson's SyntaxError reaches the global handler's 500
        // (server.js:634) BEFORE the limiter counts the request.
        Err(_) if cardscan::standalone(&st) => return crate::collection_writes::internal_error(),
        Err(_) => return crate::proxy(State(st), replay(parts, bytes, headers)).await,
    };

    // searchLimiter AFTER auth (Node's middleware order): 300 / 15 min / IP.
    let peer = Some(cc.0.ip());
    let key = ip_limit::client_ip_key(peer, &headers, &st.trust_proxy);
    let verdict = search_limiter().hit(&key, now_ms());
    let limit_headers = |mut res: Response| -> Response {
        let h = res.headers_mut();
        h.insert("ratelimit-policy", HeaderValue::from_static("300;w=900"));
        h.insert("ratelimit-limit", HeaderValue::from_static("300"));
        // INFALLIBLE: decimal integer strings are always valid header values.
        h.insert("ratelimit-remaining", HeaderValue::from_str(&verdict.remaining.to_string()).expect("digits are a valid header"));
        // INFALLIBLE: decimal integer strings are always valid header values.
        h.insert("ratelimit-reset", HeaderValue::from_str(&verdict.reset_secs.to_string()).expect("digits are a valid header"));
        if verdict.blocked {
            // INFALLIBLE: decimal integer strings are always valid header values.
            h.insert("retry-after", HeaderValue::from_str(&verdict.reset_secs.to_string()).expect("digits are a valid header"));
        }
        res
    };
    if verdict.blocked {
        return limit_headers(crate::cards_tags::json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many searches. Please slow down and try again shortly.",
        ));
    }

    // const { image, set = '', lang, cropped = false } = req.body || {}
    let body_obj: Map<String, Value> = match body {
        Value::Object(m) => m,
        // body-parser strict accepts arrays too; destructuring an array
        // yields all-undefined → the Missing image 400 below.
        _ => Map::new(),
    };
    let image = match body_obj.get("image") {
        Some(Value::String(s)) => s.clone(),
        _ => {
            return limit_headers(cardscan::res_json(
                StatusCode::BAD_REQUEST,
                &serde_json::json!({ "error": "Missing image" }),
            ));
        }
    };
    if image.is_empty() {
        return limit_headers(cardscan::res_json(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({ "error": "Missing image" }),
        ));
    }
    let base64 = match image.find(',') {
        Some(i) => image[i + 1..].to_string(),
        None => image.clone(),
    };
    let buf = node_base64_decode(&base64);
    // Node: decoded length < 100 → 400 'Invalid image data'.
    const MIN_IMAGE_BYTES: usize = 100;
    if buf.len() < MIN_IMAGE_BYTES {
        return limit_headers(cardscan::res_json(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({ "error": "Invalid image data" }),
        ));
    }
    let lang_input: Option<String> = match body_obj.get("lang") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(crate::mfx_payload::js_to_string(other)),
    };
    let lang_name = crate::search::to_name(lang_input.as_deref());
    let cropped = truthy(body_obj.get("cropped"));

    // Node's order: the isBuilt gate is checked BEFORE the match() call, and
    // parseSetList only throws while evaluating match()'s arguments — so a
    // not-built language with a garbage `set` answers 503, not 500.
    if !is_built("mtg", &lang_name) {
        return limit_headers(cardscan::res_json(
            StatusCode::SERVICE_UNAVAILABLE,
            &serde_json::json!({
                "lang": lang_name,
                "candidates": [],
                "verified": false,
                "notBuilt": true,
                "error": "No scan catalog is built for this language yet. An admin can build one from Settings → Scan catalogs.",
            }),
        ));
    }
    let sets = match parse_set_list(body_obj.get("set")) {
        Ok(s) => s,
        // set is a number/object/array: (set||'').split throws upstream → 500.
        Err(_) => {
            return limit_headers(cardscan::res_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &serde_json::json!({ "error": "Scan match failed" }),
            ));
        }
    };
    // No ORT dylib configured → the pipeline cannot run here; Node (with its
    // own bundled runtime) answers the whole request.
    if std::env::var("ORT_DYLIB_PATH").unwrap_or_default().is_empty() {
        // Node-zero: no runtime and nobody to forward to — the model load
        // failing inside Node's try is its catch-all 500.
        if cardscan::standalone(&st) {
            tracing::error!("scan-match: ORT_DYLIB_PATH unset in standalone mode");
            return limit_headers(cardscan::res_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &serde_json::json!({ "error": "Scan match failed" }),
            ));
        }
        return crate::proxy(State(st), replay(parts, bytes, headers)).await;
    }

    let pool2 = pool.clone();
    let job = {
        let buf = buf.clone();
        let sets = sets.clone();
        let lang_name2 = lang_name.clone();
        tokio::task::spawn_blocking(move || match_scan(&buf, "mtg", TOP_K, &sets, Some(&lang_name2), cropped, &pool2))
    };
    let result = match job.await {
        Ok(Ok(v)) => v,
        // Node's catch prints the message and answers the same 500 either way.
        other => {
            match &other {
                Ok(Err(e)) => tracing::warn!("scan-match match_scan failed: {}", e.0),
                Err(join) => tracing::warn!("scan-match match_scan panicked: {join}"),
                Ok(Ok(_)) => {}
            }
            return limit_headers(cardscan::res_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &serde_json::json!({ "error": "Scan match failed" }),
            ));
        }
    };

    // Hydrate candidates ({name,set,number,card}); any would-fetch forwards the
    // WHOLE request so Node re-runs it end-to-end (unit-6a policy).
    let mut result = match result {
        Value::Object(m) => m,
        _ => {
            return limit_headers(cardscan::res_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &serde_json::json!({ "error": "Scan match failed" }),
            ));
        }
    };
    let cands = result
        .get("candidates")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // Standalone (no Node upstream): there is nobody to Forward to, so run
    // Node's own fetch legs here — getCardById / getPrintingInLang scryGet +
    // cacheCards for every card_cache miss — then hydrate with misses mapped
    // to Node's null arms instead of Forward.
    let standalone = st.cfg.node_upstream.is_empty();
    if standalone {
        prefetch_missing(&st.scry, &pool, &cands, &lang_name).await;
    }
    // M5 (REVIEW) same-class (iter-55): the pool checkout + hydrate loop run
    // on the blocking pool (ONE hop), never inline on the runtime worker —
    // db.rs get() parks on the live-cap Condvar and a parked worker starves
    // the runtime (iter-82 shape; cardscan ScanLeg iter-54 / marketplace
    // iter-83/84 twin). Pool/Forward map to the exact same folds the inline
    // code produced; a join panic mirrors the Forward arm (DB fault → 500).
    enum ScanMatchLeg {
        Done(Vec<Value>),
        Pool,
        Forward,
    }
    let pool_h = pool.clone();
    let cands_h = cands.clone();
    let lang_h = lang_name.clone();
    let leg = tokio::task::spawn_blocking(move || -> ScanMatchLeg {
        let conn = match pool_h.get() {
            Ok(c) => c,
            Err(_) => return ScanMatchLeg::Pool,
        };
        let mut hydrated = Vec::with_capacity(cands_h.len());
        for cand in &cands_h {
            let cand_map = match cand {
                Value::Object(m) => m.clone(),
                other => {
                    hydrated.push(other.clone());
                    continue;
                }
            };
            match hydrate_candidate(&conn, &cand_map, &lang_h, standalone) {
                Ok(Hydrate::Done(m)) => hydrated.push(Value::Object(m)),
                Ok(Hydrate::Unchanged(m)) => hydrated.push(Value::Object(m)),
                // would-fetch or DB oddity: whole-request replay to Node.
                Ok(Hydrate::Forward) | Err(_) => {
                    tracing::warn!(card = ?cand_map.get("cardId"), "scan-match hydrate Forward-to-Node");
                    return ScanMatchLeg::Forward;
                }
            }
        }
        ScanMatchLeg::Done(hydrated)
    })
    .await
    .unwrap_or_else(|join| {
        tracing::warn!("scan-match hydrate panicked: {join}");
        ScanMatchLeg::Forward
    });
    let hydrated = match leg {
        ScanMatchLeg::Done(h) => h,
        ScanMatchLeg::Pool => {
            return limit_headers(cardscan::res_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &serde_json::json!({ "error": "Scan match failed" }),
            ));
        }
        ScanMatchLeg::Forward => {
            // Standalone: Forward is impossible (fetch_exhausted); a DB
            // fault is a throw inside Node's try → its 500.
            if standalone {
                return limit_headers(cardscan::res_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &serde_json::json!({ "error": "Scan match failed" }),
                ));
            }
            return crate::proxy(State(st), replay(parts, bytes, headers)).await;
        }
    };
    result.insert("candidates".into(), Value::Array(hydrated));
    limit_headers(cardscan::res_json(StatusCode::OK, &Value::Object(result)))
}

/// `scryfallApi.getCardById` with its fetch leg: card_cache first, else
/// `scryGet('/cards/<rawId>')` → `cacheCards([normalizeCard(data)])`. None =
/// Node's null (404, transport error, or a throwing cache write).
pub(crate) async fn fetch_card_by_id(
    scry: &crate::scryfall::Scry,
    pool: &Arc<crate::db::DbPool>,
    card_id: &str,
) -> Option<Map<String, Value>> {
    use rusqlite::types::Value as SqlValue;
    {
        // M5: the cache read must not park a runtime worker on the live-cap
        // Condvar (cardscan handlers prefetch through here; cardscan_park pins).
        let conn = pool.get_async().await.ok()?;
        if let Some(row) = crate::decks_reads::one_row(&conn, "SELECT * FROM card_cache WHERE id = ?1", &[SqlValue::Text(card_id.to_string())]).ok()? {
            return crate::decks_reads::parse_card_row(&row).ok();
        }
    }
    let raw = card_id.strip_prefix("mtg-").unwrap_or(card_id);
    let path = format!("/cards/{}", crate::sidecar::encode_uri_component(raw));
    let v = match scry.get_opt(&path, &crate::scryfall::ScryOpts::default()).await {
        Ok(Some(v)) if v.is_object() => v,
        _ => return None,
    };
    let norm = crate::sidecar::normalize_card(&v, &crate::search::to_name(None));
    let pool = Arc::clone(pool);
    let n2 = norm.clone();
    let wrote = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let conn = pool.get().map_err(|e| e.to_string())?;
        crate::card_cache::cache_normalized_cards(&conn, std::slice::from_ref(&n2)).map_err(|e| e.to_string())
    })
    .await;
    match wrote {
        Ok(Ok(())) => Some(norm),
        _ => None,
    }
}

/// Standalone twin of the fetch halves of Node's `scryfallApi.getCardById`
/// (`scryGet('/cards/<rawId>')` → `cacheCards([normalizeCard(data)])`) and
/// `getPrintingInLang` (`scryGet('/cards/<set>/<number>/<code>')`, kept only
/// when Scryfall really answered in that language). Every failure is Node's
/// swallowed catch → null; the caller then hydrates with `fetch_exhausted`.
pub(crate) async fn prefetch_missing(
    scry: &crate::scryfall::Scry,
    pool: &Arc<crate::db::DbPool>,
    cands: &[Value],
    lang_name: &str,
) {
    use rusqlite::types::Value as SqlValue;
    let (want_code, scry_code) = crate::search::lang_codes(Some(lang_name));
    let opts = crate::scryfall::ScryOpts::default();
    let cache = |norm: Map<String, Value>| {
        let pool = Arc::clone(pool);
        async move {
            let _ = tokio::task::spawn_blocking(move || -> Result<(), String> {
                let conn = pool.get().map_err(|e| e.to_string())?;
                crate::card_cache::cache_normalized_cards(&conn, std::slice::from_ref(&norm))
                    .map_err(|e| e.to_string())
            })
            .await;
        }
    };
    for cand in cands {
        let Some(card_id) = cand.get("cardId").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let lookup = |sql: &'static str, params: Vec<SqlValue>| -> Option<Map<String, Value>> {
            let conn = pool.get().ok()?;
            let row = crate::decks_reads::one_row(&conn, sql, &params).ok()??;
            crate::decks_reads::parse_card_row(&row).ok()
        };
        let card = fetch_card_by_id(scry, pool, card_id).await;
        let Some(card) = card else { continue };
        if scry_code == "en" {
            continue;
        }
        let js = |v: Option<&Value>| match v {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(o) => crate::mfx_payload::js_to_string(o),
        };
        let set = js(card.get("set_id")).to_lowercase();
        let number = js(card.get("number"));
        if set.is_empty() || number.is_empty() {
            continue;
        }
        let name = crate::search::to_name(Some(&scry_code));
        if lookup(
            "SELECT * FROM card_cache WHERE set_id = ?1 AND number = ?2 AND language = ?3 LIMIT 1",
            vec![SqlValue::Text(set.clone()), SqlValue::Text(number.clone()), SqlValue::Text(name.clone())],
        )
        .is_some()
        {
            continue;
        }
        let path = format!(
            "/cards/{}/{}/{}",
            crate::sidecar::encode_uri_component(&set),
            crate::sidecar::encode_uri_component(&number),
            scry_code
        );
        if let Ok(Some(v)) = scry.get_opt(&path, &opts).await {
            if v.is_object() {
                let norm = crate::sidecar::normalize_card(&v, &name);
                let got = crate::search::lang_codes(norm.get("language").and_then(Value::as_str)).0;
                if got == want_code {
                    cache(norm).await;
                }
            }
        }
    }
}

fn replay(parts: axum::http::request::Parts, bytes: Vec<u8>, headers: HeaderMap) -> Request {
    let mut req = Request::from_parts(parts, Body::from(bytes));
    *req.headers_mut() = headers;
    req
}

/// Boot-warm opt-in (Gate D iter-23; owner ruling 2026-11-11 — heavy assets
/// load lazily on first use). Node's server.js warms cvScan at boot; Rust
/// does NOT unless SCRYBOX_CVSCAN_WARM is 1/true: the eager warm pins ~168
/// MB of VmHWM (ort dylib + ONNX sessions + English catalog npz + rowSets)
/// from t=0 with zero request demand. match_scan() lazy-loads and caches on
/// first use either way, so opt-out only shifts the cost to the first
/// scan-match request.
pub fn warm_requested() -> bool {
    std::env::var("SCRYBOX_CVSCAN_WARM")
        .map(|v| v == "1" || v == "true")
        .unwrap_or(false)
}

/// server.js startup warm twin: preload models + the English catalog so the
/// first scan pays npz/ORT init costs once, at boot, not in a request.
/// Gated by warm_requested() — opt-in since Gate D iter-23.
pub fn spawn_warm() {
    tokio::spawn(async move {
        let _ = tokio::task::spawn_blocking(|| {
            if is_built("mtg", "English") {
                let _ = load_all("mtg", None);
            }
        })
        .await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    // MVP standalone: a card_cache miss used to Forward the whole scan-match
    // request to Node — with no Node upstream that was a 502 for every scan
    // whose candidate the install had never cached. The fetch legs now run
    // locally (getCardById / getPrintingInLang twins).
    async fn scry_mock() -> (crate::scryfall::Scry, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use axum::{routing::get, Router, extract::Path, response::IntoResponse};
        let hits = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let h2 = hits.clone();
        let card = |id: &str, lang: &str, name: &str| serde_json::json!({
            "object": "card", "id": id, "name": name, "lang": lang, "printed_name": name,
            "set": "eld", "set_name": "Throne of Eldraine", "collector_number": "126",
            "rarity": "common", "type_line": "Instant", "cmc": 2.0, "color_identity": ["R"],
            "image_uris": {"normal": "http://x/n.jpg"}, "prices": {"usd": "0.10"}
        });
        let r = Router::new()
            .route("/cards/{id}", get({ let h = h2.clone(); move |Path(id): Path<String>| { let h = h.clone(); async move {
                h.lock().unwrap().push(format!("/cards/{id}"));
                if id == "aaaaaaaa-0000-0000-0000-000000000001" {
                    axum::Json(card(&id, "en", "Fling")).into_response()
                } else {
                    (StatusCode::NOT_FOUND, axum::Json(serde_json::json!({"object":"error","status":404}))).into_response()
                }
            }}}))
            .route("/cards/{set}/{num}/{lang}", get({ let h = h2.clone(); move |Path((set, num, lang)): Path<(String, String, String)>| { let h = h.clone(); async move {
                h.lock().unwrap().push(format!("/cards/{set}/{num}/{lang}"));
                axum::Json(card("aaaaaaaa-0000-0000-0000-0000000000ja", &lang, "Fling-ja")).into_response()
            }}}));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, r).await.unwrap() });
        let scry = crate::scryfall::Scry::new(crate::scryfall::ScryEnv {
            local: false,
            local_url: format!("http://{addr}"),
            base_url: format!("http://{addr}"),
            gap_scale: 0.0,
        });
        (scry, hits)
    }

    fn mvp_pool() -> (tempfile::TempDir, Arc<crate::db::DbPool>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        rusqlite::Connection::open(&path).unwrap()
            .execute_batch(include_str!("../../tests/schema_fixture.sql")).unwrap();
        (dir, Arc::new(crate::db::DbPool::open(path, 2).unwrap()))
    }

    #[tokio::test]
    async fn standalone_prefetch_hydrates_card_cache_miss() {
        let (scry, hits) = scry_mock().await;
        let (_d, pool) = mvp_pool();
        let cands = vec![
            serde_json::json!({"cardId": "mtg-aaaaaaaa-0000-0000-0000-000000000001", "score": 0.9}),
            serde_json::json!({"cardId": "mtg-aaaaaaaa-0000-0000-0000-00000000dead", "score": 0.1}),
        ];
        prefetch_missing(&scry, &pool, &cands, "English").await;
        let conn = pool.get().unwrap();
        // Fetched + cached: hydrates fully (was Forward → standalone 502).
        match hydrate_candidate(&conn, cands[0].as_object().unwrap(), "English", true).unwrap() {
            Hydrate::Done(m) => {
                assert_eq!(m["name"], "Fling");
                assert_eq!(m["set"], "eld");
                assert_eq!(m["number"], "126");
            }
            _ => panic!("expected Done after standalone fetch"),
        }
        // Scryfall 404: Node's `if (!card) return cand` — unchanged, never Forward.
        match hydrate_candidate(&conn, cands[1].as_object().unwrap(), "English", true).unwrap() {
            Hydrate::Unchanged(m) => assert_eq!(&Value::Object(m), &cands[1]),
            _ => panic!("expected Unchanged for a Scryfall 404"),
        }
        // Proxy mode keeps the Forward contract.
        assert!(matches!(
            hydrate_candidate(&conn, cands[1].as_object().unwrap(), "English", false).unwrap(),
            Hydrate::Forward
        ));
        // A second prefetch is served from card_cache (no refetch of the hit).
        let n = hits.lock().unwrap().iter().filter(|h| h.ends_with("000000000001")).count();
        prefetch_missing(&scry, &pool, &cands[..1], "English").await;
        assert_eq!(hits.lock().unwrap().iter().filter(|h| h.ends_with("000000000001")).count(), n);
    }

    #[tokio::test]
    async fn standalone_prefetch_fetches_localized_printing() {
        let (scry, hits) = scry_mock().await;
        let (_d, pool) = mvp_pool();
        let cands = vec![serde_json::json!({"cardId": "mtg-aaaaaaaa-0000-0000-0000-000000000001"})];
        prefetch_missing(&scry, &pool, &cands, "Japanese").await;
        assert!(hits.lock().unwrap().iter().any(|h| h == "/cards/eld/126/ja"), "{:?}", hits.lock().unwrap());
        let conn = pool.get().unwrap();
        match hydrate_candidate(&conn, cands[0].as_object().unwrap(), "Japanese", true).unwrap() {
            Hydrate::Done(m) => assert_eq!(m["card"]["language"], "Japanese"),
            _ => panic!("expected localized Done"),
        }
    }
    #[test]
    fn boot_warm_is_opt_in() {
        // Gate D iter-23 (owner ruling: heavy assets lazy-load on first use).
        // The eager boot warm pinned ~168 MB of the 229 MB boot VmHWM floor;
        // default must be OFF, and 1/true must opt back into Node's shape.
        std::env::remove_var("SCRYBOX_CVSCAN_WARM");
        assert!(!warm_requested(), "default must be lazy");
        std::env::set_var("SCRYBOX_CVSCAN_WARM", "1");
        assert!(warm_requested());
        std::env::set_var("SCRYBOX_CVSCAN_WARM", "true");
        assert!(warm_requested());
        std::env::set_var("SCRYBOX_CVSCAN_WARM", "0");
        assert!(!warm_requested());
        std::env::set_var("SCRYBOX_CVSCAN_WARM", "yes");
        assert!(!warm_requested(), "only 1/true opt in");
        std::env::remove_var("SCRYBOX_CVSCAN_WARM");
    }

    #[test]
    fn truthy_js_table() {
        assert!(truthy(Some(&serde_json::json!([])))); // [] truthy
        assert!(truthy(Some(&serde_json::json!({}))));
        assert!(!truthy(Some(&serde_json::json!(""))));
        assert!(!truthy(Some(&serde_json::json!(0))));
        assert!(!truthy(Some(&Value::Null)));
        assert!(truthy(Some(&serde_json::json!("x"))));
    }
}
