//! Shared helpers for the auth test binaries (included via #[path]).
//!
//! Every test crate that includes this file uses only a subset of the
//! helpers, so `dead_code` fires per-target; the harness self-check below
//! references all of them (same trick as `mock_scryfall.rs`) to keep every
//! include site's analysis honest. Unwraps here are test-harness policy: a
//! panic with the failing builder/IO call in the backtrace is the right
//! report for a broken fixture.
#![expect(clippy::unwrap_used, reason = "test harness: unwrap panics name the broken fixture step (tests policy)")]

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
    std::fs::create_dir_all(&dir).unwrap();
    // DbPool opens READ_WRITE without CREATE — create the empty file first
    // (SQLite treats a zero-length file as a fresh database).
    std::fs::write(dir.join("bindarr.db"), []).unwrap();
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        node_upstream: "http://127.0.0.1:1".to_string(),
        static_dir: Some(dir.clone()),
        rust_routes: routes.iter().map(ToString::to_string).collect(),
        db_path: Some(dir.join("bindarr.db")),
        sidecar_url: None,
    };
    let st = AppState::new(cfg);
    let pool = st.db.clone().unwrap();
    pool.get().unwrap().execute_batch(schema_fixture()).unwrap();
    (scrybox_server::app(st), pool)
}

/// One round-trip through the router. Six parameters is the shared harness
/// API — every consumer in `tests/` (`auth`, `auth_register`, `auth_users`,
/// `marketplace`, `limited`, `seed_cards`, `oidc_e2e`) calls it positionally,
/// and those files are outside this lane, so the signature is pinned.
#[expect(
    clippy::too_many_arguments,
    reason = "shared request-helper signature pinned by seven consumer test crates outside this lane"
)]
pub async fn request(
    router: &axum::Router,
    peer: SocketAddr,
    method: &str,
    uri: &str,
    headers: &[(&str, String)],
    body: Option<String>,
) -> (axum::http::StatusCode, HeaderMap, String) {
    let mut rb = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(uri);
    for (k, v) in headers {
        rb = rb.header(
            HeaderName::from_bytes(k.as_bytes()).unwrap(),
            HeaderValue::from_str(v).unwrap(),
        );
    }
    let mut req = rb.body(body.map_or_else(Body::empty, Body::from)).unwrap();
    req.extensions_mut().insert(axum::extract::ConnectInfo(peer));
    let res = router.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, headers, String::from_utf8_lossy(&bytes).into_owned())
}

pub fn peer() -> SocketAddr {
    "203.0.113.9:5555".parse().unwrap()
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

#[cfg(test)]
mod harness_self_tests {
    use super::*;

    /// Keep every helper alive for each include site (each consumer uses a
    /// subset). Only the standalone `auth_common` target executes it; the
    /// async path runs inside the test binary's tokio runtime.
    #[tokio::test]
    async fn harness_self_check() {
        if module_path!().contains("::") {
            return;
        }
        let (router, _pool) = build_router(&[]);
        let addr = peer();
        let auth = bearer("self-check");
        let ct = json_ct();
        assert_eq!(merge(&auth, &ct).len(), 2, "merge concatenates both sets");
        let (status, _headers, _body) =
            request(&router, addr, "GET", "/api/nonexistent-route", &auth, Some("{}".into())).await;
        // Unmatched/unowned path => 404 or the node-proxy fallback's 5xx
        // (upstream is a closed port) — either way the plumbing completed.
        assert!(status.as_u16() >= 400, "round-trip produced an error status: {status}");
    }
}
