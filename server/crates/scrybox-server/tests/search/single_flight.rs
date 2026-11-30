
use crate::harness::next_peer;
use crate::harness::{burst, get, seeded_db, sidecar_state};
use crate::stubs::{spawn_fake_node, spawn_fake_sidecar};
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::extract::Request;
use axum::http::StatusCode;
use scrybox_server::app;
use scrybox_server::AppState;
use scrybox_server::Config;
use std::collections::BTreeSet;
use std::sync::Arc;
use tower::ServiceExt;

/// The write-mix moment: a burst of concurrent requests hits one cold key.
/// Without single-flight each request runs its own build — and, on the walk
/// leg, pages the sidecar for itself (the iter-7 realistic p99 tail). With
/// it, exactly ONE computation serves the burst (mirrors the collection and
/// stats tests; the sidecar `seen` log is the walk-path `compute()` count).
#[tokio::test]
async fn concurrent_misses_coalesce_into_one_sidecar_walk() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    let upstream = format!("http://{}", spawn_fake_node().await);
    let (sidecar, seen) = spawn_fake_sidecar().await;
    let r = app(sidecar_state(path, &upstream, &sidecar));

    let hits = burst(
        &r,
        "/api/search?scope=database&name=Kodama%20of%20the%20West%20Tree&page=1&limit=20",
    )
    .await;
    for (s, h, b) in &hits {
        assert_eq!(*s, StatusCode::OK);
        assert_eq!(h.get("x-source").unwrap(), "scryfall");
        assert!(
            h.get("x-node").is_none(),
            "burst must not fall through to Node"
        );
        assert_eq!(
            b, &hits[0].2,
            "every waiter in the burst gets the same body"
        );
    }
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen.len(),
        1,
        "burst of 8 cold requests must page the sidecar exactly once, got {seen:?}"
    );
}

#[tokio::test]
async fn concurrent_misses_coalesce_into_one_build() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    let upstream = format!("http://{}", spawn_fake_node().await);
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        node_upstream: upstream,
        static_dir: None,
        rust_routes: ["search".to_string()].into_iter().collect::<BTreeSet<_>>(),
        db_path: Some(path),
        sidecar_url: None,
    };
    let mut st = AppState::new(cfg);
    st.stale_refresh = false;
    let cache = Arc::clone(&st.search_cache);
    let r = app(st);

    let hits = burst(&r, "/api/search?scope=database&name=Sol%20Ring").await;
    for (s, _, b) in &hits {
        assert_eq!(*s, StatusCode::OK);
        assert_eq!(
            b, &hits[0].2,
            "every waiter in the burst gets the same body"
        );
    }
    assert_eq!(
        cache.computes(),
        1,
        "burst of 8 cold requests must compute the body exactly once"
    );
}

/// Gate D iter-25: distinct cold keys no longer spawn unbounded parallel
/// builds — every CPU leg queues on the shared build budget (twin of the
/// collection cache's `builds`, iter 15). Saturate the budget by hand,
/// start one cold request, and it must sit queued until a permit frees.
/// The unbounded (pre-iter-25) code completes this request during the
/// sleep, so the assertion below fails without the gate — it guards the
/// gate itself, not the fixture.
#[tokio::test]
async fn cold_build_waits_for_the_build_budget() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    let upstream = format!("http://{}", spawn_fake_node().await);
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        node_upstream: upstream,
        static_dir: None,
        rust_routes: ["search".to_string()].into_iter().collect::<BTreeSet<_>>(),
        db_path: Some(path),
        sidecar_url: None,
    };
    let mut st = AppState::new(cfg);
    st.stale_refresh = false;
    let cache = Arc::clone(&st.search_cache);
    let r = app(st);
    assert_eq!(
        cache.build_permits_available(),
        2,
        "search build budget is 2 (collection parity)"
    );

    let p1 = cache.build_permit().await;
    let p2 = cache.build_permit().await;
    assert_eq!(cache.build_permits_available(), 0);

    let h = {
        let r = r.clone();
        tokio::spawn(async move {
            let req = Request::builder()
                .method("GET")
                .uri("/api/search?scope=database&name=Sol%20Ring")
                .header("authorization", "Bearer tok-session")
                .extension(ConnectInfo(next_peer()))
                .body(Body::empty())
                .unwrap();
            r.oneshot(req).await.unwrap().status()
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        !h.is_finished(),
        "cold build must queue while the build budget is saturated"
    );
    drop((p1, p2));
    let status = tokio::time::timeout(std::time::Duration::from_secs(10), h)
        .await
        .expect("request must complete once the budget frees")
        .unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        cache.computes(),
        1,
        "the queued request computed exactly one body"
    );
}
