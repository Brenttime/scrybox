//! Native `GET /api/sets` tests (Lane B unit 1): auth gate, byte-shape of
//! the flat list, Cache-Control/ETag/304/gzip behaviour, and the `?tree=1`
//! family fold against the mock Scryfall list.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;

use axum::extract::Request;
use axum::http::StatusCode;
use axum::Router;
use flate2::read::GzDecoder;
use rusqlite::Connection;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;
use std::sync::MutexGuard;
use tower::ServiceExt;

use scrybox_server::app;
use scrybox_server::collection::body_etag;
use scrybox_server::AppState;
use scrybox_server::Config;

#[path = "mock_scryfall.rs"]
mod mock_scryfall;
use mock_scryfall::spawn_mock;

/// A failed `Result` here means the harness built a broken fixture — the
/// same programmer error `unwrap()` reports. Panicking aborts the running
/// test; no production path ever reaches these helpers.
#[track_caller]
fn fixture<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    // INFALLIBLE: reached only from test-harness code; a panic here is the
    // harness reporting a broken fixture (RUST-STANDARDS tests policy).
    result.expect("sets-route fixture")
}

/// An absent `Option` here means the harness asserted against a shape it
/// just asked the server to produce — the same programmer error `unwrap()`.
#[track_caller]
fn given<T>(option: Option<T>) -> T {
    // INFALLIBLE: reached only from test-harness code; a panic here is the
    // harness asserting against a shape it just asked the server to produce.
    option.expect("sets-route expectation")
}

/// Lock one of the mock's in-process mutexes. A poisoned mutex here means a
/// previous test panicked while holding it — a red suite either way.
#[track_caller]
fn shared<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // INFALLIBLE: these mutexes guard in-process stub state only; nothing
    // user-controlled runs while they are held, so they can never be poisoned.
    mutex.lock().expect("sets-route stub lock")
}

async fn spawn_fake_node() -> SocketAddr {
    let echo = axum::routing::any(|req: Request| async move {
        let parts = req.into_parts().0;
        let path_and_query = given(parts.uri.path_and_query()).as_str().to_string();
        (
            StatusCode::OK,
            [("x-node", "1")],
            axum::Json(json!({"pq": path_and_query})),
        )
    });
    let health =
        axum::routing::get(|| async { (StatusCode::OK, axum::Json(json!({"status":"ok"}))) });
    let router = Router::new().route("/api/health", health).fallback(echo);
    let listener = fixture(tokio::net::TcpListener::bind("127.0.0.1:0").await);
    let addr = fixture(listener.local_addr());
    tokio::spawn(async move { fixture(axum::serve(listener, router).await) });
    addr
}

fn seeded_db(dir: &std::path::Path, name: &str) -> Connection {
    let path = dir.join(name);
    let conn = fixture(Connection::open(&path));
    fixture(
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS collection_snapshot (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE IF NOT EXISTS deck_list_revision (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL DEFAULT 0);
         INSERT OR IGNORE INTO collection_snapshot (id, revision) VALUES (1, 0);",
        ),
    );
    fixture(conn.execute_batch(include_str!("schema_fixture.sql")));
    fixture(conn.execute_batch(include_str!("scry_schema.sql")));
    fixture(
        conn.execute_batch(
            "INSERT INTO users (id, username, password_hash, role, api_key, share_token) VALUES (1,'u1','x','admin','tok-api','share-1');
         INSERT INTO sessions (token, user_id, expires_at) VALUES ('tok-session', 1, '2099-01-01 00:00:00');",
        ),
    );
    conn
}

fn router_for(db_path: std::path::PathBuf, routes: &[&str], upstream: &str) -> Router {
    let cfg = Config {
        bind: fixture("127.0.0.1:0".parse()),
        node_upstream: upstream.to_string(),
        static_dir: None,
        rust_routes: routes
            .iter()
            .copied()
            .map(str::to_string)
            .collect::<BTreeSet<_>>(),
        db_path: Some(db_path),
        sidecar_url: None,
    };
    app(AppState::new(cfg))
}

fn seed_sets(conn: &Connection) -> Vec<Map<String, Value>> {
    let rows = vec![
        (
            "mtg-fdn",
            "Foundation",
            "Foundation",
            235,
            275,
            "2024-11-15",
            "fdn",
            "https://c/fdn.svg",
            "https://c/fdn.svg",
        ),
        (
            "mtg-40k",
            "40K Universe",
            "40K",
            236,
            260,
            "2025-08-01",
            "40k",
            "https://c/40k.svg",
            "https://c/40k.svg",
        ),
    ];
    let mut expected = Vec::new();
    for (id, name, series, pt, total, rel, code, sym, logo) in &rows {
        fixture(
            conn.execute(
                "INSERT INTO sets (id, name, series, printed_total, total, release_date, set_code, symbol_url, logo_url)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                rusqlite::params![id, name, series, pt, total, rel, code, sym, logo],
            ),
        );
        let mut m = Map::new();
        m.insert("id".into(), json!(id));
        m.insert("name".into(), json!(name));
        m.insert("series".into(), json!(series));
        m.insert("printed_total".into(), json!(pt));
        m.insert("total".into(), json!(total));
        m.insert("release_date".into(), json!(rel));
        m.insert("set_code".into(), json!(code));
        m.insert("symbol_url".into(), json!(sym));
        m.insert("logo_url".into(), json!(logo));
        expected.push(m);
    }
    expected
}

