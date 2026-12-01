//! Route surface of `POST /api/moxfield/authors/:id/sync-contents`
//! (src/moxfield/routes.rs `handle_sync_contents`): auth ladder, ownership,
//! method fallthrough, the idle short-circuit, a real content check against
//! a local mock Moxfield, and the upstream-failure 502.
//!
//! Own test binary on purpose: mounting the Moxfield routes starts the
//! scheduler (boot catch-up + an immediate first tick whose in-memory due
//! state ignores DB stamps), which would race these requests against the
//! same mock and rows. Every test here first sets
//! `SCRYBOX_DISABLE_MOXFIELD_SCHEDULER=1` (one value for the whole process,
//! so parallel tests never disagree), keeping the real `app()` mount.
//! No network: the client's `curl` is pointed at a localhost mock.
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy; clippy allow-*-in-tests does not reach helpers)"
)]

use std::{
    collections::{BTreeSet, HashMap},
    net::SocketAddr,
    sync::{Arc, Mutex, Once},
};

use axum::{
    body::Body,
    extract::Request,
    http::{header, StatusCode},
    response::Response,
    Router,
};
use rusqlite::Connection;
use scrybox_server::{app, moxfield_api::MfxApi, AppState, Config};
use serde_json::{json, Value};
use tower::ServiceExt;

static SCHEDULER_OFF: Once = Once::new();

fn scheduler_off() {
    SCHEDULER_OFF.call_once(|| std::env::set_var("SCRYBOX_DISABLE_MOXFIELD_SCHEDULER", "1"));
}

// ---------------------------------------------------------------------------
// Mock Moxfield: the two summary endpoints the content check calls, with
// per-key scripted statuses and a hit log.
// ---------------------------------------------------------------------------

#[derive(Default)]
struct MockMfx {
    users: Mutex<Value>,
    decks: Mutex<Value>,
    statuses: Mutex<HashMap<String, u16>>,
    hits: Mutex<Vec<String>>,
}

impl MockMfx {
    fn hits_for(&self, prefix: &str) -> Vec<String> {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .filter(|h| h.starts_with(prefix))
            .cloned()
            .collect()
    }
}

fn mfx_json(status: StatusCode, body: &Value) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn spawn_mfx_mock() -> (SocketAddr, Arc<MockMfx>) {
    let state = Arc::new(MockMfx::default());
    *state.users.lock().unwrap() = json!({"data": []});
    *state.decks.lock().unwrap() = json!({"data": [], "totalPages": 1});
    let st = Arc::clone(&state);
    let router = Router::new().fallback(move |req: Request| {
        let st = Arc::clone(&st);
        async move {
            let key = format!("{} {}", req.method(), req.uri().path());
            st.hits.lock().unwrap().push(key.clone());
            if let Some(&code) = st.statuses.lock().unwrap().get(&key) {
                return mfx_json(
                    StatusCode::from_u16(code).unwrap(),
                    &json!({"status_code": code}),
                );
            }
            match key.as_str() {
                "GET /v2/users/search-sfw" => {
                    mfx_json(StatusCode::OK, &st.users.lock().unwrap().clone())
                }
                "GET /v2/decks/search-sfw" => {
                    mfx_json(StatusCode::OK, &st.decks.lock().unwrap().clone())
                }
                _ => mfx_json(StatusCode::NOT_FOUND, &json!({"status_code": 404})),
            }
        }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    (addr, state)
}

async fn spawn_fake_node() -> SocketAddr {
    let echo = axum::routing::any(|| async { (StatusCode::OK, [("x-node", "1")], "{}") });
    let r = Router::new().fallback(echo);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, r).await.unwrap() });
    addr
}

// ---------------------------------------------------------------------------
// Fixture + router
// ---------------------------------------------------------------------------

struct Fixture {
    #[expect(
        dead_code,
        reason = "held only to keep the temp DB alive for the test body"
    )]
    dir: tempfile::TempDir,
    path: std::path::PathBuf,
}

