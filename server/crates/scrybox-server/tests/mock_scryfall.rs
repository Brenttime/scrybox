//! Tiny scripted Scryfall stand-in for Lane B tests. One axum server per
//! test; responses (and per-endpoint hit counts + request bodies) come from
//! shared state so assertions can pin the contract the jobs rely on:
//! `GET /sets`, `POST /cards/collection` (75-identifier batches),
//! `GET /cards/search` (oracleid floor fills).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;

use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::Response;
use axum::Router;
use serde_json::Value;

/// Identifier-driven responder for `POST /cards/collection`.
type CollectionGenerator = Arc<dyn Fn(&Value) -> Value + Send + Sync>;

/// A failed `Result` inside the mock means the harness built a broken
/// fixture — the same programmer error `unwrap()` reports. Panicking aborts
/// the running test; no production path ever reaches these helpers.
#[track_caller]
fn fixture<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    // INFALLIBLE: reached only from test-harness code; a panic here is the
    // harness reporting a broken fixture (RUST-STANDARDS tests policy).
    result.expect("mock_scryfall fixture")
}

/// The scripted `statuses` lookup must carry an entry for the served hit;
/// absence means the test under-scripted its responses.
#[track_caller]
fn given<T>(option: Option<T>) -> T {
    // INFALLIBLE: the mock serves only script-driven requests; an absent
    // entry means the test under-scripted — a harness bug, never runtime.
    option.expect("mock_scryfall script")
}

/// Lock one of the mock's in-process mutexes. A poisoned mutex here means a
/// previous test panicked while holding it — a red suite either way.
#[track_caller]
fn shared<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // INFALLIBLE: these mutexes guard in-process mock state only; nothing
    // user-controlled runs while they are held, so they can never be poisoned.
    mutex.lock().expect("mock_scryfall stub lock")
}

#[derive(Default)]
pub struct MockState {
    /// `GET /sets` response body.
    pub sets: Mutex<Value>,
    /// `POST /cards/collection` responses, one per batch (last repeats).
    pub collection_batches: Mutex<Vec<Value>>,
    /// `GET /cards/search` response body.
    pub search: Mutex<Value>,
    /// `GET /api/suggest` response body (`cards_meta` port).
    pub suggest: Mutex<Value>,
    /// Per-key status scripts: "GET /sets" -> [429, 200] (last entry
    /// repeats once the script is exhausted).
    pub statuses: Mutex<HashMap<String, Vec<u16>>>,
    /// Identifier-driven `/cards/collection` responder: when set (and
    /// `collection_batches` is empty), each POST answers from the REQUEST's
    /// identifiers — gen(identifier) per entry — so a sweep test never has
    /// to pre-script chunks whose order it cannot know (`sweep_rows` follows
    /// SQL order, not insertion order).
    pub collection_generator: Mutex<Option<CollectionGenerator>>,
    /// Retry-After value for scripted 429s.
    pub retry_after: Mutex<Option<String>>,
    /// Every request: (METHOD path?query, raw body).
    pub hits: Mutex<Vec<(String, String)>>,
}

impl MockState {
    pub fn hits_for(&self, prefix: &str) -> Vec<(String, String)> {
        shared(&self.hits)
            .iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .cloned()
            .collect()
    }

    fn next_status(&self, key: &str) -> u16 {
        // The current hit is already recorded when this runs: index with
        // count-1 so a script [429, 200] serves 429 first, 200 after.
        // Count hits for the bare key AND any "?query" form of it (seed_cards
        // scripts GET /cards/search?q=set:<code>, whose hit keys carry the
        // query). Scripts keyed WITH a query still match exactly only.
        let prefix = format!("{key}?");
        let hits = shared(&self.hits)
            .iter()
            .filter(|(k, _)| k == key || k.starts_with(&prefix))
            .count()
            .saturating_sub(1);
        let script = shared(&self.statuses);
        match script.get(key) {
            Some(v) if !v.is_empty() => *given(v.get(hits).or_else(|| v.last())),
            _ => 200,
        }
    }
}

fn json_resp(status: StatusCode, body: &Value, headers: Option<(&str, String)>) -> Response {
    let mut b = Response::builder()
        .status(status)
        .header(axum::http::header::CONTENT_TYPE, "application/json");
    if let Some((k, v)) = headers {
        b = b.header(k, v);
    }
    fixture(b.body(Body::from(body.to_string())))
}

/// Rate-limit arm: scripted 429 with the optional Retry-After header.
fn rate_limited(state: &MockState) -> Response {
    let ra = shared(&state.retry_after).clone();
    json_resp(
        StatusCode::TOO_MANY_REQUESTS,
        &serde_json::json!({"status_code": 429}),
        ra.map(|v| (axum::http::header::RETRY_AFTER.as_str(), v)),
    )
}

/// `POST /cards/collection` arm: identifier-object guard, then the
/// generator responder (when the batch queue is empty) or the scripted
/// per-batch queue (last batch repeats).
fn collection_response(state: &MockState, body: &str) -> Response {
    // The real API takes identifier OBJECTS ({id} |
    // {set,collector_number} | {name}) and 400s anything
    // else — mirror that or the port could regress to the
    // string form the tests once (wrongly) blessed.
    let req: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let bad = req["identifiers"]
        .as_array()
        .is_none_or(|a| a.iter().any(|v| !v.is_object()));
    if bad {
        return json_resp(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({ "status_code": 400, "details": "identifier must be an object" }),
            None,
        );
    }
    let gen = shared(&state.collection_generator).clone();
    if let Some(gen) = gen.filter(|_| shared(&state.collection_batches).is_empty()) {
        let generated = req["identifiers"]
            .as_array()
            .map(|a| a.iter().map(|id| gen(id)).collect::<Vec<_>>())
            .unwrap_or_default();
        return json_resp(
            StatusCode::OK,
            &serde_json::json!({ "data": generated, "not_found": [] }),
            None,
        );
    }
    let batches = shared(&state.collection_batches);
    let idx = shared(&state.hits)
        .iter()
        .filter(|(k, _)| k.starts_with("POST /cards/collection"))
        .count()
        .saturating_sub(1);
    let batch = batches
        .get(idx)
        .or_else(|| batches.last())
        .cloned()
        .unwrap_or_else(|| serde_json::json!({"data": [], "not_found": []}));
    json_resp(StatusCode::OK, &batch, None)
}

