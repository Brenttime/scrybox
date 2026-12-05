//! #218 (server half) — sidecar replies that stall or overflow MID-BODY.
//! `CARDSCAN_URL` is snapshotted once per process, so this binary owns one
//! raw-TCP mock sidecar whose behaviour is switched per scenario; the
//! scenarios run sequentially inside ONE test for that reason.
//!
//! - stall: headers + part of a `Content-Length` body, then silence. The
//!   2.5 s status-probe deadline must cover the body read (→ 502), not
//!   only the headers (old code: hung forever).
//! - oversize: an endless chunked body. The 40 MB cap must trip while
//!   streaming, so the mock sees the connection close after ~40 MB, not
//!   after the deadline has buffered gigabytes.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::routing::any;
use axum::Router;
use rusqlite::Connection;
use scrybox_server::{app, AppState, Config};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

const MODE_STALL: u8 = 0;
const MODE_ENDLESS: u8 = 1;
/// `MAX_UPSTREAM_BODY` (40 MB) plus generous room for loopback socket
/// buffers; a deadline-only fix would stream for the full 2.5 s instead.
const OVERSIZE_SENT_CEILING: u64 = 40 * 1024 * 1024 + 16 * 1024 * 1024;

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

/// Raw HTTP/1.1 mock: reads the request head, then misbehaves per `mode`.
/// `sent` counts body bytes written on the endless leg.
async fn mock_sidecar(mode: Arc<AtomicU8>, sent: Arc<AtomicU64>) -> String {
    let l = fixture(tokio::net::TcpListener::bind("127.0.0.1:0").await);
    let addr = fixture(l.local_addr());
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = l.accept().await else {
                return;
            };
            let mode = mode.load(Ordering::SeqCst);
            let sent = sent.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                if mode == MODE_STALL {
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n{\"ok\":")
                        .await;
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    return;
                }
                if sock
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                let payload = vec![b' '; 64 * 1024];
                let mut chunk = format!("{:x}\r\n", payload.len()).into_bytes();
                chunk.extend_from_slice(&payload);
                chunk.extend_from_slice(b"\r\n");
                while sock.write_all(&chunk).await.is_ok() {
                    sent.fetch_add(payload.len() as u64, Ordering::SeqCst);
                }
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

/// GET /api/cardscan/status (sidecar `/api/health`, 2.5 s probe deadline),
/// bounded by an outer watchdog so a regression fails instead of hanging.
async fn status(r: &Router) -> Option<StatusCode> {
    let req = fixture(
        Request::builder()
            .uri("/api/cardscan/status")
            .header("authorization", "Bearer sess-1")
            .body(Body::empty()),
    );
    let resp = tokio::time::timeout(Duration::from_secs(15), r.clone().oneshot(req)).await;
    resp.ok().map(|r| fixture(r).status())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deadline_covers_body_and_cap_trips_while_streaming() {
    let mode = Arc::new(AtomicU8::new(MODE_STALL));
    let sent = Arc::new(AtomicU64::new(0));
    let url = mock_sidecar(mode.clone(), sent.clone()).await;
    std::env::set_var("CARDSCAN_URL", &url);
    let dir = fixture(tempfile::tempdir());
    let r = router(seeded_db(dir.path()));

    // Stall after headers: the probe deadline must end the body read.
    assert_eq!(
        status(&r).await,
        Some(StatusCode::BAD_GATEWAY),
        "a body stalled after headers must fail at the deadline, not hang"
    );

    // Endless body: the cap must end the read while streaming.
    mode.store(MODE_ENDLESS, Ordering::SeqCst);
    assert_eq!(status(&r).await, Some(StatusCode::BAD_GATEWAY));
    // Let the mock observe the closed socket, then check it stopped early.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let total = sent.load(Ordering::SeqCst);
    assert!(
        total < OVERSIZE_SENT_CEILING,
        "oversize body must be cut at the 40 MB cap while streaming; mock sent {total} bytes"
    );
}
