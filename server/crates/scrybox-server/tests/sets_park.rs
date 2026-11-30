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

// One-line form: the custom linter reads the attribute head line only, so
// `reason = ".."` must live on the same line as `#![expect(`.
#![expect(
    clippy::panic,
    reason = "integration test crate: fixture_with panics with the harness' own red-pin wording (RUST-STANDARDS tests policy)"
)]
use std::sync::mpsc;
use std::sync::Arc;

use scrybox_server::app;
use scrybox_server::AppState;
use scrybox_server::Config;
use serde_json::json;
use serde_json::Value;
use tower::ServiceExt;

/// A failed `Result` here means the harness built a broken fixture — the
/// same programmer error `unwrap()` reports. Panicking aborts the running
/// test; no production path ever reaches these helpers.
#[track_caller]
fn fixture<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    // INFALLIBLE: reached only from test-harness code; a panic here is the
    // harness reporting a broken fixture (RUST-STANDARDS tests policy).
    result.expect("sets-park fixture")
}

/// Same as `fixture`, panicking with the harness' own failure wording so a
/// red pin reads like the original `expect(&park_failure)`.
#[track_caller]
fn fixture_with<T, E: std::fmt::Debug>(result: Result<T, E>, message: &str) -> T {
    // INFALLIBLE: harness-only; the pinned-request contract is asserted
    // by the calling test (RUST-STANDARDS tests policy).
    result.unwrap_or_else(|_error| panic!("{message}"))
}

/// An absent `Option` here means the harness asserted against a shape it
/// just asked the server to produce — the same programmer error `unwrap()`.
#[track_caller]
fn given<T>(option: Option<T>) -> T {
    // INFALLIBLE: reached only from test-harness code; a panic here is the
    // harness asserting against a shape it just asked the server to produce.
    option.expect("sets-park expectation")
}

fn seed(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("bindarr.db");
    fixture(std::fs::write(&path, []));
    let conn = fixture(rusqlite::Connection::open(&path));
    fixture(conn.execute_batch(include_str!("schema_fixture.sql")));
    fixture(
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS app_settings (id INTEGER PRIMARY KEY, scan_exclude_tokens INTEGER NOT NULL DEFAULT 0, scan_exclude_art_cards INTEGER NOT NULL DEFAULT 0, scan_exclude_jumpstart INTEGER NOT NULL DEFAULT 0, scan_exclude_promos INTEGER NOT NULL DEFAULT 0);
         INSERT OR IGNORE INTO app_settings (id, scan_exclude_tokens, scan_exclude_art_cards, scan_exclude_jumpstart, scan_exclude_promos) VALUES (1, 1, 0, 0, 0);
         INSERT INTO users (id, username, password_hash, role, share_token, share_enabled, api_key)
           VALUES (1,'u1','x','member','tok-1',1,NULL);
         INSERT INTO sessions (token, user_id, expires_at) VALUES ('sess-1', 1, '2099-01-01 00:00:00');
         INSERT INTO sets (id, name, series, printed_total, total, release_date, set_code, symbol_url, logo_url)
           VALUES ('mtg-fdn','Foundation','Foundation',235,275,'2024-11-15','fdn','https://c/fdn.svg','https://c/fdn.svg');",
        ),
    );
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
    let now = fixture(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH))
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
    let PinnedRun {
        db_path,
        pool,
        uri,
        token,
        tree,
        release_rx,
        tx,
    } = run;
    let cfg = Config {
        bind: fixture("127.0.0.1:0".parse()),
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
            let held = fixture(pool_for_holder.get());
            held_tx.send(()).ok();
            release_rx.await.ok();
            drop(held);
        });
    }
    fixture(held_rx.await);

    let mut request_builder = axum::http::Request::builder()
        .method("GET")
        .uri(uri.as_str());
    if let Some(session_token) = token {
        request_builder =
            request_builder.header("authorization", format!("Bearer {session_token}"));
    }
    let req = fixture(request_builder.body(axum::body::Body::empty()));
    let resp = fixture(router.oneshot(req).await);
    let status = resp.status().as_u16();
    let bytes = fixture(axum::body::to_bytes(resp.into_body(), usize::MAX).await).to_vec();
    tx.send((status, bytes)).ok();
}