/// Fallback router: records the hit, honours the status scripts, then serves
/// the scripted per-endpoint body.
async fn respond(state: Arc<MockState>, req: Request) -> Response {
    let method = req.method().to_string();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    let body_bytes = fixture(axum::body::to_bytes(req.into_body(), usize::MAX).await);
    let body = String::from_utf8_lossy(&body_bytes).to_string();
    let key = format!("{method} {path}");
    let hit_key = if query.is_empty() {
        key.clone()
    } else {
        format!("{key}?{query}")
    };
    shared(&state.hits).push((hit_key, body.clone()));
    let status = state.next_status(&key);
    if status == 429 {
        return rate_limited(&state);
    }
    if status >= 400 {
        return json_resp(
            fixture(StatusCode::from_u16(status)),
            &serde_json::json!({"status_code": status, "details": "mock"}),
            None,
        );
    }
    match (method.as_str(), path.as_str()) {
        ("GET", "/sets") => json_resp(StatusCode::OK, &shared(&state.sets), None),
        ("POST", "/cards/collection") => collection_response(&state, &body),
        ("GET", "/cards/search") => json_resp(StatusCode::OK, &shared(&state.search), None),
        ("GET", "/api/suggest") => json_resp(StatusCode::OK, &shared(&state.suggest), None),
        (m, p) => json_resp(
            StatusCode::NOT_FOUND,
            &serde_json::json!({"status_code": 404, "mock": format!("{m} {p}")}),
            None,
        ),
    }
}

pub async fn spawn_mock() -> (SocketAddr, Arc<MockState>) {
    let state = Arc::new(MockState::default());
    *shared(&state.sets) = serde_json::json!({"data": []});
    *shared(&state.search) = serde_json::json!({"data": [], "has_more": false});
    *shared(&state.suggest) = serde_json::json!({"suggestions": []});

    let app_state = Arc::clone(&state);
    let router = Router::new().fallback(move |req: Request| {
        let state = Arc::clone(&app_state);
        async move { respond(state, req).await }
    });

    let listener = fixture(tokio::net::TcpListener::bind("127.0.0.1:0").await);
    let addr = fixture(listener.local_addr());
    tokio::spawn(async move { fixture(axum::serve(listener, router).await) });
    (addr, state)
}

pub fn scry_for(addr: SocketAddr, gap_scale: f64) -> scrybox_server::scryfall::Scry {
    scrybox_server::scryfall::Scry::new(scrybox_server::scryfall::ScryEnv {
        local: false,
        local_url: String::new(),
        base_url: format!("http://{addr}"),
        gap_scale,
    })
}

/// A raw Scryfall card object (subset the ports read).
pub fn raw_card(id: &str, name: &str, set: &str, number: &str, usd: Option<f64>) -> Value {
    serde_json::json!({
        "id": id,
        "name": name,
        "set": set,
        "set_name": format!("{set} Set"),
        "collector_number": number,
        "lang": "en",
        "layout": "normal",
        "rarity": "common",
        "type_line": format!("Creature — Human {name}"),
        "colors": ["W"],
        "color_identity": ["W"],
        "cmc": 2,
        "image_uris": {"normal": format!("https://cards.example/{id}.png")},
        "prices": usd.map_or(Value::Null, |u| serde_json::json!({"usd": u.to_string(), "usd_foil": null, "usd_etched": null})),
        "oracle_text": "Test text.",
    })
}

#[test]
fn harness_self_check() {
    // This file is shared via `#[path]` from ~14 test crates AND compiled as
    // its own (consumer-less) test target. Touch the exported helpers here so
    // the standalone build keeps them honestly alive and the shape they
    // promise stays pinned in every compilation. The self-check itself only
    // makes sense once, in the standalone target: when included via
    // `#[path]`, module_path!() carries the consumer crate's prefix, so the
    // duplicate runs are skipped (the references above still keep the
    // helpers dead_code-clean in every target).
    if module_path!().contains("::") {
        return;
    }
    let card = raw_card("abc123", "Test Card", "10e", "1", Some(1.5));
    assert_eq!(card["id"], "abc123");
    assert_eq!(card["name"], "Test Card");
    assert_eq!(card["collector_number"], "1");
    assert_eq!(card["prices"]["usd"], "1.5");
    assert_eq!(
        raw_card("x", "Free", "10e", "1", None)["prices"],
        Value::Null
    );

    let state = Arc::new(MockState::default());
    shared(&state.hits).push(("GET /sets".to_string(), String::new()));
    assert_eq!(state.hits_for("GET /sets").len(), 1);
    assert_eq!(
        state.hits_for("POST /cards/collection"),
        Vec::<(String, String)>::new(),
        "unrequested endpoint must not record hits"
    );

    let addr = fixture("127.0.0.1:9".parse::<SocketAddr>());
    assert_eq!(scry_for(addr, 0.0).base_url(), "http://127.0.0.1:9");
}
