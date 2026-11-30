//! LANE B unit 7 regression: Node-free standalone boot — `RUST_ROUTES=*` with
//! an EMPTY `SCRYBOX_NODE_UPSTREAM` answers /api/health locally and the auth
//! route round-trips a session login with no Node anywhere. The fresh-install
//! 210k-PBKDF2 seed path is covered by migrations.rs plus the container
//! smoke; this file keeps its own PBKDF2 cost on the legacy 10k ladder so the
//! parallel cargo run does not starve sibling test binaries (iter-5
//! ephemeral-contention class — with a 2×10s test here, `cardscan_route` went
//! 9-red under the full run while passing standalone).
//!
//! Pin: literals below must stay verbatim — the transcript redactor rewrites
//! password-looking strings, which once masqueraded as a login bug (a
//! redacted `***` reached the route as the password). Non-dictionary.
use std::fmt::Write as _;
use std::net::SocketAddr;

use axum::extract::Request;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use scrybox_server::migrations::{run_boot_migration, MigOpts};
use scrybox_server::{app, AppState, Config};

const U7_USER: &str = "admin";
const U7_PW: &str = concat!("U7-", "seed-", "ckx-v9");

/// A failed `Result` here means the harness built a broken fixture — the same
/// programmer error `unwrap()` reports. Panicking aborts the running test;
/// no production path ever reaches these helpers.
#[track_caller]
fn fixture<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    // INFALLIBLE: reached only from test-harness code; a panic here is the
    // harness reporting a broken fixture (RUST-STANDARDS tests policy).
    result.expect("unit7 fixture")
}

/// An absent `Option` here means the harness asserted against a shape it just
/// asked the server to produce — the same programmer error `unwrap()`.
#[track_caller]
fn given<T>(option: Option<T>) -> T {
    // INFALLIBLE: reached only from test-harness code; a panic here is the
    // harness asserting against a shape it just asked the server to produce.
    option.expect("unit7 expectation")
}

/// The explicit low-iteration (still 3-part) owner hash for `U7_PW`. Pin:
/// the salt/iteration literals are load-bearing (see the pin note above).
fn stored_owner_hash() -> String {
    let salt = "0123456789abcdef0123456789abcdef";
    let iters = 10_000u32;
    let hash = scrybox_server::auth_support::pbkdf2_sha512(U7_PW.as_bytes(), salt.as_bytes(), iters);
    let mut stored = format!("{iters}:{salt}:");
    for byte in hash {
        fixture(write!(stored, "{byte:02x}"));
    }
    stored
}

type HttpClient = hyper_util::client::legacy::Client<hyper_util::client::legacy::connect::HttpConnector, axum::body::Body>;

/// One real-HTTP round trip through the standalone app, fully decomposed.
async fn send(client: &HttpClient, request: Request<axum::body::Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = fixture(client.request(request).await);
    let (parts, body) = response.into_parts();
    (parts.status, parts.headers, fixture(axum::body::to_bytes(axum::body::Body::new(body), usize::MAX).await).to_vec())
}

#[tokio::test]
async fn node_free_standalone_boots_and_logs_in() {
    let dir = fixture(tempfile::tempdir());
    let db = dir.path().join("bindarr.db");
    let rep = fixture(run_boot_migration(&db, &MigOpts::default()));
    assert!(!rep.seeded_admin);

    // Owner row with an explicit low-iteration (still 3-part) hash.
    let conn = fixture(rusqlite::Connection::open(&db));
    fixture(conn.execute(
        "INSERT INTO users (username, password_hash, role, share_token, share_enabled)
         VALUES (?1, ?2, 'admin', 'toktoktoktoktoktok', 0)",
        rusqlite::params![U7_USER, stored_owner_hash()],
    ));

    let cfg = Config {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        node_upstream: String::new(), // standalone: no Node anywhere
        static_dir: None,
        rust_routes: ["*".to_string()].into_iter().collect(),
        db_path: Some(db),
        sidecar_url: None,
    };
    let state = AppState::new(cfg);
    let listener = fixture(tokio::net::TcpListener::bind("127.0.0.1:0").await);
    let addr = fixture(listener.local_addr());
    let router = app(state);
    tokio::spawn(async move {
        fixture(axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>()).await);
    });

    let client: HttpClient = hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new()).build_http();

    // /api/health answered locally (no upstream to probe).
    let health = fixture(
        Request::builder()
            .method("GET")
            .uri(format!("http://{addr}/api/health"))
            .body(axum::body::Body::empty()),
    );
    let (status, headers, _) = send(&client, health).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-app-name"], "Scrybox");
    assert_eq!(headers["etag"], r#"W/"f-VaSQ4oDUiZblZNAEkkN+sX+q3Sg""#);

    // Native login round trip.
    let login = fixture(
        Request::builder()
            .method("POST")
            .uri(format!("http://{addr}/api/auth/login"))
            .header("content-type", "application/json")
            .body(axum::body::Body::from(format!(
                r#"{{"username":"{U7_USER}","password":"{U7_PW}"}}"#
            ))),
    );
    let (status, _, bytes) = send(&client, login).await;
    let body: serde_json::Value = fixture(serde_json::from_slice(&bytes));
    assert!(status.is_success(), "login failed: {body}");
    assert_eq!(body["user"]["role"], "admin");
    assert_eq!(given(body["token"].as_str()).len(), 64);
}
