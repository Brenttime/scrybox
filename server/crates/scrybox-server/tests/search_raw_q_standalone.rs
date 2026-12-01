//! MVP standalone: GET /api/search with a raw Scryfall-syntax `q` on the
//! database/internet scopes (the Add Cards search box). In hybrid mode this
//! leg proxies to Node; with no Node upstream it used to answer 502
//! "Upstream unavailable". It is now served natively (`search.rs` `RawQ`).

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;

use axum::{
    body::Body,
    extract::{ConnectInfo, Query, Request},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
    Router,
};
use rusqlite::Connection;
use scrybox_server::{app, AppState, Config};
use serde_json::{json, Value};
use tower::ServiceExt;

type Hits = Arc<Mutex<Vec<String>>>;

/// A failed `Result` here means the harness built a broken fixture — the
/// same programmer error `unwrap()` reports. Panicking aborts the running
/// test; no production path ever reaches these helpers.
#[track_caller]
fn fixture<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    // INFALLIBLE: reached only from test-harness code; a panic here is the
    // harness reporting a broken fixture (RUST-STANDARDS tests policy).
    result.expect("search-raw-q fixture")
}

/// An absent `Option` here means the harness asserted against a shape it
/// just asked the server to produce — the same programmer error `unwrap()`.
#[track_caller]
fn given<T>(option: Option<T>) -> T {
    // INFALLIBLE: reached only from test-harness code; a panic here is the
    // harness asserting against a shape it just asked the server to produce.
    option.expect("search-raw-q expectation")
}

/// Lock one of the mock's in-process mutexes. A poisoned mutex here means a
/// previous test panicked while holding it — a red suite either way.
#[track_caller]
fn shared<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // INFALLIBLE: these mutexes guard in-process stub state only; nothing
    // user-controlled runs while they are held, so they can never be poisoned.
    mutex.lock().expect("search-raw-q stub lock")
}

async fn mock_scryfall(hits: Hits) -> String {
    let r = Router::new().route(
        "/cards/search",
        get(move |Query(qs): Query<std::collections::HashMap<String, String>>| {
            let hits = Arc::clone(&hits);
            async move {
                let q = qs.get("q").cloned().unwrap_or_default();
                shared(&hits).push(q.clone());
                if q.contains("zzznomatch") {
                    return (StatusCode::NOT_FOUND, axum::Json(json!({"object":"error","status":404}))).into_response();
                }
                if q.contains("badsyntax(") {
                    return (StatusCode::BAD_REQUEST, axum::Json(json!({"object":"error","status":400}))).into_response();
                }
                axum::Json(json!({
                    "object": "list", "total_cards": 2, "has_more": false,
                    "data": [
                        {"object":"card","id":"11111111-aaaa-4aaa-8aaa-111111111111","name":"Lightning Bolt","lang":"en",
                         "set":"lea","set_name":"Alpha","collector_number":"161","rarity":"common","type_line":"Instant",
                         "cmc":1.0,"color_identity":["R"],"image_uris":{"normal":"http://x/a.jpg"},"prices":{"usd":"500.00"}},
                        {"object":"card","id":"22222222-bbbb-4bbb-8bbb-222222222222","name":"Lightning Bolt","lang":"en",
                         "set":"m10","set_name":"Magic 2010","collector_number":"146","rarity":"common","type_line":"Instant",
                         "cmc":1.0,"color_identity":["R"],"image_uris":{"normal":"http://x/b.jpg"},"prices":{"usd":"1.00"}}
                    ]
                }))
                .into_response()
            }
        }),
    );
    let l = fixture(tokio::net::TcpListener::bind("127.0.0.1:0").await);
    let addr = fixture(l.local_addr());
    tokio::spawn(async move { fixture(axum::serve(l, r).await) });
    format!("http://{addr}")
}

struct H {
    router: Router,
    db: std::path::PathBuf,
    hits: Hits,
    _dir: tempfile::TempDir,
}

