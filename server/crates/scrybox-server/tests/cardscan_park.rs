//! LANE B — cardscan M5 park pins (REVIEW M5 family, iter-83/84 marketplace
//! shape).
//!
//! `handle_frame` / `handle_cards` / `handle_choices` / `handle_scan`
//! previously ran synchronous `authenticate()` + `pool.get()` + hydrate ON
//! the runtime worker after their awaits (`prefetch_ids`). `DbPool::get()`
//! parks on the live-cap `Condvar`; a worker parked there starves the whole
//! runtime (iter-82 `ALL_mixed` freeze). Each pin runs the FULL standalone
//! arm (stub sidecar answers the scan leg, every card pre-cached) while the
//! pool's single live slot is held by a runtime task: if any handler step
//! parks the worker, the release task can never run and the request never
//! completes — the red-before-green signal. Fix shape: `authenticate_async` +
//! ONE `spawn_blocking` hop per DB leg (marketplace iter-83/84).

use std::sync::Arc;
use std::sync::Once;
use std::sync::OnceLock;

use scrybox_server::{app, AppState, Config};
use serde_json::{json, Value};
use tower::ServiceExt;

/// A failed `Result` here means the harness built a broken fixture — the
/// same programmer error `unwrap()` reports. Panicking aborts the running
/// test; no production path ever reaches these helpers.
#[track_caller]
fn fixture<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    // INFALLIBLE: reached only from test-harness code; a panic here is the
    // harness reporting a broken fixture (RUST-STANDARDS tests policy).
    result.expect("harness fixture")
}

mod mock_scryfall;

const UUID_A: &str = "aaaaaaaa-1111-1111-1111-111111111111";
const UUID_B: &str = "bbbbbbbb-2222-2222-2222-222222222222";
const UUID_D: &str = "dddddddd-4444-4444-4444-444444444444";

/// Mock sidecar (`CARDSCAN_URL` is boot-snapshotted once per test binary,
/// mirroring the `cardscan.rs` module-load const): the ok arms of
/// `/api/scan-frame` and `/api/scan-scene`, ok-everything elsewhere.
fn mock_sidecar() -> &'static str {
    static URL: OnceLock<String> = OnceLock::new();
    URL.get_or_init(|| {
        let std_l = fixture(std::net::TcpListener::bind("127.0.0.1:0"));
        fixture(std_l.set_nonblocking(true));
        let addr = fixture(std_l.local_addr());
        std::thread::spawn(move || {
            let rt = fixture(
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build(),
            );
            rt.block_on(async move {
                let l = fixture(tokio::net::TcpListener::from_std(std_l));
                let app = axum::Router::new().fallback(mock_fallback);
                fixture(axum::serve(l, app).await);
            });
        });
        format!("http://{addr}")
    })
}

/// JSON reply with the same headers the shared `BytesClient` connection pool
/// needs: see the CONNECTION: close note below.
fn mock_json(s: String) -> axum::response::Response {
    use axum::response::IntoResponse;
    (
        axum::http::StatusCode::OK,
        [
            (
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/json"),
            ),
            // Keep-alive reuse race (measured ~10% of binary runs): the
            // shared BytesClient pools one connection to this port across
            // pins; when the pool hands a detect request a connection the
            // server had just closed, the POST dies unretried → Up::Failed
            // → 502. close-after-response removes the reuse window.
            (
                axum::http::header::CONNECTION,
                axum::http::HeaderValue::from_static("close"),
            ),
        ],
        axum::body::Body::from(s),
    )
        .into_response()
}