/// GET /api/sets with the given extra headers; returns (status, headers, body).
async fn get_sets(
    router: &Router,
    headers: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut builder = Request::get("/api/sets");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let req = fixture(builder.body(axum::body::Body::empty()));
    let res = fixture(router.clone().oneshot(req).await);
    let status = res.status();
    let resp_headers = res.headers().clone();
    let body = fixture(axum::body::to_bytes(res.into_body(), usize::MAX).await).to_vec();
    (status, resp_headers, body)
}

/// Insert 40 padding sets so the flat list exceeds the gzip threshold (>1KB).
fn add_big_sets(conn: &Connection) {
    for i in 0..40 {
        fixture(
            conn.execute(
                "INSERT INTO sets (id, name, series, printed_total, total, release_date, set_code, symbol_url, logo_url)
             VALUES (?1,?2,'S',10,10,'2020-01-01',?1,'s','s')",
                rusqlite::params![format!("mtg-big{i}"), format!("Big Set {i} padding padding padding")],
            ),
        );
    }
}

/// Whether the harness pre-sets the `scryfall_sets` memo to `None`
/// (`ForcedEmpty`), i.e. an already-populated empty memo, so the tree fold
/// skips the cache and reads the mock list; `Absent` leaves the default.
#[derive(Clone, Copy)]
enum SetsMemo {
    Absent,
    ForcedEmpty,
}

/// `AppState` pointed at the mock Scryfall for the tree fixtures.
/// `SetsMemo::ForcedEmpty` pre-populates the sets memo with `None` so the
/// fold skips the cache and reads the mock list.
fn tree_app_state(
    db_path: std::path::PathBuf,
    addr: SocketAddr,
    node: SocketAddr,
    memo: SetsMemo,
) -> AppState {
    let cfg = Config {
        bind: fixture("127.0.0.1:0".parse()),
        node_upstream: format!("http://{node}"),
        static_dir: None,
        rust_routes: ["sets".to_string()].into_iter().collect::<BTreeSet<_>>(),
        db_path: Some(db_path),
        sidecar_url: None,
    };
    let mut st = AppState::new(cfg);
    st.scry = Arc::new(scrybox_server::scryfall::Scry::new(
        scrybox_server::scryfall::ScryEnv {
            local: true,
            local_url: format!("http://{addr}"),
            base_url: format!("http://{addr}"),
            gap_scale: 0.001,
        },
    ));
    if matches!(memo, SetsMemo::ForcedEmpty) {
        st.scryfall_sets = Arc::new(Mutex::new(None));
    }
    st
}

/// GET /api/sets?tree=1 as a member; asserts 200 and parses the flat list.
async fn get_tree(router: &Router) -> Vec<Value> {
    let req = fixture(
        Request::get("/api/sets?tree=1")
            .header("authorization", "Bearer tok-session")
            .body(axum::body::Body::empty()),
    );
    let res = fixture(router.clone().oneshot(req).await);
    assert_eq!(
        res.status(),
        StatusCode::OK,
        "?tree=1 must answer 200 for a member"
    );
    let body = fixture(axum::body::to_bytes(res.into_body(), usize::MAX).await);
    fixture(serde_json::from_slice(&body))
}

