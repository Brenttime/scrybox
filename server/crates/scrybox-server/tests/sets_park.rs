//! M5 live-slot parking pins for the native `GET /api/sets` handler
//! (Lane-A M5 family, marketplace iter-83/84 / cardscan iter-54 shape).
//!
//! `sets::handle` previously ran synchronous `authenticate()` + `pool.get()`
//! (flat read) + `pool.get()` (tree exclusions read) inline on the runtime
//! worker. `DbPool::get()` parks on the live-cap Condvar; a worker parked
//! there starves the whole runtime — the releasing task can never run and
//! the request never completes. Each pin holds the pool's single live slot
//! from a runtime task and asserts the request still completes within 10s.
//! RED-BEFORE-GREEN: neuter `sets::handle` back to `authenticate`/inline
//! `pool.get()` and every pin dies at `recv_timeout` with 'never completed'.

use std::sync::mpsc;
use std::sync::Arc;

use scrybox_server::app;
use scrybox_server::AppState;
use scrybox_server::Config;
use serde_json::json;
use serde_json::Value;
use tower::ServiceExt;

fn seed(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("bindarr.db");
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    std::fs::write(&path, []).expect("test fixture step succeeds");
    let conn = rusqlite::Connection::open(&path).expect("test db opens");
    conn.execute_batch(include_str!("schema_fixture.sql")).expect("test SQL runs");
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS app_settings (id INTEGER PRIMARY KEY, scan_exclude_tokens INTEGER NOT NULL DEFAULT 0, scan_exclude_art_cards INTEGER NOT NULL DEFAULT 0, scan_exclude_jumpstart INTEGER NOT NULL DEFAULT 0, scan_exclude_promos INTEGER NOT NULL DEFAULT 0);
         INSERT OR IGNORE INTO app_settings (id, scan_exclude_tokens, scan_exclude_art_cards, scan_exclude_jumpstart, scan_exclude_promos) VALUES (1, 1, 0, 0, 0);
         INSERT INTO users (id, username, password_hash, role, share_token, share_enabled, api_key)
           VALUES (1,'u1','x','member','tok-1',1,NULL);
         INSERT INTO sessions (token, user_id, expires_at) VALUES ('sess-1', 1, '2099-01-01 00:00:00');
         INSERT INTO sets (id, name, series, printed_total, total, release_date, set_code, symbol_url, logo_url)
           VALUES ('mtg-fdn','Foundation','Foundation',235,275,'2024-11-15','fdn','https://c/fdn.svg','https://c/fdn.svg');",
    )
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    .expect("test SQL runs");
    path
}

/// Whether the harness pre-stamps the `scryfall_sets` memo so `?tree=1`
/// folds from cache (hermetic: no network, no mock).
enum TreeFold {
    Off,
    On,
}

/// Fresh-timestamp (inside the 6h TTL) `scryfall_sets` memo with one
/// expansion, one promo child, and one token child under `fdn`.
fn stamp_tree_memo(st: &mut AppState) {
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock is after epoch")
        .as_millis() as i64;
    let list = vec![
        json!({"code": "fdn", "name": "Foundation", "set_type": "expansion"}),
        json!({"code": "fdnp", "name": "Foundation Promos", "set_type": "promo",
               "parent_set_code": "fdn", "card_count": 5}),
        json!({"code": "fdnt", "name": "Foundation Tokens", "set_type": "token",
               "parent_set_code": "fdn", "card_count": 9}),
    ];
    st.scryfall_sets = Arc::new(std::sync::Mutex::new(Some((now, list))));
}

/// Everything the pinned runtime leg needs for one request (SB010/H-PARAMS:
/// one knob per field, no positional plumbing).
struct PinnedRun {
    db_path: std::path::PathBuf,
    pool: Arc<scrybox_server::db::DbPool>,
    uri: String,
    token: Option<&'static str>,
    tree: TreeFold,
    release_rx: tokio::sync::oneshot::Receiver<()>,
    tx: mpsc::Sender<(u16, Vec<u8>)>,
}

/// The current-thread-runtime leg: build the standalone app on a
/// `live_max=1` pool, hold the only live slot from a runtime task, fire the
/// request, and deliver (status, body) over `tx`.
async fn run_pinned_request(run: PinnedRun) {
    let PinnedRun { db_path, pool, uri, token, tree, release_rx, tx } = run;
    let cfg = Config {
        // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
        bind: "127.0.0.1:0".parse().expect("static test value parses"),
        node_upstream: String::new(),
        static_dir: None,
        rust_routes: ["sets".to_string()].into_iter().collect(),
        db_path: Some(db_path),
        sidecar_url: None,
    };
    let mut st = AppState::new(cfg);
    st.db = Some(Arc::clone(&pool));
    if matches!(tree, TreeFold::On) {
        // Fresh timestamp inside the 6h TTL: the tree fold answers
        // from the memo — child map exercised, network never touched.
        stamp_tree_memo(&mut st);
    }
    let router = app(st);

    // Occupy the pool's single live slot from a runtime task: the
    // ONLY way to free it is another task on this same worker.
    let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
    {
        let pool_for_holder = Arc::clone(&pool);
        tokio::spawn(async move {
            // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
            let held = pool_for_holder.get().expect("pool checkout succeeds");
            held_tx.send(()).ok();
            // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
            release_rx.await.expect("release signal delivered");
            drop(held);
        });
    }
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    held_rx.await.expect("slot holder announced itself");

    let mut request_builder = axum::http::Request::builder().method("GET").uri(uri.as_str());
    if let Some(session_token) = token {
        request_builder = request_builder.header("authorization", format!("Bearer {session_token}"));
    }
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let req = request_builder.body(axum::body::Body::empty()).expect("test request builds");
    let resp = router.oneshot(req).await.expect("router answers");
    let status = resp.status().as_u16();
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("response body collects").to_vec();
    tx.send((status, bytes)).ok();
}