fn seeded_db(name: &str, extra: &str) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(name);
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS collection_snapshot (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE IF NOT EXISTS deck_list_revision (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL DEFAULT 0);
         INSERT OR IGNORE INTO collection_snapshot (id, revision) VALUES (1, 0);",
    )
    .unwrap();
    conn.execute_batch(include_str!("schema_fixture.sql"))
        .unwrap();
    conn.execute_batch(include_str!("scry_schema.sql")).unwrap();
    conn.execute_batch(include_str!("moxfield_schema.sql"))
        .unwrap();
    conn.execute_batch(
        "INSERT INTO users (id, username, password_hash, role, api_key, share_token) VALUES
           (1,'u1','x','admin','tok-api','share-1'),
           (2,'u2','x','member',NULL,'share-2');
         INSERT INTO sessions (token, user_id, expires_at) VALUES
           ('tok-session', 1, '2099-01-01 00:00:00'),
           ('tok-u2', 2, '2099-01-01 00:00:00');",
    )
    .unwrap();
    conn.execute_batch(extra).unwrap();
    Fixture { dir, path }
}

fn router_for(fx: &Fixture, upstream: &str, mfx: SocketAddr) -> Router {
    scheduler_off();
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        node_upstream: upstream.to_string(),
        static_dir: None,
        rust_routes: BTreeSet::default(),
        db_path: Some(fx.path.clone()),
        sidecar_url: None,
    };
    let mut st = AppState::new(cfg);
    st.mfx = Arc::new(MfxApi {
        base_url: format!("http://{mfx}"),
        curl_bin: "curl".into(),
        exec_timeout: std::time::Duration::from_secs(35),
    });
    app(st)
}

async fn post_sync_contents(router: &Router, id: &str, token: Option<&str>) -> Response {
    let mut req = Request::post(format!("/api/moxfield/authors/{id}/sync-contents"))
        .body(Body::empty())
        .unwrap();
    if let Some(t) = token {
        req.headers_mut()
            .insert("authorization", format!("Bearer {t}").parse().unwrap());
    }
    router.clone().oneshot(req).await.unwrap()
}

async fn body_of(resp: Response) -> Value {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

fn count(fx: &Fixture, sql: &str) -> i64 {
    Connection::open(&fx.path)
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

fn content_check_stamped(fx: &Fixture, author: i64) -> bool {
    count(
        fx,
        &format!(
            "SELECT COUNT(*) FROM moxfield_authors WHERE id={author} AND last_content_check_at IS NOT NULL"
        ),
    ) == 1
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sync_contents_route_auth_ownership_and_proxy() {
    let fx = seeded_db(
        "guards.db",
        "INSERT INTO moxfield_authors (id, user_id, moxfield_user) VALUES (88001, 1, 'Owner');
         INSERT INTO moxfield_decks (author_id, public_id, name, last_updated_at, last_synced_updated_at, enabled)
           VALUES (88001,'own1','Own','OLD','OLD',1);",
    );
    let (maddr, mock) = spawn_mfx_mock().await;
    let node = spawn_fake_node().await;
    let router = router_for(&fx, &format!("http://{node}"), maddr);

    let resp = post_sync_contents(&router, "88001", None).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "anonymous is 401");
    assert_eq!(
        body_of(resp).await["error"],
        json!("Access denied. No token provided.")
    );

    let resp = post_sync_contents(&router, "88001", Some("tok-api")).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN, "api key is read-only");
    assert_eq!(
        body_of(resp).await,
        json!({"error": "API keys are read-only. Use a login session for this request."})
    );

    let resp = post_sync_contents(&router, "999", Some("tok-session")).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND, "unknown author");
    assert_eq!(
        body_of(resp).await,
        json!({"error": "Moxfield author not found"})
    );

    // Another user's author is indistinguishable from a missing one.
    let resp = post_sync_contents(&router, "88001", Some("tok-u2")).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND, "cross-user author");
    assert_eq!(
        body_of(resp).await,
        json!({"error": "Moxfield author not found"})
    );
    assert!(
        mock.hits_for("").is_empty(),
        "rejected requests never reach Moxfield"
    );
    assert!(!content_check_stamped(&fx, 88001), "no check stamped");
    assert_eq!(
        count(
            &fx,
            "SELECT COUNT(*) FROM moxfield_decks WHERE public_id='own1'"
        ),
        1
    );

    // Non-POST methods are not served natively: they fall through to the proxy.
    let mut req = Request::get("/api/moxfield/authors/88001/sync-contents")
        .body(Body::empty())
        .unwrap();
    req.headers_mut()
        .insert("authorization", "Bearer tok-session".parse().unwrap());
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get("x-node").unwrap(), "1");
}

