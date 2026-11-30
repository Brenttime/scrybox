//! LANE-A iter-49: POST /api/admin/seed-cards (routes/admin.js:19 — the
//! last Lane-A route). Route-level tests pin the middleware order
//! (normalJson 500/413 BEFORE auth), the auth+admin gates, the
//! getCardsBySet twin (429-only retry ladder, per-set failure → [] → cache
//! fallback, empty cache → 502), the `ALLOCATION_CONFLICT` abort (409,
//! transaction rolled back), the 208-insert shape (random qty/price pinned
//! only by PREDICATES — the count is random by design and asserted against
//! SUM(quantity) instead), the set-scoped DELETE, and the non-POST proxy.
use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::Request;
use axum::http::HeaderMap;
use axum::http::HeaderName;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::any;
use axum::Router;
use serde_json::json;
use serde_json::Value;
use std::sync::MutexGuard;

use scrybox_server::auth_support::uuid_v4;
use scrybox_server::AppState;
use scrybox_server::Config;

/// A failed `Result` here means the harness built a broken fixture — the
/// same programmer error `unwrap()` reports. Panicking aborts the running
/// test; no production path ever reaches these helpers.
#[track_caller]
fn fixture<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    // INFALLIBLE: reached only from test-harness code; a panic here is the
    // harness reporting a broken fixture (RUST-STANDARDS tests policy).
    result.expect("seed-cards fixture")
}

/// An absent `Option` here means the harness asserted against a shape it
/// just asked the server to produce — the same programmer error `unwrap()`.
#[track_caller]
fn given<T>(option: Option<T>) -> T {
    // INFALLIBLE: reached only from test-harness code; a panic here is the
    // harness asserting against a shape it just asked the server to produce.
    option.expect("seed-cards expectation")
}

/// Lock one of the mock's in-process mutexes. A poisoned mutex here means a
/// previous test panicked while holding it — a red suite either way.
#[track_caller]
fn shared<T>(mutex: &std::sync::Mutex<T>) -> MutexGuard<'_, T> {
    // INFALLIBLE: these mutexes guard in-process stub state only; nothing
    // user-controlled runs while they are held, so they can never be poisoned.
    mutex.lock().expect("seed-cards stub lock")
}

#[path = "./auth_common.rs"]
#[expect(
    dead_code,
    reason = "shared #[path] helper module; this test binary uses only a subset of its helpers"
)]
mod auth_common;
use auth_common::{bearer, json_ct, merge, request, TestRequest};

#[path = "mock_scryfall.rs"]
mod mock_scryfall;
use mock_scryfall::{spawn_mock, MockState};

const ADMIN_TOK: &str = concat!("tok-", "seed-admin-1");
const MEM_TOK: &str = concat!("tok-", "seed-mem-1");
const KEY: &str = concat!(
    "bnd_",
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
);

const PATH: &str = "/api/admin/seed-cards";

async fn spawn_fake_node() -> SocketAddr {
    let echo = any(|req: Request| async move {
        let (parts, body) = req.into_parts();
        let body = fixture(axum::body::to_bytes(body, usize::MAX).await);
        let mut out = HeaderMap::new();
        out.insert(
            HeaderName::from_static("x-node"),
            HeaderValue::from_static("1"),
        );
        let path_and_query = given(parts.uri.path_and_query()).as_str().to_string();
        (
            StatusCode::OK,
            out,
            axum::Json(json!({
                "pq": path_and_query,
                "method": parts.method.as_str(),
                "body": String::from_utf8_lossy(&body),
            })),
        )
            .into_response()
    });
    let health =
        axum::routing::get(|| async { (StatusCode::OK, axum::Json(json!({"status": "ok"}))) });
    let r = Router::new().route("/api/health", health).fallback(echo);
    let l = fixture(tokio::net::TcpListener::bind("127.0.0.1:0").await);
    let addr = fixture(l.local_addr());
    tokio::spawn(async move { fixture(axum::serve(l, r).await) });
    addr
}

struct Fix {
    router: Router,
    mock: Arc<MockState>,
    pool: Arc<scrybox_server::db::DbPool>,
}