/// Shared harness (`cardscan_park` `parked_probe` shape): current-thread
/// runtime whose `DbPool` has `live_max=1` with the ONLY live slot held by a
/// runtime task, released via oneshot (stored value wakes late
/// registrations). STANDALONE (empty `node_upstream`). Pre-stamped
/// `scryfall_sets` memo keeps `?tree=1` hermetic (no network, no mock).
/// Returns (status, body, pool).
fn parked_probe(uri: &str, token: Option<&'static str>, tree: TreeFold, expected: u16) -> (u16, Vec<u8>, Arc<scrybox_server::db::DbPool>) {
    let dir = std::env::temp_dir().join(format!("scrybox-setspark-{}", scrybox_server::auth_support::uuid_v4()));
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    std::fs::create_dir_all(&dir).expect("fixture files write");
    let db_path = seed(&dir);

    let pool = Arc::new(
        scrybox_server::db::DbPool::open_with(
            &db_path,
            scrybox_server::db::PoolConfig { max: 1, cache_kb: 1024, mmap_kb: 0, live_max: 1 },
        )
        // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
        .expect("pool with live cap opens"),
    );

    let (tx, rx) = mpsc::channel::<(u16, Vec<u8>)>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let db_for_rt = db_path;
    let pool_for_rt = Arc::clone(&pool);
    let uri_owned = uri.to_string();

    std::thread::spawn(move || {
        // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime builds");
        rt.block_on(run_pinned_request(PinnedRun {
            db_path: db_for_rt,
            pool: pool_for_rt,
            uri: uri_owned,
            token,
            tree,
            release_rx,
            tx,
        }));
    });

    // Give the request task time to reach its cap wait, then free the pool.
    // Pre-fix this never helps: the worker parked on the Condvar cannot run
    // the releasing task either, so recv_timeout below expires.
    std::thread::sleep(std::time::Duration::from_millis(300));
    release_tx.send(()).ok();

    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let received = rx.recv_timeout(std::time::Duration::from_secs(10));
    let park_failure = format!(
        "GET {uri} never completed: the handler parked the runtime worker on the DbPool live cap \
         (synchronous authenticate/pool.get() inline on the worker)"
    );
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let (status, bytes) = received.expect(&park_failure);
    assert_eq!(status, expected, "GET {uri} answered {status}, expected {expected}");
    (status, bytes, pool)
}

fn parse(bytes: &[u8]) -> Value {
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    serde_json::from_slice(bytes).expect("body is valid JSON")
}

#[test]
fn flat_list_never_parks_a_runtime_worker() {
    // Full standalone arm: auth (get_async hop) → flat read (spawn_blocking
    // hop), all with the pool's single live slot held by a runtime task.
    let (_status, bytes, pool) = parked_probe("/api/sets", Some("sess-1"), TreeFold::Off, 200);
    let value = parse(&bytes);
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let arr = value.as_array().expect("flat set list must survive the hops");
    assert_eq!(arr.len(), 1, "seeded set list expected, got {value}");
    assert_eq!(arr[0]["id"], json!("mtg-fdn"));
    assert_eq!(arr[0]["set_code"], json!("fdn"));
    assert_eq!(pool.live_count(), 0, "every checkout must be returned to the pool");
}

#[test]
fn tree_fold_never_parks_a_runtime_worker() {
    // The tree arm adds the scan_exclusions read: the spawn_blocking hop
    // must have read app_settings (tokens excluded) — only the promo child
    // survives under fdn.
    let (_status, bytes, pool) = parked_probe("/api/sets?tree=1", Some("sess-1"), TreeFold::On, 200);
    let value = parse(&bytes);
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let arr = value.as_array().expect("tree set list expected");
    assert_eq!(arr.len(), 1);
    let children = arr[0]["children"].as_array().expect("response JSON has the asserted shape");
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let codes: Vec<&str> = children.iter().map(|child| child["code"].as_str().expect("child code is a string")).collect();
    assert_eq!(codes, vec!["fdnp"], "token child must be excluded via the hopped app_settings read");
    assert_eq!(pool.live_count(), 0, "every checkout must be returned to the pool");
}

#[test]
fn auth_reject_never_parks_a_runtime_worker() {
    // Bogus token: the 401 fold still ran BOTH auth SELECTs (session then
    // api_key) on a checked-out connection — this is the auth-query park
    // vector. (The no-token arm returns before any checkout, nothing to
    // pin.) With authenticate() (sync) this dies at recv_timeout too.
    let (_status, bytes, pool) = parked_probe("/api/sets", Some("bogus-token"), TreeFold::Off, 401);
    assert_eq!(
        parse(&bytes),
        json!({"error": "Invalid or expired session token."})
    );
    assert_eq!(pool.live_count(), 0, "every checkout must be returned to the pool");
}
