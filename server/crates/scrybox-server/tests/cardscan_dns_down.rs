//! LANE B unit 6a (DNS arm) — separate binary from `cardscan_sidecar_down.rs`
//! because the `cardscan.rs` `base_url()` is a PROCESS-WIDE boot snapshot
//! (mirrors Node's module-load `const BASE = process.env.CARDSCAN_URL ...`): two
//! tests in one binary would share whichever URL snapshotted first, and the
//! second test would silently exercise the wrong failure mode (both map to
//! the same upstreamError 503 body, so it passed vacuously — iter-19 fix).

use std::collections::BTreeSet;
use std::path::PathBuf;

use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::routing::any;
use axum::Router;
use rusqlite::Connection;
use scrybox_server::{app, AppState, Config};
use serde_json::Value;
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

fn seeded_db(dir: &std::path::Path) -> PathBuf {
    let path = dir.join("t.db");
    // INFALLIBLE: checked-in fixture SQL + fixed INSERTs against a brand-new
    // tempdir DB; a failure here is a fixture bug, named by the expect.
    let conn = Connection::open(&path).expect("open test sqlite db");
    conn.execute_batch(include_str!("schema_fixture.sql"))
        .expect("apply schema_fixture.sql");
    conn.execute_batch(
        "INSERT INTO users (id, username, password_hash, role, share_token, share_enabled, api_key)
           VALUES (1,'u1','x','member','tok-1',1,NULL);
         INSERT INTO sessions (token, user_id, expires_at) VALUES ('sess-1', 1, '2099-01-01 00:00:00');",
    )
    // INFALLIBLE: fixed seed INSERTs against the just-applied fixture schema.
    .expect("seed user + session");
    path
}

struct Harness {
    router: Router,
    _dir: tempfile::TempDir,
}

async fn harness(url: &str) -> Harness {
    let dir = fixture(tempfile::tempdir());
    let db = seeded_db(dir.path());
    std::env::set_var("CARDSCAN_URL", url);
    let node = {
        let l = fixture(tokio::net::TcpListener::bind("127.0.0.1:0").await);
        let a = fixture(l.local_addr());
        tokio::spawn(async move {
            fixture(
                axum::serve(
                    l,
                    Router::new().fallback(any(|| async { (StatusCode::OK, "node") })),
                )
                .await,
            );
        });
        a
    };
    Harness {
        router: app(AppState::new(Config {
            // INFALLIBLE: literal loopback socket address.
            bind: "127.0.0.1:0".parse().expect("literal bind addr"),
            node_upstream: format!("http://{node}"),
            static_dir: None,
            rust_routes: ["cardscan"]
                .into_iter()
                .map(String::from)
                .collect::<BTreeSet<_>>(),
            db_path: Some(db),
            sidecar_url: None,
        })),
        _dir: dir,
    }
}

#[tokio::test]
async fn dns_failure_is_503_unavailable() {
    let h = harness("http://cardscan-does-not-exist.invalid:8321").await;
    let req = Request::builder()
        .method("GET")
        .uri("/api/cardscan/status")
        .header("authorization", "Bearer sess-1")
        // INFALLIBLE: fixed literal request parts cannot fail to build.
        .body(Body::empty())
        .expect("build fixed status request");
    // INFALLIBLE: in-memory oneshot over an owned body — no transport layer.
    let resp = h
        .router
        .clone()
        .oneshot(req)
        .await
        .expect("oneshot status route");
    let st = resp.status();
    // INFALLIBLE: reading an owned in-memory body cannot fail.
    let b = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read status body");
    let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
    // status GET also maps through upstreamError on DNS failure.
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        v,
        serde_json::json!({"ok":false,"unavailable":true,"error":"Scanner service is not running"})
    );
}