async fn build() -> Fix {
    let node = spawn_fake_node().await;
    let (mock_addr, mock) = spawn_mock().await;
    let dir = std::env::temp_dir().join(format!("scrybox-seed-it-{}", uuid_v4()));
    fixture(std::fs::create_dir_all(&dir));
    fixture(std::fs::write(dir.join("bindarr.db"), []));
    let cfg = Config {
        bind: fixture("127.0.0.1:0".parse()),
        node_upstream: format!("http://{node}"),
        static_dir: None,
        rust_routes: ["seed_cards".to_string()].into_iter().collect(),
        db_path: Some(dir.join("bindarr.db")),
        sidecar_url: None,
    };
    let mut st = AppState::new(cfg);
    st.scry = Arc::new(mock_scryfall::scry_for(mock_addr, 0.001));
    let pool = given(st.db.clone());
    fixture(fixture(pool.get()).execute_batch(auth_common::schema_fixture()));
    fixture(
        fixture(pool.get())
            .execute_batch(
                "INSERT INTO users (username, password_hash, role, share_token, api_key)
                 VALUES ('seedadmin','h','admin','sh-sa',NULL),
                        ('seedmem','h','member','sh-sm',NULL),
                        ('seedkey','h','admin','sh-sk','bnd_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa');
             INSERT INTO sessions (token, user_id, expires_at)
             VALUES ('tok-seed-admin-1',1,'2030-01-01 00:00:00'),
                    ('tok-seed-mem-1',2,'2030-01-01 00:00:00');
             INSERT INTO card_cache (id, set_id, name, price_normal, price_holofoil, language)
             VALUES ('mtg-a1','lea','Alpha Card',1.5,3.0,'English'),
                    ('mtg-a3','mh3','Alpha Three',2.5,NULL,'English'),
                    ('mtg-b1','brc','Kept Card',1.0,NULL,'English');
             INSERT INTO collection (card_id, quantity, condition, printing, language, purchase_price, user_id)
             VALUES ('mtg-a1',2,'Near Mint','Normal','English',1.0,1),
                    ('mtg-b1',3,'Near Mint','Normal','English',1.0,1);",
            ),
    );
    Fix {
        router: scrybox_server::app(st),
        mock,
        pool,
    }
}

fn admin() -> Vec<(&'static str, String)> {
    bearer(ADMIN_TOK)
}

async fn post(
    fix: &Fix,
    headers: Vec<(&'static str, String)>,
    body: Option<&str>,
) -> (StatusCode, HeaderMap, String) {
    request(
        &fix.router,
        TestRequest {
            peer: peer_n(11),
            method: "POST",
            uri: PATH,
            headers: &merge(&headers, &json_ct()),
            body: body.map(str::to_string),
        },
    )
    .await
}

fn peer_n(n: u64) -> SocketAddr {
    SocketAddr::from((
        std::net::Ipv4Addr::new(10, 198, (n / 250) as u8, (n % 250) as u8 + 1),
        45000,
    ))
}

/// The mock /cards/search body both set calls share: one lea + one mh3
/// printing, one holofoil-capable.
fn search_body() -> Value {
    json!({"data": [
        {"id":"a1","set":"lea","name":"Alpha Card","lang":"en",
         "prices":{"usd":"1.50","usd_foil":"3.00"}},
        {"id":"a3","set":"mh3","name":"Alpha Three","lang":"en",
         "prices":{"usd":"2.50"}}
    ], "has_more": false})
}

// ---------------------------------------------------------------------------
// Middleware order + gates
// ---------------------------------------------------------------------------

#[tokio::test]
async fn malformed_and_oversize_answer_before_auth() {
    let fix = build().await;
    let (s, _, b) = request(
        &fix.router,
        TestRequest {
            peer: peer_n(21),
            method: "POST",
            uri: PATH,
            headers: &json_ct(),
            body: Some("notjson".to_string()),
        },
    )
    .await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(b, "{\"error\":\"Internal server error\"}");
    let huge = format!("{{\"x\":\"{}\"}}", "a".repeat(1024 * 1024));
    let (s, _, b) = request(
        &fix.router,
        TestRequest {
            peer: peer_n(22),
            method: "POST",
            uri: PATH,
            headers: &json_ct(),
            body: Some(huge),
        },
    )
    .await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        b,
        "{\"error\":\"Upload too large. Try exporting/importing in smaller batches.\"}"
    );
    // The mock was never touched: both answers precede the handler AND Scryfall.
    assert_eq!(fix.mock.hits_for("GET /cards/search").len(), 0);
}

