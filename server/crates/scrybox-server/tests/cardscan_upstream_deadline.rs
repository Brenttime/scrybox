//! #218 (server half) — a sidecar reply that stalls MID-BODY. The
//! `/api/cardscan/status` probe deadline (2.5 s) must cover the body read,
//! not only the headers: old code returned headers in time and then waited
//! on the body forever. `CARDSCAN_URL` is snapshotted once per process, so
//! this scenario owns its test binary. The 40 MB streaming cap is pinned by
//! the `body_cap_tests` unit tests in `src/cardscan/upstream.rs`.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::Router;
use rusqlite::Connection;
use scrybox_server::{app, AppState, Config};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

/// A failed `Result` here means the harness built a broken fixture.
#[track_caller]
fn fixture<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    // INFALLIBLE: reached only from test-harness code; a panic here is the
    // harness reporting a broken fixture (RUST-STANDARDS tests policy).
    result.expect("harness fixture")
}

fn seeded_db(dir: &std::path::Path) -> PathBuf {
    let path = dir.join("t.db");
    let conn = fixture(Connection::open(&path));
    fixture(conn.execute_batch(include_str!("schema_fixture.sql")));
    fixture(conn.execute_batch(
        "INSERT INTO users (id, username, password_hash, role, share_token, share_enabled, api_key)
           VALUES (1,'u1','x','member','tok-1',1,NULL);
         INSERT INTO sessions (token, user_id, expires_at) VALUES ('sess-1', 1, '2099-01-01 00:00:00');",
    ));
    path
}

/// Raw HTTP/1.1 mock: reads the request head, sends headers announcing a
/// 100-byte body plus 6 bytes of it, then holds the socket open silently.
/// `delivered` is set once that partial reply was written successfully.
async fn stalling_sidecar(delivered: Arc<AtomicBool>) -> String {
    let l = fixture(tokio::net::TcpListener::bind("127.0.0.1:0").await);
    let addr = fixture(l.local_addr());
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = l.accept().await {
            let delivered = Arc::clone(&delivered);
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let reply = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n{\"ok\":";
                if sock.write_all(reply).await.is_ok() && sock.flush().await.is_ok() {
                    delivered.store(true, Ordering::SeqCst);
                }
                tokio::time::sleep(Duration::from_secs(60)).await;
            });
        }
    });
    format!("http://{addr}")
}

fn router(db: PathBuf) -> Router {
    app(AppState::new(Config {
        // INFALLIBLE: literal loopback socket address.
        bind: "127.0.0.1:0".parse().expect("literal bind addr"),
        node_upstream: "http://127.0.0.1:9".into(),
        static_dir: None,
        rust_routes: ["cardscan"]
            .into_iter()
            .map(String::from)
            .collect::<BTreeSet<_>>(),
        db_path: Some(db),
        sidecar_url: None,
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_probe_deadline_covers_a_body_stalled_after_headers() {
    let delivered = Arc::new(AtomicBool::new(false));
    let url = stalling_sidecar(Arc::clone(&delivered)).await;
    std::env::set_var("CARDSCAN_URL", &url);
    let dir = fixture(tempfile::tempdir());
    let r = router(seeded_db(dir.path()));

    let req = fixture(
        Request::builder()
            .uri("/api/cardscan/status")
            .header("authorization", "Bearer sess-1")
            .body(Body::empty()),
    );
    // Watchdog well past the 2.5 s probe deadline: old code never returns.
    let resp = tokio::time::timeout(Duration::from_secs(15), r.oneshot(req)).await;
    assert!(
        delivered.load(Ordering::SeqCst),
        "mock must have sent headers + a partial body"
    );
    let status = resp.ok().map(|r| fixture(r).status());
    assert_eq!(
        status,
        Some(StatusCode::BAD_GATEWAY),
        "a body stalled after headers must fail at the probe deadline, not hang"
    );
}