async fn mock_fallback(req: axum::extract::Request) -> axum::response::Response {
    let path = req.uri().path().to_string();
    // INFALLIBLE: draining an owned in-memory request body cannot fail.
    let _body = axum::body::to_bytes(req.into_body(), usize::MAX)
        .await
        .expect("drain mock body");
    match path.as_str() {
        "/api/scan-frame" => mock_json(format!(
            r#"{{"ok":true,"frame":"data:image/jpeg;base64,Zg==","candidates":[{{"number":"7","box":0,"quad":[[0,0],[1,0],[1,1],[0,1]],"eligible":true,"status":"ok"}}],"results":[{{"ok":true,"scene_number":7,"title":"Frame Card","card":{{"id":"{UUID_A}"}},"cached":true}}],"timings":{{"ocr_ms":5}}}}"#
        )),
        "/api/scan-scene" => mock_json(format!(
            r#"{{"ok":true,"results":[{{"ok":true,"scene_number":7,"title":"Frame Card","card":{{"id":"{UUID_A}"}}}}],"timings":{{"match_ms":2}}}}"#
        )),
        _ => mock_json(r#"{"ok":true}"#.to_string()),
    }
}

fn seed(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("bindarr.db");
    fixture(std::fs::create_dir_all(dir));
    fixture(std::fs::write(&path, []));
    // INFALLIBLE: any creatable path opens in sqlite; the checked-in fixture
    // SQL applies cleanly to a fresh db; failures are fixture bugs.
    let conn = rusqlite::Connection::open(&path).expect("open probe sqlite db");
    conn.execute_batch(include_str!("schema_fixture.sql"))
        .expect("apply schema_fixture.sql");
    conn.execute_batch(
        "INSERT INTO users (id, username, password_hash, role, share_token, share_enabled, api_key)
           VALUES (1,'u1','x','member','tok-1',1,NULL);
         INSERT INTO sessions (token, user_id, expires_at) VALUES ('sess-1', 1, '2099-01-01 00:00:00');
         INSERT INTO card_cache (id,name,supertype,subtypes,types,rarity,set_id,set_name,number,image_url,price_trend,price_normal,price_holofoil,price_etched,price_estimated,cmc,color_identity,price_currency,language)
           VALUES
             ('mtg-aaaaaaaa-1111-1111-1111-111111111111','Frame Card','MTG','[\"Creature\"]','[\"Goblin\"]','Common','xct','X Set','7','img/a',1.0,2.5,0,0,0,2,'[\"R\"]','USD','English'),
             ('mtg-bbbbbbbb-2222-2222-2222-222222222222','Twin B','MTG','[\"Creature\"]','[\"Goblin\"]','Common','xct','X Set','8','img/b',1.0,2.5,0,0,0,2,'[\"R\"]','USD','English'),
             ('mtg-dddddddd-4444-4444-4444-444444444444','Scene Card','MTG','[\"Instant\"]','[\"Drake\"]','Rare','xct','X Set','11','img/d',1.0,9.9,0,0,0,3,'[\"U\"]','USD','English');",
    )
    // INFALLIBLE: fixed seed INSERTs against the just-applied fixture schema.
    .expect("seed users + card_cache rows");
    path
}

/// What a parked probe hands back to its pin: the response body (status is
/// already asserted inside `parked_probe` against `expected`) and the pool,
/// so the pin can assert every checkout came back.
struct ProbeOutcome {
    body: Vec<u8>,
    pool: Arc<scrybox_server::db::DbPool>,
}

/// One probe request: everything `parked_probe` needs to fire it from the
/// parked runtime (all literals are 'static, callers leak bodies once).
struct ProbeSpec {
    method: &'static str,
    uri: &'static str,
    content_type: Option<&'static str>,
    body: Option<&'static str>,
}

/// Shared harness (marketplace `parked_probe_scoped` shape): current-thread
/// runtime whose `DbPool` has `live_max`=1 with the ONLY live slot held by a
/// runtime task that frees it on `release`. The server runs STANDALONE
/// (empty `node_upstream`) so the scan legs are answered by the stub sidecar
/// and hydration runs fully on the Rust side.
fn parked_probe(
    method: &'static str,
    uri: &'static str,
    content_type: Option<&'static str>,
    body: Option<&'static str>,
    expected: u16,
) -> ProbeOutcome {
    use std::sync::mpsc;

    // Set CARDSCAN_URL exactly ONCE per process, before ANY test reaches its
    // request phase: concurrent std::env::set_var from parallel tests racing
    // base_url()'s env snapshot (cardscan.rs module-load OnceLock) produced
    // torn reads — the sidecar leg then died inside the runtime thread, the
    // oneshot disconnected, and scan/frame flaked as 'never completed'
    // (passing only under --test-threads=1). call_once blocks late arrivals
    // until the single writer is done.
    static URL_SET: Once = Once::new();
    URL_SET.call_once(|| {
        std::env::set_var("CARDSCAN_URL", mock_sidecar());
        // Same race class as CARDSCAN_URL: the telemetry pin's raw
        // set_var(SCAN_TELEMETRY_DIR) raced the other pins' concurrent env
        // reads (torn reads starved the detect leg — detect failed
        // 'never completed' at default parallelism, green under
        // --test-threads=1). One writer, before any request phase.
        std::env::set_var(
            "SCAN_TELEMETRY_DIR",
            std::env::temp_dir().join("scrybox-cspark-telemetry-dir"),
        );
    });
    let dir = std::env::temp_dir().join(format!(
        "scrybox-cspark-{}",
        scrybox_server::auth_support::uuid_v4()
    ));
    let db_path = seed(&dir);

    let pool = Arc::new(fixture(scrybox_server::db::DbPool::open_with(
        &db_path,
        scrybox_server::db::PoolConfig {
            max: 1,
            cache_kb: 1024,
            mmap_kb: 0,
            live_max: 1,
        },
    )));

    let (tx, rx) = mpsc::channel::<(u16, Vec<u8>)>();
    // oneshot (not Notify): notify_waiters() stores no permit, so a held
    // task that registered after the parent's 300 ms timer lost the release
    // under parallel load — the slot never freed and the handler sat on the
    // live cap until the 10 s recv timeout (which mis-labelled the lost
    // wakeup as a parking regression). oneshot::send stores the value, so a
    // late registration still wakes. Red-before-green semantics are intact:
    // pre-fix, the worker itself parks on the cap and the release task can
    // never run regardless of how release is delivered.
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let spec = ProbeSpec {
        method,
        uri,
        content_type,
        body,
    };
    spawn_parked_runtime(Arc::clone(&pool), db_path, spec, release_rx, tx);

    // Give the request task time to reach its cap wait, then free the pool.
    // Pre-fix this never helps: the worker parked on the Condvar cannot run
    // the releasing task either, so recv_timeout below expires.
    std::thread::sleep(std::time::Duration::from_millis(300));
    release_tx.send(()).ok();

    // Give the request task time to finish; pre-fix (worker parks the
    // runtime on the live cap) this never arrives.
    let received = rx.recv_timeout(std::time::Duration::from_secs(10));
    assert!(
        received.is_ok(),
        "{method} {uri} never completed: the handler parked the runtime worker on the DbPool live cap \
         (synchronous authenticate/pool.get()/hydrate inline on the worker)"
    );
    // INFALLIBLE: the assert above just proved a result arrived.
    let (status, bytes) = received.expect("recv_timeout result just asserted present");
    assert_eq!(
        status, expected,
        "{method} {uri} answered {status}, expected {expected}"
    );
    ProbeOutcome { body: bytes, pool }
}

/// Drive one request against the app on a dedicated current-thread runtime
/// whose `DbPool` single live slot is occupied by a runtime task, then hand
/// the (status, body) back over `tx` once the release fires.
fn spawn_parked_runtime(
    pool: Arc<scrybox_server::db::DbPool>,
    db_path: std::path::PathBuf,
    spec: ProbeSpec,
    release_rx: tokio::sync::oneshot::Receiver<()>,
    tx: std::sync::mpsc::Sender<(u16, Vec<u8>)>,
) {
    std::thread::spawn(move || {
        let rt = fixture(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build(),
        );
        rt.block_on(async move {
            run_parked_request(pool, db_path, spec, release_rx, tx).await;
        });
    });
}

async fn run_parked_request(
    pool: Arc<scrybox_server::db::DbPool>,
    db_path: std::path::PathBuf,
    spec: ProbeSpec,
    release_rx: tokio::sync::oneshot::Receiver<()>,
    tx: std::sync::mpsc::Sender<(u16, Vec<u8>)>,
) {
    let cfg = Config {
        // INFALLIBLE: literal loopback socket address.
        bind: "127.0.0.1:0".parse().expect("literal bind addr"),
        // Standalone: node_upstream empty → fetch_on_miss=false, the
        // whole scan+hydrate fold must complete on the Rust side.
        node_upstream: String::new(),
        static_dir: None,
        rust_routes: ["cardscan".to_string(), "scan_match".to_string()]
            .into_iter()
            .collect(),
        db_path: Some(db_path),
        sidecar_url: None,
    };
    let mut st = AppState::new(cfg);
    st.db = Some(Arc::clone(&pool));
    let (addr, _ms) = mock_scryfall::spawn_mock().await;
    st.scry = Arc::new(mock_scryfall::scry_for(addr, 0.0));
    let r = app(st);

    // Occupy the pool's single live slot from a runtime task: the
    // ONLY way to free it is another task on this same worker.
    let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
    {
        let pool2 = Arc::clone(&pool);
        tokio::spawn(async move {
            // INFALLIBLE: the single live slot is free when this task starts
            // (the request phase has not begun); blocking forever here would
            // be a pool bug, reported by the expect.
            let held = pool2.get().expect("hold the sole pool slot");
            held_tx.send(()).ok();
            release_rx.await.ok();
            drop(held);
        });
    }
    // INFALLIBLE: the hold task always signals before awaiting release; a
    // RecvError here means that task itself died — a harness bug.
    held_rx.await.expect("hold task signals");

    let mut b = axum::http::Request::builder()
        .method(spec.method)
        .uri(spec.uri)
        .header("authorization", "Bearer sess-1")
        // ConnectInfo for the scan-match handler (oneshot bypasses the
        // listener injector; the extractor reads this extension).
        // INFALLIBLE: literal loopback socket address.
        .extension(axum::extract::ConnectInfo(
            "127.0.0.1:9"
                .parse::<std::net::SocketAddr>()
                .expect("literal ConnectInfo addr"),
        ));
    if let Some(ct) = spec.content_type {
        b = b.header("content-type", ct);
    }
    // INFALLIBLE: fixed literal request parts cannot fail to build.
    let req = b
        .body(axum::body::Body::from(spec.body.unwrap_or("")))
        .expect("build probe request");
    // INFALLIBLE: in-memory oneshot over an owned body — no transport layer.
    let resp = r.oneshot(req).await.expect("oneshot probe route");
    let status = resp.status().as_u16();
    // INFALLIBLE: reading an owned in-memory body cannot fail.
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read probe body")
        .to_vec();
    tx.send((status, bytes)).ok();
}

fn img(n: usize) -> String {
    "J".repeat(n)
}

fn parse(bytes: &[u8]) -> Value {
    // INFALLIBLE: every pin below asserts against parsed JSON; a non-JSON
    // body is a regression reported by the expect message.
    serde_json::from_slice(bytes).expect("probe body is JSON")
}

#[test]
fn frame_does_not_park_the_runtime_worker_at_the_live_cap() {
    // Full standalone fold: auth → read body → sidecar /api/scan-frame →
    // prefetch_ids (fetch_card_by_id cache read) → hydrate loop, all with
    // the pool's single live slot held by a runtime task.
    let probe = parked_probe(
        "POST",
        "/api/cardscan/frame",
        Some("image/jpeg"),
        Some(Box::leak(img(200).into_boxed_str())),
        200,
    );
    let v = parse(&probe.body);
    assert_eq!(v["ok"], json!(true), "frame ok body expected, got {v}");
    assert_eq!(v["results"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        v["results"][0]["card"]["name"],
        json!("Frame Card"),
        "hydrated card row expected: {v}"
    );
    assert_eq!(v["results"][0]["cached"], json!(true));
    assert_eq!(v["candidates"].as_array().map(Vec::len), Some(1));
    assert!(
        v["timings"].get("proxy_ms").is_some(),
        "proxy_ms timing expected: {v}"
    );
    assert_eq!(
        probe.pool.live_count(),
        0,
        "every checkout must be returned to the pool"
    );
}

#[test]
fn cards_does_not_park_the_runtime_worker_at_the_live_cap() {
    let body = format!(
        r#"{{"results":[{{"scryfallId":"{UUID_A}","number":7,"title":"Frame Card","via":"ocr"}}]}}"#
    );
    let probe = parked_probe(
        "POST",
        "/api/cardscan/cards",
        Some("application/json"),
        Some(Box::leak(body.into_boxed_str())),
        200,
    );
    let v = parse(&probe.body);
    assert_eq!(v["ok"], json!(true), "cards ok body expected, got {v}");
    assert_eq!(v["results"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        v["results"][0]["card"]["name"],
        json!("Frame Card"),
        "hydrated card row expected: {v}"
    );
    assert_eq!(
        probe.pool.live_count(),
        0,
        "every checkout must be returned to the pool"
    );
}

#[test]
fn choices_does_not_park_the_runtime_worker_at_the_live_cap() {
    let body = format!(r#"{{"ids":["{UUID_A}","{UUID_B}"]}}"#);
    let probe = parked_probe(
        "POST",
        "/api/cardscan/choices",
        Some("application/json"),
        Some(Box::leak(body.into_boxed_str())),
        200,
    );
    let v = parse(&probe.body);
    assert_eq!(v["ok"], json!(true), "choices ok body expected, got {v}");
    let cards = v["cards"].as_array().cloned().unwrap_or_default();
    assert_eq!(cards.len(), 2, "two picker rows expected: {v}");
    assert_eq!(cards[0]["name"], json!("Frame Card"));
    assert_eq!(cards[1]["name"], json!("Twin B"));
    assert_eq!(
        probe.pool.live_count(),
        0,
        "every checkout must be returned to the pool"
    );
}

#[test]
fn status_does_not_park_the_runtime_worker_at_the_live_cap() {
    // iter-55 same-class pins: handle_status / handle_detect / handle_telemetry
    // ran synchronous authed() (authenticate -> pool.get()) inline on the
    // runtime worker. Full standalone arm with the pool's single live slot held.
    std::env::set_var(
        "SCAN_TELEMETRY_DIR",
        std::env::temp_dir().join("scrybox-cspark-telemetry-dir"),
    );
    let probe = parked_probe("GET", "/api/cardscan/status", None, None, 200);
    let v = parse(&probe.body);
    assert_eq!(
        v["ok"],
        json!(true),
        "status ok=true expected (sidecar /api/health 200): {v}"
    );
    assert_eq!(
        probe.pool.live_count(),
        0,
        "every checkout must be returned to the pool"
    );
}

#[test]
fn detect_does_not_park_the_runtime_worker_at_the_live_cap() {
    // Full standalone arm: auth → capped body read → parse_raw_image →
    // sidecar /api/detect-cards passthrough.
    let probe = parked_probe(
        "POST",
        "/api/cardscan/detect",
        Some("image/jpeg"),
        Some(Box::leak(img(200).into_boxed_str())),
        200,
    );
    let v = parse(&probe.body);
    assert_eq!(
        v["ok"],
        json!(true),
        "detect passthrough body expected: {v}"
    );
    assert_eq!(
        probe.pool.live_count(),
        0,
        "every checkout must be returned to the pool"
    );
}

#[test]
fn telemetry_does_not_park_the_runtime_worker_at_the_live_cap() {
    // Full standalone arm (NO sidecar leg): auth → body → record fold →
    // JSONL append via the existing spawn_blocking file hop.
    let body = r#"{"session":"s-1","records":[{"ev":"tap"}]}"#;
    let probe = parked_probe(
        "POST",
        "/api/cardscan/telemetry",
        Some("application/json"),
        Some(body),
        204,
    );
    assert!(
        probe.body.is_empty(),
        "204 carries no body, got {:?}",
        probe.body
    );
    assert_eq!(
        probe.pool.live_count(),
        0,
        "every checkout must be returned to the pool"
    );
}

#[test]
fn scan_match_does_not_park_the_runtime_worker_at_the_live_cap() {
    // iter-55 same-class pin for handle_scan_match (cvscan.rs): synchronous
    // authenticate AND the hydrate loop's pool.get() ran inline on the
    // runtime worker. This pin fires the pre-ort fold (no built catalog /
    // no ORT runtime in the test env → Node's own 503-notBuilt / 500
    // "Scan match failed" arms): the auth checkout is the per-request park
    // vector and must go through the async hop. The hydrate-loop hop is
    // same-class hardening behind it (red-flagged identically by this
    // harness whenever the pool is exhausted before the loop).
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode(vec![7u8; 200]);
    let body = format!(r#"{{"image":"data:image/jpeg;base64,{b64}"}}"#);
    // The fold answers 503 notBuilt (is_built gate fires before the ORT leg in
    // the test env — no catalog built; collection.js:304 res.status(503) and
    // cvscan mirrors byte-exact). Park-RED is the timeout panic in
    // parked_probe, independent of this status, so the pin stays valid
    // (pre-fix the pin dies at recv_timeout, 'never completed').
    let probe = parked_probe(
        "POST",
        "/api/scan-match",
        Some("application/json"),
        Some(Box::leak(body.into_boxed_str())),
        503,
    );
    let v = parse(&probe.body);
    assert!(
        v["error"].is_string()
            && (v["notBuilt"].as_bool() == Some(true)
                || v["error"] == serde_json::json!("Scan match failed")),
        "expected the pre-ort 503-notBuilt or 500 scan-failed fold, got {:?}",
        probe.body
    );
    assert_eq!(
        probe.pool.live_count(),
        0,
        "every checkout must be returned to the pool"
    );
}

#[test]
fn scan_does_not_park_the_runtime_worker_at_the_live_cap() {
    let body = format!(r#"{{"cards":[{{"scryfallId":"{UUID_D}"}}]}}"#);
    let probe = parked_probe(
        "POST",
        "/api/cardscan",
        Some("application/json"),
        Some(Box::leak(body.into_boxed_str())),
        200,
    );
    let v = parse(&probe.body);
    assert_eq!(v["ok"], json!(true), "scan ok body expected, got {v}");
    assert_eq!(v["results"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        v["results"][0]["card"]["name"],
        json!("Frame Card"),
        "hydrated card row expected: {v}"
    );
    assert_eq!(
        probe.pool.live_count(),
        0,
        "every checkout must be returned to the pool"
    );
}
