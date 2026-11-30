//! Shared helpers for the auth test binaries (included via #[path]).

use std::{net::SocketAddr, sync::Arc};

use axum::{
    body::Body,
    extract::Request,
    http::{HeaderMap, HeaderName, HeaderValue, Method},
};

use tower::ServiceExt;

use scrybox_server::{auth_support::uuid_v4, AppState, Config};

pub fn schema_fixture() -> &'static str {
    include_str!("./schema_fixture.sql")
}

pub fn build_router(routes: &[&str]) -> (axum::Router, Arc<scrybox_server::db::DbPool>) {
    let dir = std::env::temp_dir().join(format!("scrybox-auth-it-{}", uuid_v4()));
    std::fs::create_dir_all(&dir).expect("create temp dir for auth integration test");
    // DbPool opens READ_WRITE without CREATE — create the empty file first
    // (SQLite treats a zero-length file as a fresh database).
    std::fs::write(dir.join("bindarr.db"), []).expect("create empty bindarr.db in temp dir");
    let cfg = Config {
        bind: "127.0.0.1:0".parse().expect("statically valid bind address literal"),
        node_upstream: "http://127.0.0.1:1".to_string(),
        static_dir: Some(dir.clone()),
        rust_routes: routes.iter().map(ToString::to_string).collect(),
        db_path: Some(dir.join("bindarr.db")),
        sidecar_url: None,
    };
    let st = AppState::new(cfg);
    let pool = st.db.clone().expect("AppState::new with db_path set opens a DbPool");
    pool.get().expect("checkout from freshly opened pool")
        .execute_batch(schema_fixture())
        .expect("schema fixture applies to fresh database");
    (scrybox_server::app(st), pool)
}

/// Shared HTTP entry point for the auth-parity test binaries.
///
/// The 6-argument shape is currently pinned by callers in test binaries
/// owned by other lanes (`admin_users`, `marketplace`, `limited`,
/// `oidc_e2e`, `seed_cards`), so the `clippy::too_many_arguments`
/// warning stays recorded in `server/lint-baseline.json` instead of
/// being suppressed here. Tracked follow-up: once those lanes migrate
/// their call sites to a `TestRequest { method, uri, headers, body }`
/// parameter struct (the pattern already used by `StreamRequest` in
/// `body_limits.rs` and `ParkedProbe` in `authsweep_park.rs`), collapse
/// this signature and clear the baseline entry.
pub async fn request(
    router: &axum::Router,
    peer: SocketAddr,
    method: &str,
    uri: &str,
    headers: &[(&str, String)],
    body: Option<String>,
) -> (axum::http::StatusCode, HeaderMap, String) {
    let mut rb = Request::builder()
        .method(
            Method::from_bytes(method.as_bytes())
                .expect("caller passes a valid HTTP method literal"),
        )
        .uri(uri);
    for (k, v) in headers {
        rb = rb.header(
            HeaderName::from_bytes(k.as_bytes()).expect("caller passes valid header names"),
            HeaderValue::from_str(v).expect("caller passes valid header values"),
        );
    }
    let mut req = rb
        .body(body.map_or_else(Body::empty, Body::from))
        .expect("request built entirely from literals");
    req.extensions_mut().insert(axum::extract::ConnectInfo(peer));
    let res = router
        .clone()
        .oneshot(req)
        .await
        .expect("router answers the oneshot request");
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("response body drains");
    (status, headers, String::from_utf8_lossy(&bytes).into_owned())
}

pub fn peer() -> SocketAddr {
    "203.0.113.9:5555".parse().expect("statically valid TEST-NET peer address")
}

pub fn bearer(token: &str) -> Vec<(&'static str, String)> {
    vec![("authorization", format!("Bearer {token}"))]
}

pub fn json_ct() -> Vec<(&'static str, String)> {
    vec![("content-type", "application/json".into())]
}

pub fn merge(
    a: &[(&'static str, String)],
    b: &[(&'static str, String)],
) -> Vec<(&'static str, String)> {
    a.iter().chain(b.iter()).cloned().collect()
}
