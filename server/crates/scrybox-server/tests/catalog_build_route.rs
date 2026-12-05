//! Lane B unit 6c: native catalog build controls + `modelAssets` admin routes
//! (database-backed route ownership). Auth ladder, list/progress shapes, build
//! lifecycle smoke (start → done → last), stop-when-idle, unknown-game 409,
//! body-parser forwards, models status/download, database-backed route ownership.
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy; clippy allow-*-in-tests does not reach helpers)"
)]

mod mock_scryfall;

use std::{collections::BTreeSet, net::SocketAddr, sync::Arc};

use axum::{body::Body, extract::Request, http::StatusCode, Router};
use serde_json::{json, Value};
use tower::ServiceExt;

use scrybox_server::{
    app,
    scryfall::{Scry, ScryEnv},
    AppState, Config,
};

const SESS: Option<&str> = Some("Bearer tok-session");

/// The build job slot is process-global: every test that starts, stops or
/// reads a build holds this so none sees (or cancels) another test's job.
static BUILD_JOB: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn spawn_fake_node() -> SocketAddr {
    let echo = axum::routing::any(|req: Request| async move {
        let parts = req.into_parts().0;
        (
            StatusCode::OK,
            [("x-node", "1")],
            axum::Json(json!({"pq": parts.uri.path_and_query().unwrap().as_str()})),
        )
    });
    let health =
        axum::routing::get(|| async { (StatusCode::OK, axum::Json(json!({"status":"ok"}))) });
    let r = Router::new().route("/api/health", health).fallback(echo);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, r).await.unwrap() });
    addr
}

fn seeded_db(dir: &std::path::Path) {
    let conn = rusqlite::Connection::open(dir.join("db.sqlite")).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS collection_snapshot (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE IF NOT EXISTS deck_list_revision (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL DEFAULT 0);
         INSERT OR IGNORE INTO collection_snapshot (id, revision) VALUES (1, 0);",
    )
    .unwrap();
    conn.execute_batch(include_str!("schema_fixture.sql"))
        .unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS set_data_gaps (language TEXT, set_id TEXT, reason TEXT);
         INSERT INTO users (id, username, password_hash, role, api_key, share_token) VALUES (1,'u1','x','admin','tok-api','share-1');
         INSERT INTO sessions (token, user_id, expires_at) VALUES ('tok-session', 1, '2099-01-01 00:00:00');
         INSERT INTO users (id, username, password_hash, role, share_token) VALUES (2,'u2','x','member','share-2');
         INSERT INTO sessions (token, user_id, expires_at) VALUES ('tok-member', 2, '2099-01-01 00:00:00');",
    )
    .unwrap();
}

fn write_shared(dir: &std::path::Path) -> std::path::PathBuf {
    let shared = dir.join("shared");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(
        shared.join("languages.json"),
        serde_json::to_vec(&json!([
            {"code": "en", "name": "English", "scryfall": "en"},
            {"code": "ja", "name": "Japanese", "scryfall": "ja"}
        ]))
        .unwrap(),
    )
    .unwrap();
    shared
}

fn router_for(dir: &std::path::Path, routes: &[&str], upstream: &str) -> Router {
    app(state_for(dir, routes, upstream))
}

fn state_for(dir: &std::path::Path, routes: &[&str], upstream: &str) -> AppState {
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        node_upstream: upstream.to_string(),
        static_dir: None,
        rust_routes: routes
            .iter()
            .map(ToString::to_string)
            .collect::<BTreeSet<_>>(),
        db_path: Some(dir.join("db.sqlite")),
        sidecar_url: None,
    };
    let mut st = AppState::new(cfg);
    st.shared_dir = Some(write_shared(dir));
    let model = dir.join("models");
    std::fs::create_dir_all(&model).unwrap();
    st.model_dir = Some(model);
    st
}

fn get_uri(uri: &str, auth: Option<&str>) -> Request {
    let mut b = Request::get(uri).body(Body::empty()).unwrap();
    if let Some(t) = auth {
        b.headers_mut().insert("authorization", t.parse().unwrap());
    }
    b
}