#[tokio::test]
async fn auth_and_admin_gates() {
    let fix = build().await;
    let (s, _, b) = request(
        &fix.router,
        TestRequest {
            peer: peer_n(31),
            method: "POST",
            uri: PATH,
            headers: &json_ct(),
            body: Some("{}".to_string()),
        },
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(b, "{\"error\":\"Access denied. No token provided.\"}");
    // Member session: requireAdmin twin.
    let (s, _, b) = post(&fix, bearer(MEM_TOK), Some("{}")).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(
        b,
        "{\"error\":\"Access denied. Administrator privileges required.\"}"
    );
    // API key on POST: auth's read-only leg fires before requireAdmin.
    let (s, _, b) = post(&fix, bearer(KEY), Some("{}")).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(
        b,
        "{\"error\":\"API keys are read-only. Use a login session for this request.\"}"
    );
    assert_eq!(fix.mock.hits_for("GET /cards/search").len(), 0);
}

#[tokio::test]
async fn non_post_rides_the_proxy() {
    let fix = build().await;
    let (s, h, _) = request(
        &fix.router,
        TestRequest {
            peer: peer_n(41),
            method: "GET",
            uri: PATH,
            headers: &bearer(ADMIN_TOK),
            body: None,
        },
    )
    .await;
    assert_eq!(s, StatusCode::OK); // fake node echoes 200
    assert_eq!(given(h.get("x-node").map(|v| fixture(v.to_str()))), "1");
    assert_eq!(fix.mock.hits_for("GET /cards/search").len(), 0);
}

// ---------------------------------------------------------------------------
// Success path
// ---------------------------------------------------------------------------

/// One `collection JOIN card_cache` row pulled by the shape assertions:
/// quantity, condition, printing, language, `purchase_price`, `set_id`,
/// `card_id` — named fields so the predicate helper reads declaratively
/// instead of destructuring a 7-tuple.
struct SeededRow {
    quantity: i64,
    condition: String,
    printing: String,
    language: String,
    purchase_price: f64,
    set_id: String,
    card_id: String,
}

/// The random-shape predicates every seeded row must satisfy (qty,
/// condition, language, printing, price grid, seed-set scope, holofoil
/// availability).
fn assert_seeded_row_predicates(row: &SeededRow) {
    assert!([1, 2].contains(&row.quantity), "qty {}", row.quantity);
    assert!(
        [
            "Near Mint",
            "Lightly Played",
            "Moderately Played",
            "Heavily Played"
        ]
        .contains(&row.condition.as_str()),
        "condition {}",
        row.condition
    );
    assert!(
        ["English", "Japanese"].contains(&row.language.as_str()),
        "language {}",
        row.language
    );
    assert!(
        ["Normal", "Holofoil"].contains(&row.printing.as_str()),
        "printing {}",
        row.printing
    );
    assert!(
        (0.0..=10.0).contains(&row.purchase_price),
        "price {}",
        row.purchase_price
    );
    assert!(
        (row.purchase_price * 100.0 - (row.purchase_price * 100.0).round()).abs() < 1e-6,
        "price {} cents",
        row.purchase_price
    );
    assert!(
        ["lea", "mh3"].contains(&row.set_id.as_str()),
        "set {}",
        row.set_id
    );
    // printsForCard: Holofoil only where price_holofoil > 0 (mtg-a1).
    if row.printing == "Holofoil" {
        assert_eq!(row.card_id, "mtg-a1", "holofoil on a hololess printing");
    }
}

#[tokio::test]
async fn seed_end_to_end_shape() {
    let fix = build().await;
    *shared(&fix.mock.search) = search_body();
    let (status, headers, body) = post(&fix, admin(), Some("{}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        given(headers.get("content-type").map(|v| fixture(v.to_str()))),
        "application/json; charset=utf-8"
    );
    assert!(headers.get("etag").is_some(), "res.json ETag twin");
    let payload: Value = fixture(serde_json::from_str(&body));
    assert_eq!(
        given(payload.as_object()).keys().collect::<Vec<_>>(),
        vec!["message"]
    );
    let msg = given(payload["message"].as_str());
    let seeded_total: i64 = fixture(
        msg.strip_prefix("Successfully seeded a large test collection: ")
            .and_then(|r| r.strip_suffix(" cards for admin user."))
            // INFALLIBLE: the handler's fixed message envelope; a mismatch
            // is the harness reporting a contract break — red test, no prod.
            .unwrap_or_else(|| panic!("message shape: {msg}"))
            .parse(),
    );
    // Random by design: 208 rows, qty 1|2 ⇒ 208 ≤ N ≤ 416.
    assert!((208..=416).contains(&seeded_total), "N={seeded_total}");

    let conn = fixture(fix.pool.get());
    // Pre-existing mh3/lea row removed, brc row KEPT.
    let kept: i64 = fixture(conn.query_row(
        "SELECT quantity FROM collection WHERE card_id='mtg-b1' AND user_id=1",
        [],
        |row| row.get(0),
    ));
    assert_eq!(kept, 3);
    // (The seeded rows themselves may legitimately re-use mtg-a1/mtg-a3 —
    // the total-count + kept-row checks below pin that the DELETE landed.)

    // 208 fresh rows for user 1, all in the seed sets, sum(quantity) == N.
    let mut stmt = fixture(conn.prepare(
        "SELECT c.quantity, c.condition, c.printing, c.language, c.purchase_price, cc.set_id, c.card_id
         FROM collection c JOIN card_cache cc ON cc.id = c.card_id
         WHERE c.user_id = 1",
    ));
    let rows: Vec<SeededRow> = fixture(
        fixture(stmt.query_map([], |row| {
            Ok(SeededRow {
                quantity: row.get(0)?,
                condition: row.get(1)?,
                printing: row.get(2)?,
                language: row.get(3)?,
                purchase_price: row.get(4)?,
                set_id: row.get(5)?,
                card_id: row.get(6)?,
            })
        }))
        .collect::<Result<_, _>>(),
    );
    // kept brc row + 208 seeded rows.
    assert_eq!(rows.len(), 209);
    let mut sum_qty = 0i64;
    let mut seen_printing: Vec<&str> = Vec::new();
    for row in &rows {
        if row.card_id == "mtg-b1" {
            continue; // the kept row, not part of the assertions
        }
        sum_qty += row.quantity;
        assert_seeded_row_predicates(row);
        if !seen_printing.contains(&row.printing.as_str()) {
            seen_printing.push(row.printing.as_str());
        }
    }
    assert_eq!(
        sum_qty, seeded_total,
        "message count == SUM(quantity) of the seeded rows"
    );
    // Random draws over 208 entries: both printings must show up
    // (P(all-Normal) = 2^-208; a deterministic regression would trip this).
    assert_eq!(seen_printing.len(), 2, "printing variety");
}

#[tokio::test]
async fn scryfall_429_ladder_then_failure_falls_back_to_cache() {
    let fix = build().await;
    // 429, 429, 200 — fetchFromScryfall retries ONLY on 429 (3 attempts).
    *shared(&fix.mock.search) = search_body();
    shared(&fix.mock.statuses).insert("GET /cards/search".into(), vec![429, 200]);
    *shared(&fix.mock.retry_after) = Some("0".into());
    let (s, _, _) = post(&fix, admin(), Some("{}")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(fix.mock.hits_for("GET /cards/search").len(), 3); // 1 retry, then success, then mh3 first-try

    // All-429 → both sets yield [] → card_cache fallback (fixture rows incl
    // brc → brc rows ARE in seedSetIds and get deleted).
    let fix = build().await;
    *shared(&fix.mock.search) = search_body();
    shared(&fix.mock.statuses).insert("GET /cards/search".into(), vec![429]);
    *shared(&fix.mock.retry_after) = Some("0".into());
    let (s, _, _) = post(&fix, admin(), Some("{}")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(fix.mock.hits_for("GET /cards/search").len(), 6); // 3 attempts × 2 sets
    let conn = fixture(fix.pool.get());
    // Fallback pool spans ALL sets — the pre-existing brc row (qty 3,
    // purchase_price 1.0) is deleted; seed inserts never use qty 3, so its
    // absence proves the DELETE landed even though mtg-b1 rows reappear as
    // random seed entries.
    assert_eq!(
        fixture(conn.query_row::<i64, _, _>(
            "SELECT COUNT(*) FROM collection WHERE card_id='mtg-b1' AND quantity=3 AND user_id=1",
            [],
            |r| r.get(0)
        )),
        0,
        "fallback pool spans ALL sets — the brc delete is Node-faithful"
    );
    assert_eq!(
        fixture(conn.query_row::<i64, _, _>(
            "SELECT COUNT(*) FROM collection WHERE user_id=1",
            [],
            |r| r.get(0)
        )),
        208
    );
}

#[tokio::test]
async fn empty_pool_and_empty_cache_is_502() {
    let fix = build().await;
    // Upstream answers 500 (non-429 does NOT retry) and the cache is empty.
    shared(&fix.mock.statuses).insert("GET /cards/search".into(), vec![500]);
    fixture(
        fixture(fix.pool.get()).execute_batch("DELETE FROM collection; DELETE FROM card_cache;"),
    );
    let (s, _, b) = post(&fix, admin(), Some("{}")).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY);
    assert_eq!(
        b,
        "{\"error\":\"Could not fetch seed card data from the card APIs, and local cache is empty. Try again shortly.\"}"
    );
    // Non-429 errors never loop: exactly one attempt per set.
    assert_eq!(fix.mock.hits_for("GET /cards/search").len(), 2);
}

#[tokio::test]
async fn allocation_conflict_409_rolls_everything_back() {
    let fix = build().await;
    *shared(&fix.mock.search) = search_body();
    // Checked-out deck pulls the lea row: owned 2, removing 2, locked 1 ⇒
    // 2 - 2 < 1 ⇒ ALLOCATION_CONFLICT.
    fixture(fixture(fix.pool.get()).execute_batch(
        "INSERT INTO decks (id, user_id, name, checked_out) VALUES (9, 1, 'Trip', 1);
             INSERT INTO deck_cards (deck_id, card_id, quantity) VALUES (9, 'mtg-a1', 1);",
    ));
    let (s, _, b) = post(&fix, admin(), Some("{}")).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(
        b,
        "{\"error\":\"Check in decks using these cards before replacing the seed collection.\"}"
    );
    // The BEGIN IMMEDIATE transaction rolled back: pre-state intact, no
    // seeded rows, and the DELETE never landed.
    let conn = fixture(fix.pool.get());
    assert_eq!(
        fixture(conn.query_row::<i64, _, _>(
            "SELECT COUNT(*) FROM collection WHERE user_id=1",
            [],
            |r| r.get(0)
        )),
        2
    );
    assert_eq!(
        fixture(conn.query_row::<i64, _, _>(
            "SELECT quantity FROM collection WHERE card_id='mtg-a1' AND user_id=1",
            [],
            |r| r.get(0)
        )),
        2
    );
}

#[tokio::test]
async fn body_is_ignored_but_must_parse() {
    let fix = build().await;
    *shared(&fix.mock.search) = search_body();
    // Array bodies are valid JSON (req.body unused by the handler) → 200.
    let (s, _, _) = post(&fix, admin(), Some("[1,2,3]")).await;
    assert_eq!(s, StatusCode::OK);
    // text/plain skips body-parser's typeIs (req.body undefined, unused) → 200.
    let (s, _, _) = request(
        &fix.router,
        TestRequest {
            peer: peer_n(51),
            method: "POST",
            uri: PATH,
            headers: &merge(&admin(), &[("content-type", "text/plain".into())]),
            body: Some("nonsense".to_string()),
        },
    )
    .await;
    assert_eq!(s, StatusCode::OK);
}