/// Shared harness (`cardscan_park` `parked_probe` shape): current-thread
/// runtime whose `DbPool` has `live_max=1` with the ONLY live slot held by a
/// runtime task, released via oneshot (stored value wakes late
/// registrations). STANDALONE (empty `node_upstream`). Pre-stamped
/// `scryfall_sets` memo keeps `?tree=1` hermetic (no network, no mock).
/// Returns (status, body, pool).
fn parked_probe(
    uri: &str,
    token: Option<&'static str>,
    tree: TreeFold,
    expected: u16,
) -> (u16, Vec<u8>, Arc<scrybox_server::db::DbPool>) {
    let dir = std::env::temp_dir().join(format!(
        "scrybox-setspark-{}",
        scrybox_server::auth_support::uuid_v4()
    ));
    fixture(std::fs::create_dir_all(&dir));
    let db_path = seed(&dir);

    let pool = Arc::new(fixture_with(
        scrybox_server::db::DbPool::open_with(
            &db_path,
            scrybox_server::db::PoolConfig {
                max: 1,
                cache_kb: 1024,
                mmap_kb: 0,
                live_max: 1,
            },
        ),
        "pool with live cap opens",
    ));

    let (tx, rx) = mpsc::channel::<(u16, Vec<u8>)>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let db_for_rt = db_path;
    let pool_for_rt = Arc::clone(&pool);
    let uri_owned = uri.to_string();

    std::thread::spawn(move || {
        let rt = fixture(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build(),
        );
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

    let received = rx.recv_timeout(std::time::Duration::from_secs(10));
    let park_failure = format!(
        "GET {uri} never completed: the handler parked the runtime worker on the DbPool live cap \
         (synchronous authenticate/pool.get() inline on the worker)"
    );
    let (status, bytes) = fixture_with(received, &park_failure);
    assert_eq!(
        status, expected,
        "GET {uri} answered {status}, expected {expected}"
    );
    (status, bytes, pool)
}

fn parse(bytes: &[u8]) -> Value {
    fixture(serde_json::from_slice(bytes))
}

#[test]
fn flat_list_never_parks_a_runtime_worker() {
    // Full standalone arm: auth (get_async hop) → flat read (spawn_blocking
    // hop), all with the pool's single live slot held by a runtime task.
    let (_status, bytes, pool) = parked_probe("/api/sets", Some("sess-1"), TreeFold::Off, 200);
    let value = parse(&bytes);
    let arr = given(value.as_array());
    assert_eq!(arr.len(), 1, "seeded set list expected, got {value}");
    assert_eq!(arr[0]["id"], json!("mtg-fdn"));
    assert_eq!(arr[0]["set_code"], json!("fdn"));
    assert_eq!(
        pool.live_count(),
        0,
        "every checkout must be returned to the pool"
    );
}

#[test]
fn tree_fold_never_parks_a_runtime_worker() {
    // The tree arm adds the scan_exclusions read: the spawn_blocking hop
    // must have read app_settings (tokens excluded) — only the promo child
    // survives under fdn.
    let (_status, bytes, pool) =
        parked_probe("/api/sets?tree=1", Some("sess-1"), TreeFold::On, 200);
    let value = parse(&bytes);
    let arr = given(value.as_array());
    assert_eq!(arr.len(), 1);
    let children = given(arr[0]["children"].as_array());
    let codes: Vec<&str> = children
        .iter()
        .map(|child| given(child["code"].as_str()))
        .collect();
    assert_eq!(
        codes,
        vec!["fdnp"],
        "token child must be excluded via the hopped app_settings read"
    );
    assert_eq!(
        pool.live_count(),
        0,
        "every checkout must be returned to the pool"
    );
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
    assert_eq!(
        pool.live_count(),
        0,
        "every checkout must be returned to the pool"
    );
}