fn post_json(uri: &str, auth: Option<&str>, body: &str) -> Request {
    let mut b = Request::post(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    if let Some(t) = auth {
        b.headers_mut().insert("authorization", t.parse().unwrap());
    }
    b
}

async fn body_val(res: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

/// The `x-node` marker the fake node stamps on proxied responses, or a
/// diagnostic naming the status when the header is absent (the response stayed
/// local — the caller's assertion then fails with a readable left side).
fn x_node_header(res: &axum::response::Response) -> String {
    res.headers().get("x-node").map_or_else(
        || format!("<no x-node, status {}>", res.status().as_u16()),
        |v| v.to_str().unwrap().to_string(),
    )
}

async fn admin_ladder(r: Router, uri: &str) {
    let res = r.clone().oneshot(get_uri(uri, None)).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{uri}: no token");
    assert_eq!(
        body_val(res).await,
        json!({"error": "Access denied. No token provided."}),
        "{uri}: no-token body"
    );
    let res = r
        .clone()
        .oneshot(get_uri(uri, Some("Bearer nope")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{uri}: bad token");
    let res = r
        .clone()
        .oneshot(get_uri(uri, Some("Bearer tok-api")))
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::FORBIDDEN,
        "{uri}: api key on admin"
    );
    assert_eq!(
        body_val(res).await,
        json!({"error": "API keys cannot access admin endpoints. Use a login session."}),
        "{uri}: api-key body"
    );
    let res = r
        .clone()
        .oneshot(get_uri(uri, Some("Bearer tok-member")))
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::FORBIDDEN,
        "{uri}: member on admin"
    );
    assert_eq!(
        body_val(res).await,
        json!({"error": "Access denied. Administrator privileges required."}),
        "{uri}: member body"
    );
}

#[tokio::test]
async fn catalogs_auth_ladder_and_list_shape() {
    let dir = tempfile::tempdir().unwrap();
    seeded_db(dir.path());
    let node = spawn_fake_node().await;
    let r = router_for(dir.path(), &["catalog_build"], &format!("http://{node}"));
    admin_ladder(r.clone(), "/api/admin/catalogs").await;

    let res = r
        .clone()
        .oneshot(get_uri("/api/admin/catalogs", SESS))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let v = body_val(res).await;
    let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["catalogs", "progress", "last"]);
    assert!(v["catalogs"].is_array());

    let res = r
        .clone()
        .oneshot(get_uri("/api/admin/catalogs/progress", SESS))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let v = body_val(res).await;
    let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["progress", "last"]);
}