#[tokio::test]
async fn sets_flat_list_byte_shape_and_headers() {
    let dir = fixture(tempfile::tempdir());
    let conn = seeded_db(dir.path(), "sets.db");
    let expected = seed_sets(&conn);
    let node = spawn_fake_node().await;
    let router = router_for(
        dir.path().join("sets.db"),
        &["sets"],
        &format!("http://{node}"),
    );

    let expected_body = Value::Array(expected.into_iter().map(Value::Object).collect()).to_string();

    let (status, headers, body) =
        get_sets(&router, &[("authorization", "Bearer tok-session")]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "application/json; charset=utf-8");
    assert_eq!(headers["cache-control"], "private, max-age=3600");
    let etag = fixture(headers["etag"].to_str()).to_string();
    assert_eq!(etag, body_etag(expected_body.as_bytes()));
    assert_eq!(
        &body[..],
        expected_body.as_bytes(),
        "flat list must be byte-identical"
    );

    // Conditional GET replays as 304.
    let (status, _, _) = get_sets(
        &router,
        &[
            ("authorization", "Bearer tok-session"),
            ("if-none-match", etag.as_str()),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);

    // gzip when offered and over threshold: build a big list so compression
    // engages (>1KB).
    add_big_sets(&conn);
    let (status, headers, gz) = get_sets(
        &router,
        &[
            ("authorization", "Bearer tok-session"),
            ("accept-encoding", "gzip"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-encoding"], "gzip");
    // unit-5a stack: COEP mw adds User-Agent, cors adds Origin, compression
    // appends Accept-Encoding (matches the Node instance's curl -D output).
    assert_eq!(headers["vary"], "User-Agent, Origin, Accept-Encoding");
    // Decodes (i.e. is valid gzip) and holds all 42 sets.
    let mut out = Vec::new();
    fixture(std::io::Read::read_to_end(
        &mut GzDecoder::new(&gz[..]),
        &mut out,
    ));
    let parsed: Value = fixture(serde_json::from_slice(&out));
    assert_eq!(given(parsed.as_array()).len(), 42);
}

#[tokio::test]
async fn sets_auth_gate_matches_node() {
    let dir = fixture(tempfile::tempdir());
    let conn = seeded_db(dir.path(), "auth.db");
    seed_sets(&conn);
    let node = spawn_fake_node().await;
    // Not owned by Rust: proxies (control). Owned: the port answers auth.
    let owned = router_for(
        dir.path().join("auth.db"),
        &["sets"],
        &format!("http://{node}"),
    );

    let (status, _, body) = get_sets(&owned, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        String::from_utf8_lossy(&body),
        r#"{"error":"Access denied. No token provided."}"#
    );

    let (status, _, _) = get_sets(&owned, &[("authorization", "Bearer bogus")]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // API key GET is allowed (Node: api keys are GET-only).
    let (status, _, _) = get_sets(&owned, &[("authorization", "Bearer tok-api")]).await;
    assert_eq!(status, StatusCode::OK);

    // POST is not owned: proxies to Node.
    let req = fixture(Request::post("/api/sets").body(axum::body::Body::empty()));
    let res = fixture(owned.oneshot(req).await);
    assert_eq!(res.headers()["x-node"], "1");
}

#[tokio::test]
async fn sets_tree_folds_children() {
    let (addr, mock) = spawn_mock().await;
    *shared(&mock.sets) = json!({"data": [
        {"code": "fdn", "name": "Foundation", "set_type": "expansion", "card_count": 235},
        {"code": "PFDN", "name": "Foundation Tokens", "set_type": "token", "card_count": 40,
         "parent_set_code": "FDN"},
        {"code": "tecl", "name": "Secret Lair X", "set_type": "memorabilia", "card_count": 4,
         "parent_set_code": "ecl"},
        {"code": "alb", "name": "Alchemy", "set_type": "alchemy", "card_count": 80,
         "parent_set_code": "dsn", "digital": true}
    ]});
    let dir = fixture(tempfile::tempdir());
    let conn = seeded_db(dir.path(), "tree.db");
    // DB rows: the fdn parent + the PFDN child (must be dropped from the
    // parent list) + an unrelated parent whose only child is digital.
    for (id, code) in [("mtg-fdn", "fdn"), ("mtg-PFDN", "PFDN"), ("mtg-dsn", "dsn")] {
        fixture(
            conn.execute(
                "INSERT INTO sets (id, name, series, printed_total, total, release_date, set_code, symbol_url, logo_url)
             VALUES (?1,'N','S',1,1,'2024-01-01',?2,'s','s')",
                rusqlite::params![id, code],
            ),
        );
    }
    let node = spawn_fake_node().await;
    let router = app(tree_app_state(
        dir.path().join("tree.db"),
        addr,
        node,
        SetsMemo::ForcedEmpty,
    ));

    let parsed = get_tree(&router).await;
    let ids: Vec<&str> = parsed.iter().map(|set| given(set["id"].as_str())).collect();
    assert!(ids.contains(&"mtg-fdn"), "fdn parent row expected");
    assert!(
        !ids.contains(&"mtg-PFDN"),
        "child codes are filtered out of the parent list"
    );
    // dsn keeps its row: its only child is digital (not a child code).
    assert!(ids.contains(&"mtg-dsn"), "digital-child parent kept");
    let fdn = given(parsed.iter().find(|set| set["id"] == "mtg-fdn"));
    assert_eq!(
        fdn["children"],
        json!([{"code": "PFDN", "name": "Foundation Tokens", "cardCount": 40, "type": "token"}])
    );
    let dsn = given(parsed.iter().find(|set| set["id"] == "mtg-dsn"));
    assert_eq!(dsn["children"], json!([]));

    // Scan exclusions drop matching child types (app_settings flags).
    fixture(conn.execute(
        "UPDATE app_settings SET scan_exclude_tokens = 1 WHERE id = 1",
        [],
    ));
    let router = app(tree_app_state(
        dir.path().join("tree.db"),
        addr,
        node,
        SetsMemo::Absent,
    ));
    let parsed = get_tree(&router).await;
    let fdn = given(parsed.iter().find(|set| set["id"] == "mtg-fdn"));
    assert_eq!(
        fdn["children"],
        json!([]),
        "excluded token children disappear"
    );
    // …and once the child list no longer contains PFDN, the PFDN row is a
    // parent again (matches routes/sets.js filter order exactly).
    assert!(
        parsed.iter().any(|set| set["id"] == "mtg-PFDN"),
        "PFDN becomes a parent again"
    );
}
