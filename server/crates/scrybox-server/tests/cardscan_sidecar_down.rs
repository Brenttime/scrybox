//! LANE B unit 6a — the sidecar-down arms. `CARDSCAN_URL` is a process-wide
//! boot snapshot (`cardscan.rs` `base_url` `OnceLock` mirrors Node's
//! module-load const), so each URL gets its OWN test binary: a second test in
//! the same binary would silently reuse whichever URL snapshotted first.
//! This binary: refused (bound-but-not-listening port) → 503
//! `{ok:false,unavailable:true,error:'Scanner service is not running'}`.
//! The DNS arm lives in `cardscan_dns_down.rs`; the junk-body 502 arm lives
//! in the main `cardscan_route` suite via the mock's 502 route.

use std::collections::BTreeSet;
use std::mem::{size_of, zeroed};
use std::path::PathBuf;

use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::routing::any;
use axum::Router;
use rusqlite::Connection;
use scrybox_server::{app, AppState, Config};
use serde_json::{json, Value};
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
    // Holds the bound-but-not-listening fd: dropping it frees the port and
    // a bind(0) mock in a sibling binary could claim it (the original
    // port-cursor flake shape).
    _fd: i32,
}

async fn harness(url: &str, fd: i32) -> Harness {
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
        _fd: fd,
    }
}

async fn post(r: &Router, path: &str, ct: &str, body: String) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(path)
        .header("authorization", "Bearer sess-1")
        .header("content-type", ct)
        // INFALLIBLE: fixed literal request parts cannot fail to build.
        .body(Body::from(body))
        .expect("build fixed post request");
    // INFALLIBLE: in-memory oneshot over an owned body — no transport layer.
    let resp = r.clone().oneshot(req).await.expect("oneshot post route");
    let st = resp.status();
    // INFALLIBLE: reading an owned in-memory body cannot fail.
    let b = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read post body");
    (st, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

/// Raw `AF_INET` socket, bound to an ephemeral `127.0.0.1` port, NEVER
/// `listen()`ed: connects get kernel RST (`ECONNREFUSED`) while the returned
/// fd keeps the port off-limits to `bind(0)` elsewhere. Caller must hold the
/// fd for the duration of the test.
fn bound_unlistening_port() -> (i32, u16) {
    // SAFETY: socket() takes only plain integer domain/type/protocol
    // arguments (no pointer preconditions); the returned fd is checked by
    // the assert immediately below.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    assert!(fd >= 0, "socket() failed");
    let addr = libc::sockaddr_in {
        sin_family: libc::AF_INET as u16,
        sin_port: 0,
        sin_addr: libc::in_addr {
            s_addr: u32::from_be(0x7f00_0001),
        },
        sin_zero: [0; 8],
    };
    // SAFETY: fd is a live socket from the assert above; addr is a fully
    // initialised sockaddr_in and the length matches its exact type.
    let rc = unsafe {
        libc::bind(
            fd,
            std::ptr::from_ref(&addr).cast::<libc::sockaddr>(),
            size_of::<libc::sockaddr_in>() as u32,
        )
    };
    assert_eq!(rc, 0, "bind() failed");
    // SAFETY: all-zero bit patterns are valid for sockaddr_in — every field
    // is a plain integer or byte array.
    let mut name: libc::sockaddr_in = unsafe { zeroed() };
    let mut len = size_of::<libc::sockaddr_in>() as libc::socklen_t;
    // SAFETY: fd is a bound socket; name/len are a writable sockaddr_in and
    // its exact size, which getsockname fills in.
    let rc = unsafe {
        libc::getsockname(
            fd,
            std::ptr::from_mut(&mut name).cast::<libc::sockaddr>(),
            std::ptr::from_mut(&mut len),
        )
    };
    assert_eq!(rc, 0, "getsockname() failed");
    (fd, u16::from_be(name.sin_port))
}

#[tokio::test]
async fn refused_sidecar_is_503_unavailable() {
    // A bound-but-NOT-listening socket: the kernel RSTs every SYN to it
    // (→ the route's ECONNREFUSED arm) and the port stays claimed for the
    // test's lifetime. The old bind-then-drop freed the port, and a bind(0)
    // mock in a sibling test binary used to steal it and answer 200 — the
    // workspace-run flake (std::net::TcpSocket is unstable, hence libc).
    // The tempdir/DB now live in the Harness too: iter-19 root-caused the
    // residual flake to a dropped tempdir deleting the shared OnceLock DB
    // path under workspace scheduling → DbPool::open Err → Rust routes
    // disabled → the proxy answered the fake node's 200.
    let (fd, port) = bound_unlistening_port();
    let h = harness(&format!("http://127.0.0.1:{port}"), fd).await;
    let (st, v) = post(
        &h.router,
        "/api/cardscan",
        "application/json",
        r#"{"cards":[{"a":1}]}"#.to_string(),
    )
    .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        v,
        json!({"ok":false,"unavailable":true,"error":"Scanner service is not running"})
    );
    let (st, v) = post(
        &h.router,
        "/api/cardscan/detect",
        "image/jpeg",
        "J".repeat(200),
    )
    .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(v["unavailable"], true);
}