#[tokio::test]
async fn build_unknown_game_is_409_and_stop_idle_is_false() {
    let _job = BUILD_JOB.lock().await;
    let dir = tempfile::tempdir().unwrap();
    seeded_db(dir.path());
    let node = spawn_fake_node().await;
    let r = router_for(dir.path(), &["catalog_build"], &format!("http://{node}"));

    // Wait out any job another test may have left running (process-global).
    for _ in 0..100 {
        let res = r
            .clone()
            .oneshot(get_uri("/api/admin/catalogs/progress", SESS))
            .await
            .unwrap();
        if body_val(res).await["progress"].is_null() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    let res = r
        .clone()
        .oneshot(post_json(
            "/api/admin/catalogs/build",
            SESS,
            r#"{"game":"pokemon"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let v = body_val(res).await;
    assert_eq!(v["error"], "unknown game pokemon");
    assert!(v.get("progress").is_some());

    let res = r
        .oneshot(post_json("/api/admin/catalogs/stop", SESS, "{}"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let v = body_val(res).await;
    let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["stopped", "progress"]);
    assert_eq!(v["stopped"], false);
}

#[tokio::test]
async fn build_smoke_runs_to_done_and_last() {
    let _job = BUILD_JOB.lock().await;
    let dir = tempfile::tempdir().unwrap();
    seeded_db(dir.path());
    let node = spawn_fake_node().await;
    let r = router_for(dir.path(), &["catalog_build"], &format!("http://{node}"));

    // Serialize on the process-global job slot.
    let started = loop {
        let res = r
            .clone()
            .oneshot(get_uri("/api/admin/catalogs/progress", SESS))
            .await
            .unwrap();
        if body_val(res).await["progress"].is_null() {
            let res = r
                .clone()
                .oneshot(post_json(
                    "/api/admin/catalogs/build",
                    SESS,
                    r#"{"game":"mtg","skipCache":true,"sets":["zzz"]}"#,
                ))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let v = body_val(res).await;
            assert_eq!(
                v.as_object().unwrap().keys().collect::<Vec<_>>(),
                ["progress"]
            );
            break v["progress"].clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    let keys: Vec<&str> = started
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "game",
            "lang",
            "sets",
            "phase",
            "done",
            "total",
            "message",
            "startedAt",
            "cancelled"
        ]
    );
    assert_eq!(started["game"], "mtg");
    assert_eq!(started["lang"], "English");
    assert_eq!(started["sets"], json!(["zzz"]));
    assert_eq!(started["phase"], "starting");

    // The skipCache + empty-embed job finishes on its own; poll for last.
    let mut last = Value::Null;
    for _ in 0..100 {
        let res = r
            .clone()
            .oneshot(get_uri("/api/admin/catalogs/progress", SESS))
            .await
            .unwrap();
        let v = body_val(res).await;
        if !v["last"].is_null() && v["progress"].is_null() {
            last = v["last"].clone();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(!last.is_null(), "job never reached done");
    assert_eq!(last["phase"], "done");
    assert_eq!(
        last["message"],
        "0 cards embedded (0 new, 0 reused, 0 failed)"
    );
    assert_eq!(last["cancelled"], false);
}

/// Start one build (the caller holds `BUILD_JOB`, so the slot is free once
/// an earlier test's job finishes) and poll until it lands in `last`
/// (`Null` if it never does).
async fn run_build_to_last(r: &Router, body: &str) -> Value {
    for _ in 0..200 {
        let res = r
            .clone()
            .oneshot(get_uri("/api/admin/catalogs/progress", SESS))
            .await
            .unwrap();
        if body_val(res).await["progress"].is_null() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let res = r
        .clone()
        .oneshot(post_json("/api/admin/catalogs/build", SESS, body))
        .await
        .unwrap();
    let status = res.status();
    let started = body_val(res).await;
    assert_eq!(status, StatusCode::OK, "build start: {started}");
    for _ in 0..200 {
        let res = r
            .clone()
            .oneshot(get_uri("/api/admin/catalogs/progress", SESS))
            .await
            .unwrap();
        let v = body_val(res).await;
        if !v["last"].is_null() && v["progress"].is_null() {
            return v["last"].clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Value::Null
}

/// A catalog app whose Scryfall calls go to a scripted mock: `/cards/search`
/// answers `search` with the status script `statuses`.
async fn mock_catalog_app(
    dir: &std::path::Path,
    search: Value,
    statuses: Vec<u16>,
) -> (Router, Arc<mock_scryfall::MockState>) {
    seeded_db(dir);
    let node = spawn_fake_node().await;
    let (scry_addr, scry) = mock_scryfall::spawn_mock().await;
    *scry.search.lock().unwrap() = search;
    scry.statuses
        .lock()
        .unwrap()
        .insert("GET /cards/search".into(), statuses);
    let mut st = state_for(dir, &["catalog_build"], &format!("http://{node}"));
    st.scry = Arc::new(Scry::new(ScryEnv {
        local: true,
        local_url: format!("http://{scry_addr}"),
        base_url: format!("http://{scry_addr}"),
        gap_scale: 0.0,
    }));
    (app(st), scry)
}

/// The `(set_id, reason)` rows of `set_data_gaps`.
fn gap_rows(dir: &std::path::Path) -> Vec<(String, String)> {
    let conn = rusqlite::Connection::open(dir.join("db.sqlite")).unwrap();
    let mut stmt = conn
        .prepare("SELECT set_id, reason FROM set_data_gaps")
        .unwrap();
    let rows = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    rows
}

/// #262: Scryfall answers a set query with zero matches with 404
/// `not_found`; the cache phase records that set as an absent gap, not a
/// fetch failure.
#[tokio::test]
async fn build_cache_404_search_records_absent_gap() {
    let _job = BUILD_JOB.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let (r, scry) = mock_catalog_app(
        dir.path(),
        json!({"data": [], "has_more": false}),
        vec![404],
    )
    .await;

    let last = run_build_to_last(&r, r#"{"game":"mtg","sets":["zzz"]}"#).await;
    assert!(!last.is_null(), "job never reached done");
    assert_eq!(last["phase"], "done");
    assert_eq!(
        last["message"],
        "0 cards embedded (0 new, 0 reused, 0 failed), 1 set(s) skipped — no card data upstream"
    );
    assert_eq!(scry.hits_for("GET /cards/search").len(), 1);
    assert_eq!(
        gap_rows(dir.path()),
        [("zzz".to_string(), "no cards for set zzz".to_string())]
    );
}

/// #262: only the first page's 404 means "no cards". A 404 on a `next_page`
/// is a failed fetch even when the first page held no scannable images.
#[tokio::test]
async fn build_cache_404_on_next_page_is_a_failure() {
    let _job = BUILD_JOB.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let (r, scry) = mock_catalog_app(
        dir.path(),
        json!({
            "data": [{"id": "no-image", "name": "Imageless", "set": "zzz"}],
            "has_more": true,
            "next_page": "https://api.scryfall.com/cards/search?q=set%3Azzz&page=2"
        }),
        vec![200, 404],
    )
    .await;

    let last = run_build_to_last(&r, r#"{"game":"mtg","sets":["zzz"]}"#).await;
    assert!(!last.is_null(), "job never reached done");
    assert_eq!(last["phase"], "done");
    assert_eq!(
        last["message"],
        "0 cards embedded (0 new, 0 reused, 0 failed)"
    );
    assert_eq!(scry.hits_for("GET /cards/search").len(), 2);
    assert_eq!(gap_rows(dir.path()), Vec::<(String, String)>::new());
}

#[tokio::test]
async fn build_bad_json_forwards_to_node() {
    let dir = tempfile::tempdir().unwrap();
    seeded_db(dir.path());
    let node = spawn_fake_node().await;
    let r = router_for(dir.path(), &["catalog_build"], &format!("http://{node}"));
    let res = r
        .oneshot(post_json("/api/admin/catalogs/build", SESS, "{oops"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(x_node_header(&res), "1");
}

#[tokio::test]
async fn unknown_subpath_falls_through_to_node() {
    let dir = tempfile::tempdir().unwrap();
    seeded_db(dir.path());
    let node = spawn_fake_node().await;
    let r = router_for(dir.path(), &["catalog_build"], &format!("http://{node}"));
    let res = r
        .clone()
        .oneshot(get_uri("/api/admin/catalogs/nope", SESS))
        .await
        .unwrap();
    // Not a mounted route — the catch-all proxy owns it.
    assert_eq!(x_node_header(&res), "1");
}

#[tokio::test]
async fn models_status_shape_and_download_409() {
    let dir = tempfile::tempdir().unwrap();
    seeded_db(dir.path());
    let node = spawn_fake_node().await;
    let r = router_for(dir.path(), &["catalog_build"], &format!("http://{node}"));
    admin_ladder(r.clone(), "/api/admin/models").await;

    let res = r
        .clone()
        .oneshot(get_uri("/api/admin/models", SESS))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let v = body_val(res).await;
    let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        ["dir", "license", "models", "catalogs", "progress", "last"]
    );
    assert_eq!(
        v["dir"],
        dir.path().join("models").to_string_lossy().to_string()
    );
    assert!(v["models"].is_array() && !v["models"].as_array().unwrap().is_empty());
    assert!(v["models"].as_array().unwrap()[0]
        .get("present")
        .unwrap()
        .is_boolean());

    let res = r
        .clone()
        .oneshot(post_json(
            "/api/admin/models/download",
            SESS,
            r#"{"what":"bogus"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(
        body_val(res).await["error"],
        "nothing to download for \"bogus\""
    );

    // Non-GET on /api/admin/models falls through to Node's 404.
    let res = r
        .oneshot(post_json("/api/admin/models", SESS, "{}"))
        .await
        .unwrap();
    assert_eq!(x_node_header(&res), "1");
}

#[tokio::test]
async fn database_owns_catalog_routes_even_when_legacy_route_set_is_empty() {
    let _job = BUILD_JOB.lock().await;
    let dir = tempfile::tempdir().unwrap();
    seeded_db(dir.path());
    let node = spawn_fake_node().await;
    let r = router_for(dir.path(), &[], &format!("http://{node}"));
    for uri in [
        "/api/admin/catalogs",
        "/api/admin/catalogs/progress",
        "/api/admin/models",
    ] {
        let res = r.clone().oneshot(get_uri(uri, SESS)).await.unwrap();
        assert!(
            res.headers().get("x-node").is_none(),
            "{uri} should be handled natively"
        );
    }
    let res = r
        .oneshot(post_json(
            "/api/admin/catalogs/build",
            SESS,
            r#"{"game":"pokemon"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert!(res.headers().get("x-node").is_none());
}