async fn harness() -> H {
    let dir = fixture(tempfile::tempdir());
    let db = dir.path().join("t.db");
    let conn = fixture(Connection::open(&db));
    fixture(conn.execute_batch(include_str!("schema_fixture.sql")));
    fixture(
        conn.execute_batch(
            "INSERT INTO users (id, username, password_hash, role, share_token, share_enabled, api_key)
           VALUES (1,'u1','x','member','tok-1',1,NULL);
         INSERT INTO sessions (token, user_id, expires_at) VALUES ('sess-1', 1, '2099-01-01 00:00:00');",
        ),
    );
    drop(conn);
    let hits: Hits = Arc::new(Mutex::new(Vec::new()));
    let base = mock_scryfall(Arc::clone(&hits)).await;
    let cfg = Config {
        bind: fixture("127.0.0.1:0".parse()),
        node_upstream: String::new(),
        static_dir: None,
        rust_routes: ["search".to_string()].into_iter().collect::<BTreeSet<_>>(),
        db_path: Some(db.clone()),
        sidecar_url: None,
    };
    let mut st = AppState::new(cfg);
    st.scry = Arc::new(scrybox_server::scryfall::Scry::new(
        scrybox_server::scryfall::ScryEnv {
            local: false,
            local_url: base.clone(),
            base_url: base,
            gap_scale: 0.0,
        },
    ));
    H {
        router: app(st),
        db,
        hits,
        _dir: dir,
    }
}

async fn get_search(r: &Router, qs: &str) -> (StatusCode, axum::http::HeaderMap, Value) {
    let req = fixture(
        Request::builder()
            .uri(format!("/api/search?{qs}"))
            .header("authorization", "Bearer sess-1")
            .extension(ConnectInfo(SocketAddr::new(
                fixture("127.0.0.9".parse::<IpAddr>()),
                5555,
            )))
            .body(Body::empty()),
    );
    let res = fixture(r.clone().oneshot(req).await);
    let st = res.status();
    let h = res.headers().clone();
    let b = fixture(axum::body::to_bytes(res.into_body(), usize::MAX).await);
    (st, h, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

#[tokio::test]
async fn standalone_raw_q_internet_search_is_native() {
    let h = harness().await;
    let (st, hd, v) = get_search(
        &h.router,
        "q=%21%22Lightning+Bolt%22+unique%3Aprints&scope=internet&lang=en&page=1&limit=250",
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let arr = given(v.as_array());
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["name"], "Lightning Bolt");
    assert_eq!(arr[0]["id"], "mtg-11111111-aaaa-4aaa-8aaa-111111111111");
    assert_eq!(arr[0]["owned_qty"], 0);
    assert_eq!(hd["x-total-count"], "2");
    assert_eq!(hd["x-source"], "scryfall");
    // Verbatim (parser-rejected subset) upstream query, English unscoped.
    assert_eq!(
        shared(&h.hits)[0],
        "!\"lightning bolt\" unique:prints",
        "toScryfall(ast): Node lowercases name leaves"
    );
    // cacheCards wrote the printings.
    let n: i64 = fixture(fixture(Connection::open(&h.db)).query_row(
        "SELECT COUNT(*) FROM card_cache WHERE name='Lightning Bolt'",
        [],
        |r| r.get(0),
    ));
    assert_eq!(n, 2);
}

#[tokio::test]
async fn standalone_raw_q_error_arms() {
    let h = harness().await;
    let (st, _, v) = get_search(&h.router, "q=zzznomatch&scope=internet").await;
    assert_eq!((st, v), (StatusCode::OK, json!([])));
    let (st, _, v) = get_search(&h.router, "q=badsyntax(&scope=database").await;
    assert_eq!(
        (st, v),
        (StatusCode::BAD_REQUEST, json!({"error":"INVALID_QUERY"}))
    );
    // Non-English: (q) scoping + lang:code + include_multilingual.
    let (st, _, _) = get_search(&h.router, "q=bolt&lang=ja").await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        shared(&h.hits).iter().any(|q| q == "(bolt) lang:ja"),
        "{:?}",
        shared(&h.hits)
    );
}
