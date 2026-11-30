use crate::harness::{router_for, seeded_db};
use crate::stubs::spawn_fake_node;
use axum::body::Body;
use axum::extract::Request;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::Router;
use serde_json::json;
use serde_json::Value;
use std::net::SocketAddr;
use tower::ServiceExt;

/// An authenticated GET of the limiter-pinned search URL, arriving from
/// `client` (`ConnectInfo` carries the per-IP limiter key).
async fn search_hit_from(r: &Router, client: SocketAddr) -> (StatusCode, HeaderMap, Vec<u8>) {
    let req = Request::builder()
        .method("GET")
        .uri("/api/search?game=mtg&name=Sol%20Ring")
        .extension(axum::extract::connect_info::ConnectInfo(client))
        .header("authorization", "Bearer tok-session")
        .body(Body::empty())
        .unwrap();
    let res = r.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, headers, body)
}

/// express-rate-limit's response headers (middleware/auth.js: 300/15min
/// window) — present on EVERY authenticated search response, with the
/// bucket decremented `i` times.
#[expect(
    clippy::missing_assert_message,
    reason = "test assertion helper outside a #[test] fn; the ratelimit-policy header name is the message"
)]
fn assert_limiter_headers(h: &HeaderMap, i: u32) {
    assert_eq!(
        h.get("ratelimit-limit").map(|v| v.to_str().unwrap()),
        Some("300"),
        "every authenticated search response carries the limiter headers (request {i})"
    );
    assert_eq!(
        h.get("ratelimit-remaining").map(|v| v.to_str().unwrap()),
        Some((300 - i).to_string().as_str()),
        "bucket advances on every request, including cache hits (request {i})"
    );
    assert_eq!(
        h.get("ratelimit-policy").map(|v| v.to_str().unwrap()),
        Some("300;w=900")
    );
}

/// Header value as an owned String (None when absent/not-UTF-8).
fn header_string(h: &HeaderMap, name: &str) -> Option<String> {
    h.get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// Node mounts express-rate-limit's searchLimiter (300/15min per client IP,
/// middleware/auth.js) ahead of searchCards, AFTER authenticateToken. The
/// e2e F3-TC4 burst is the integration proof; this is the unit regression for
/// the bucket advancing on EVERY authenticated request — including ones the
/// native path serves from cache (the iter-7 bug: cache hits skipped the
/// bucket, so 350-request bursts never saw a 429). Unique client IP so the
/// process-global limiter cannot collide with the other tests' 127.0.0.1.
#[tokio::test]
async fn search_limiter_blocks_after_300_per_ip_in_window() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for(
        seeded_db(dir.path()),
        &["search"],
        &format!("http://{upstream}"),
    );

    let client_ip = |i: u32| {
        format!("203.0.113.9:{}", 40000 + i)
            .parse::<SocketAddr>()
            .unwrap()
    };

    for i in 1..=300 {
        let (s, h, _) = search_hit_from(&r, client_ip(i)).await;
        assert_ne!(
            s,
            StatusCode::TOO_MANY_REQUESTS,
            "request {i} must not be limited yet"
        );
        assert_limiter_headers(&h, i);
    }

    let (s, h, b) = search_hit_from(&r, client_ip(301)).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap(),
        json!({ "error": "Too many searches. Please slow down and try again shortly." })
    );
    assert_eq!(
        h.get("ratelimit-remaining").map(|v| v.to_str().unwrap()),
        Some("0")
    );
    assert_eq!(
        header_string(&h, "retry-after"),
        header_string(&h, "ratelimit-reset"),
        "retry-after mirrors ratelimit-reset"
    );

    // A different client IP has its own bucket (per-IP key, not global).
    let other_ip = "203.0.113.10:40000".parse::<SocketAddr>().unwrap();
    let (s, _, _) = search_hit_from(&r, other_ip).await;
    assert_ne!(s, StatusCode::TOO_MANY_REQUESTS, "bucket is per client IP");
}