#[tokio::test]
async fn sync_contents_route_no_enabled_decks_skips_upstream() {
    let fx = seeded_db(
        "idle.db",
        "INSERT INTO moxfield_authors (id, user_id, moxfield_user) VALUES (88002, 1, 'Idle');
         INSERT INTO moxfield_decks (author_id, public_id, name, enabled) VALUES (88002,'off1','Off',0);",
    );
    let (maddr, mock) = spawn_mfx_mock().await;
    let router = router_for(&fx, "http://127.0.0.1:1", maddr);

    let resp = post_sync_contents(&router, "88002", Some("tok-session")).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        body_of(resp).await,
        json!({"ok": true, "checked": 0, "updated": 0, "skipped": 0})
    );
    assert!(mock.hits_for("").is_empty(), "no upstream call");
    assert_eq!(
        count(
            &fx,
            "SELECT COUNT(*) FROM moxfield_decks WHERE public_id='off1' AND enabled=0"
        ),
        1,
        "disabled deck untouched"
    );
}

#[tokio::test]
async fn sync_contents_route_retires_vanished_deck_and_stamps_check() {
    let fx = seeded_db(
        "retire.db",
        "INSERT INTO moxfield_authors (id, user_id, moxfield_user) VALUES (88003, 1, 'Guido');
         INSERT INTO moxfield_decks (author_id, public_id, name, last_updated_at, last_synced_updated_at, enabled) VALUES
           (88003,'keep','Keep','OLD','OLD',1),
           (88003,'gone','Gone','OLD','OLD',1);",
    );
    let (maddr, mock) = spawn_mfx_mock().await;
    *mock.users.lock().unwrap() = json!({"data": [{"userName": "Guido"}]});
    *mock.decks.lock().unwrap() = json!({"data": [
        {"publicId": "keep", "name": "Keep", "format": "commander", "lastUpdatedAtUtc": "OLD"}
    ], "totalPages": 1});
    let router = router_for(&fx, "http://127.0.0.1:1", maddr);

    let resp = post_sync_contents(&router, "88003", Some("tok-session")).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        body_of(resp).await,
        json!({"ok": true, "checked": 2, "updated": 0, "removed": 1, "skipped": 0})
    );
    assert!(
        !mock.hits_for("GET /v2/decks/search-sfw").is_empty(),
        "summaries fetched from the mock"
    );
    assert!(
        mock.hits_for("GET /v3/").is_empty(),
        "an unchanged stamp is never pulled in full"
    );
    assert_eq!(
        count(
            &fx,
            "SELECT COUNT(*) FROM moxfield_decks WHERE public_id='gone'"
        ),
        0,
        "vanished deck retired"
    );
    assert_eq!(
        count(
            &fx,
            "SELECT COUNT(*) FROM moxfield_decks WHERE public_id='keep'"
        ),
        1
    );
    assert!(content_check_stamped(&fx, 88003), "check stamped");
}

#[tokio::test]
async fn sync_contents_route_upstream_failure_is_502() {
    let fx = seeded_db(
        "fail.db",
        "INSERT INTO moxfield_authors (id, user_id, moxfield_user) VALUES (88004, 1, 'Guido');
         INSERT INTO moxfield_decks (author_id, public_id, name, last_updated_at, last_synced_updated_at, enabled)
           VALUES (88004,'d1','D1','OLD','OLD',1);",
    );
    let (maddr, mock) = spawn_mfx_mock().await;
    *mock.users.lock().unwrap() = json!({"data": [{"userName": "Guido"}]});
    mock.statuses
        .lock()
        .unwrap()
        .insert("GET /v2/decks/search-sfw".into(), 503);
    let router = router_for(&fx, "http://127.0.0.1:1", maddr);

    let resp = post_sync_contents(&router, "88004", Some("tok-session")).await;
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        body_of(resp).await,
        json!({"error": "Moxfield request failed with HTTP 503"})
    );
    assert!(
        !mock.hits_for("GET /v2/decks/search-sfw").is_empty(),
        "the failure came from the Moxfield leg, not a proxy fallthrough"
    );
    assert_eq!(
        count(
            &fx,
            "SELECT COUNT(*) FROM moxfield_decks WHERE public_id='d1'"
        ),
        1,
        "a failed summary fetch never retires tracked decks"
    );
    assert!(
        !content_check_stamped(&fx, 88004),
        "a failed check is not stamped"
    );
}
