//! Coverage-gap route tests for the collection read/write groups and
//! search-history (overnight test lane t-coll). Everything here drives the
//! PUBLIC HTTP routes only (no private helpers), so the tests survive
//! internal refactors (e.g. the collq params rework, #197).
//!
//! Gaps closed (none of these had a test before):
//! - POST /api/collection/bulk: cross-user isolation for the delete /
//!   trade / untrade / condition / printing actions with a MIXED id list
//!   (own + another user's entry), plus the 401 / API-key 403 gates.
//! - GET /api/collection/cardlist: per-user isolation, quantity-0 rows
//!   skipped, `If-None-Match` 304 replay, stale tag answers 200, API-key
//!   read allowed.
//! - POST /api/collection/bulk-add: exactly 250 ids is accepted (only 251
//!   was pinned).
//! - Write -> read coherence on ONE app instance: PUT / DELETE / bulk /
//!   POST add through the routes are visible on the next GET
//!   /api/collection (the cached body + `ETag` must not be served stale).
//! - GET/POST/DELETE /api/search-history: cross-user isolation.
//!
//! The warm collq (`/api/search?scope=collection&q=`) cross-user replay
//! test lives with its harness in `tests/search/collq_cross_user.rs`.
#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy; clippy allow-*-in-tests does not reach helpers)"
)]

use std::{collections::BTreeSet, path::PathBuf};

use axum::{
    body::Body,
    extract::Request,
    http::{header, HeaderMap, Method, StatusCode},
    Router,
};
use rusqlite::Connection;
use serde_json::{json, Value};
use tower::ServiceExt;

use scrybox_server::{app, AppState, Config};

const SCHEMA_FIXTURE: &str = include_str!("schema_fixture.sql");
const NO_TOKEN: &str = "Access denied. No token provided.";
const READ_ONLY_KEY: &str = "API keys are read-only. Use a login session for this request.";

/// Seed: users 1 (admin), 2, 3 (empty); sessions tok-session (1),
/// tok-other (2), tok-empty (3); API key tok-api on user 1. Same shape as
/// `tests/collection_writes.rs` so the production revision triggers apply.
fn seeded_db(dir: &std::path::Path) -> PathBuf {
    let path = dir.join("bindarr.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS collection_snapshot (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE IF NOT EXISTS deck_list_revision (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL DEFAULT 0);
         INSERT OR IGNORE INTO collection_snapshot (id, revision) VALUES (1, 0);
         INSERT OR IGNORE INTO deck_list_revision (id, revision) VALUES (1, 0);",
    )
    .unwrap();
    conn.execute_batch(SCHEMA_FIXTURE).unwrap();
    // The fixture's triggers only UPDATE this row; GET /api/collection keys
    // its cache on it, so it must exist (tests/collection.rs does the same).
    conn.execute_batch(
        "INSERT OR IGNORE INTO collection_read_revision (id, revision) VALUES (1, 0);",
    )
    .unwrap();
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS search_history (
            user_id INTEGER PRIMARY KEY,
            data BLOB NOT NULL,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );
        INSERT INTO users (id, username, password_hash, role, share_token)
          VALUES (1, 'admin', 'x', 'admin', 'share-admin'),
                 (2, 'brenttime', 'x', 'member', 'share-brenttime'),
                 (3, 'empty', 'x', 'member', 'share-empty');
        UPDATE users SET api_key = 'tok-api' WHERE id = 1;
        INSERT INTO sessions (token, user_id, expires_at)
          VALUES ('tok-session', 1, '2999-01-01'),
                 ('tok-other', 2, '2999-01-01'),
                 ('tok-empty', 3, '2999-01-01');

        INSERT INTO card_cache (id, name, supertype, subtypes, set_id, number, price_trend)
          VALUES ('c1', 'Lightning Bolt', 'Instant', '[\"Instant\"]', 'JUD', '124', 45.0),
                 ('c2', 'Counterspell', 'Instant', '[\"Instant\"]', 'M10', '42', 4.0),
                 ('c3', 'Ancestral Recall', 'Instant', '[\"Instant\"]', NULL, NULL, 1.0),
                 ('c4', 'Plains', 'Land', '[\"Basic\",\"Land\"]', 'JUD', '1', 0.25);

        INSERT INTO collection
          (id, card_id, user_id, quantity, condition, printing, language, purchase_price, favorite, is_trade, added_at, notes, is_proxy)
          VALUES
            (101, 'c1', 1, 4, 'Near Mint', 'Normal', 'English', NULL, 0, 0, '2026-01-04 00:00:00', '', 0),
            (102, 'c2', 1, 1, 'Near Mint', 'Normal', 'English', NULL, 0, 0, '2026-01-03 00:00:00', '', 0),
            (103, 'c3', 1, 1, 'Near Mint', 'Normal', 'English', NULL, 0, 0, '2026-01-02 00:00:00', '', 0),
            (104, 'c4', 1, 1, 'Near Mint', 'Normal', 'English', NULL, 0, 0, '2026-01-01 00:00:00', '', 0),
            (201, 'c2', 2, 1, 'Near Mint', 'Normal', 'English', NULL, 0, 0, '2026-01-01 00:00:00', '', 0);
        ",
    )
    .unwrap();
    path
}

fn router(db: PathBuf, routes: &[&str]) -> Router {
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        node_upstream: "http://127.0.0.1:1".to_string(),
        static_dir: None,
        rust_routes: routes
            .iter()
            .map(ToString::to_string)
            .collect::<BTreeSet<_>>(),
        db_path: Some(db),
        sidecar_url: None,
    };
    app(AppState::new(cfg))
}

fn db() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    (dir, path)
}

async fn send(
    r: &Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut rb = Request::builder().method(method).uri(path);
    for &(k, v) in headers {
        rb = rb.header(k, v);
    }
    let req = match body {
        Some(b) => rb
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(b.to_string()))
            .unwrap(),
        None => rb.body(Body::empty()).unwrap(),
    };
    let res = r.clone().oneshot(req).await.unwrap();
    let (parts, body) = res.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (parts.status, parts.headers, bytes)
}

fn bearer(token: &str) -> (&'static str, String) {
    ("authorization", format!("Bearer {token}"))
}

async fn call(
    r: &Router,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let auth = token.map(bearer);
    let headers: Vec<(&str, &str)> = auth.iter().map(|(k, v)| (*k, v.as_str())).collect();
    send(r, method, path, &headers, body).await
}

async fn call_json(
    r: &Router,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    let (status, headers, bytes) = call(r, method, path, token, body).await;
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|e| panic!("json {path}: {e}: {}", String::from_utf8_lossy(&bytes)));
    (status, headers, value)
}

fn open(db: &PathBuf) -> Connection {
    Connection::open(db).unwrap()
}

fn scalar(db: &PathBuf, sql: &str) -> i64 {
    open(db).query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap()
}

fn text(db: &PathBuf, sql: &str) -> String {
    open(db)
        .query_row(sql, [], |r| r.get::<_, String>(0))
        .unwrap()
}

/// Snapshot of user 2's only row, to prove a user-1 request left it alone.
fn other_row(db: &PathBuf) -> (i64, i64, String, String) {
    open(db)
        .query_row(
            "SELECT quantity, is_trade, condition, printing FROM collection WHERE id = 201",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
}

// ---------------------------------------------------------------------------
// POST /api/collection/bulk
// ---------------------------------------------------------------------------

#[tokio::test]
async fn bulk_actions_with_mixed_ids_touch_only_own_entries() {
    let (_d, db) = db();
    let r = router(db.clone(), &["collection_writes"]);
    let untouched = other_row(&db);
    assert_eq!(untouched, (1, 0, "Near Mint".into(), "Normal".into()));

    // (body, expected response, expected "is_trade/condition/printing" of
    // the caller's row 102 right after that action).
    for (body, expected, own_after) in [
        (
            r#"{"entry_ids":[102,201],"action":"trade"}"#,
            json!({ "message": "Updated 1 card(s)", "affected": 1 }),
            "1/Near Mint/Normal",
        ),
        (
            r#"{"entry_ids":[201,102],"action":"untrade"}"#,
            json!({ "message": "Updated 1 card(s)", "affected": 1 }),
            "0/Near Mint/Normal",
        ),
        (
            r#"{"entry_ids":[102,201],"action":"condition","value":"Damaged"}"#,
            json!({ "message": "Set condition on 1 card(s)", "affected": 1 }),
            "0/Damaged/Normal",
        ),
        (
            r#"{"entry_ids":[102,201],"action":"printing","value":"Holofoil"}"#,
            json!({ "message": "Set printing on 1 card(s)", "affected": 1 }),
            "0/Damaged/Holofoil",
        ),
    ] {
        let (s, _h, v) = call_json(
            &r,
            Method::POST,
            "/api/collection/bulk",
            Some("tok-session"),
            Some(body),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{body}");
        assert_eq!(v, expected, "{body}");
        assert_eq!(other_row(&db), untouched, "user 2's row changed by {body}");
        assert_eq!(
            text(
                &db,
                "SELECT is_trade || '/' || condition || '/' || printing FROM collection WHERE id = 102"
            ),
            own_after,
            "caller's row after {body}"
        );
    }

    // Only another user's id: nothing to touch.
    let (s, _h, v) = call_json(
        &r,
        Method::POST,
        "/api/collection/bulk",
        Some("tok-session"),
        Some(r#"{"entry_ids":[201],"action":"trade"}"#),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["affected"], 0);
    assert_eq!(other_row(&db), untouched);

    // Delete with a mixed list removes only the caller's row.
    let (s, _h, v) = call_json(
        &r,
        Method::POST,
        "/api/collection/bulk",
        Some("tok-session"),
        Some(r#"{"entry_ids":[102,201],"action":"delete"}"#),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v, json!({ "message": "Deleted 1 card(s)", "affected": 1 }));
    assert_eq!(
        scalar(&db, "SELECT COUNT(*) FROM collection WHERE id = 102"),
        0
    );
    assert_eq!(other_row(&db), untouched);
}

#[tokio::test]
async fn bulk_requires_session_not_api_key() {
    let (_d, db) = db();
    let r = router(db.clone(), &["collection_writes"]);
    let body = r#"{"entry_ids":[101],"action":"delete"}"#;

    let (s, _h, v) = call_json(&r, Method::POST, "/api/collection/bulk", None, Some(body)).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(v["error"], NO_TOKEN);

    let (s, _h, v) = call_json(
        &r,
        Method::POST,
        "/api/collection/bulk",
        Some("tok-api"),
        Some(body),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(v["error"], READ_ONLY_KEY);

    let (s, _h, v) = call_json(
        &r,
        Method::POST,
        "/api/collection/bulk",
        Some("bogus-token"),
        Some(body),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "{v}");

    assert_eq!(
        scalar(&db, "SELECT COUNT(*) FROM collection WHERE id = 101"),
        1,
        "rejected requests must not delete"
    );
}

// ---------------------------------------------------------------------------
// GET /api/collection/cardlist
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cardlist_is_per_user_and_skips_zero_quantity_rows() {
    let (_d, db) = db();
    open(&db)
        .execute_batch(
            "INSERT INTO collection (id, card_id, user_id, quantity, added_at)
               VALUES (202, 'c1', 2, 0, '2026-02-01 00:00:00');",
        )
        .unwrap();
    let r = router(db, &["collection_writes"]);
    let (s, h, b) = call(
        &r,
        Method::GET,
        "/api/collection/cardlist",
        Some("tok-other"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h[header::CONTENT_TYPE], "text/plain; charset=utf-8");
    // Only user 2's Counterspell: none of user 1's four rows, and the
    // quantity-0 Lightning Bolt row is not listed.
    assert_eq!(String::from_utf8(b).unwrap(), "1 Counterspell");
}

#[tokio::test]
async fn cardlist_if_none_match_replays_304_and_stale_tag_gets_200() {
    let (_d, db) = db();
    let r = router(db, &["collection_writes"]);
    let (s, h, full) = call(
        &r,
        Method::GET,
        "/api/collection/cardlist",
        Some("tok-session"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let tag = h[header::ETAG].to_str().unwrap().to_string();
    let auth = bearer("tok-session");

    let (s, h, b) = send(
        &r,
        Method::GET,
        "/api/collection/cardlist",
        &[(auth.0, auth.1.as_str()), ("if-none-match", tag.as_str())],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_MODIFIED);
    assert!(b.is_empty(), "304 must carry no body");
    assert_eq!(h[header::ETAG].to_str().unwrap(), tag, "304 keeps the ETag");
    assert!(
        h.get(header::CONTENT_TYPE).is_none(),
        "304 strips Content-Type"
    );

    // The detailed style is a different body, so the plain tag must not match.
    let (s, h, _b) = send(
        &r,
        Method::GET,
        "/api/collection/cardlist?style=detailed",
        &[(auth.0, auth.1.as_str()), ("if-none-match", tag.as_str())],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_ne!(h[header::ETAG].to_str().unwrap(), tag);

    // After a write through the public route the old tag is stale: full 200.
    let (s, _h, _v) = call_json(
        &r,
        Method::DELETE,
        "/api/collection/102",
        Some("tok-session"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, h, b) = send(
        &r,
        Method::GET,
        "/api/collection/cardlist",
        &[(auth.0, auth.1.as_str()), ("if-none-match", tag.as_str())],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_ne!(h[header::ETAG].to_str().unwrap(), tag);
    assert_ne!(b, full);
    assert_eq!(
        String::from_utf8(b).unwrap(),
        "4 Lightning Bolt\n1 Ancestral Recall\n1 Plains"
    );
}

#[tokio::test]
async fn cardlist_is_readable_with_an_api_key() {
    let (_d, db) = db();
    let r = router(db, &["collection_writes"]);
    let (s, _h, b) = call(
        &r,
        Method::GET,
        "/api/collection/cardlist",
        Some("tok-api"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        String::from_utf8(b).unwrap(),
        "4 Lightning Bolt\n1 Counterspell\n1 Ancestral Recall\n1 Plains"
    );
}

// ---------------------------------------------------------------------------
// POST /api/collection/bulk-add
// ---------------------------------------------------------------------------

#[tokio::test]
async fn bulk_add_accepts_exactly_250_ids() {
    let (_d, db) = db();
    let r = router(db.clone(), &["collection_writes", "collection_adds"]);
    let body = json!({ "card_ids": vec!["c2"; 250] }).to_string();
    let (s, _h, v) = call_json(
        &r,
        Method::POST,
        "/api/collection/bulk-add",
        Some("tok-empty"),
        Some(&body),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["added"], 250);
    assert_eq!(v["message"], "Added 250 cards to collection.");
    assert_eq!(v["failed"].as_array().unwrap().len(), 0);
    assert_eq!(v["entries"].as_array().unwrap().len(), 250);
    assert_eq!(
        scalar(&db, "SELECT COUNT(*) FROM collection WHERE user_id = 3"),
        250
    );
}

// ---------------------------------------------------------------------------
// Write -> read coherence on one app instance
// ---------------------------------------------------------------------------

/// GET /api/collection?limit=100 for user 1: (etag, entry ids, rows).
async fn read_collection(r: &Router) -> (String, Vec<i64>, Vec<Value>) {
    let (s, h, v) = call_json(
        r,
        Method::GET,
        "/api/collection?limit=100",
        Some("tok-session"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "collection read failed: {v}");
    let etag = h[header::ETAG].to_str().unwrap().to_string();
    let rows = v.as_array().unwrap().clone();
    let ids = rows
        .iter()
        .map(|r| r["entry_id"].as_i64().unwrap())
        .collect();
    (etag, ids, rows)
}

/// Conditional GET with the pre-write tag: must NOT 304 after a write, and
/// its OWN body/ETag (not a later re-read) is what the caller asserts on.
async fn read_after_write(r: &Router, tag: &str) -> (String, Vec<i64>, Vec<Value>) {
    let auth = bearer("tok-session");
    let (status, headers, bytes) = send(
        r,
        Method::GET,
        "/api/collection?limit=100",
        &[(auth.0, auth.1.as_str()), ("if-none-match", tag)],
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "stale ETag {tag} replayed a 304 after a write"
    );
    let etag = headers[header::ETAG].to_str().unwrap().to_string();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let rows = body.as_array().unwrap().clone();
    let ids = rows
        .iter()
        .map(|r| r["entry_id"].as_i64().unwrap())
        .collect();
    (etag, ids, rows)
}

/// Another user's write does not change user 1's body.
async fn other_user_write_leaves_rows(r: &Router, rows4: &[Value]) {
    let (s, _h, v) = call_json(
        r,
        Method::POST,
        "/api/collection/bulk",
        Some("tok-other"),
        Some(r#"{"entry_ids":[201],"action":"trade"}"#),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "user 2 bulk trade failed: {v}");
    assert_eq!(v["affected"], 1, "user 2's own write must happen");
    // The revision is global, so the ETag may move; user 1's rows must not.
    let (_tag5, _ids5, rows5) = read_collection(r).await;
    assert_eq!(rows5, rows4, "user 2's write changed user 1's rows");
}

#[tokio::test]
async fn route_writes_are_visible_on_the_next_collection_read() {
    let (_d, db) = db();
    let r = router(
        db.clone(),
        &["collection", "collection_writes", "collection_adds"],
    );
    let (tag0, ids0, _) = read_collection(&r).await;
    assert_eq!(ids0, vec![101, 102, 103, 104]);
    // Warm cache: same tag replays 304 before any write.
    let auth = bearer("tok-session");
    let (s, _h, _b) = send(
        &r,
        Method::GET,
        "/api/collection?limit=100",
        &[(auth.0, auth.1.as_str()), ("if-none-match", tag0.as_str())],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_MODIFIED);

    // PUT flips trade + notes.
    let (s, _h, _v) = call_json(
        &r,
        Method::PUT,
        "/api/collection/102",
        Some("tok-session"),
        Some(r#"{"is_trade":true,"notes":"for trade"}"#),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (tag1, _, rows) = read_after_write(&r, &tag0).await;
    assert_ne!(tag1, tag0);
    let row = rows.iter().find(|r| r["entry_id"] == 102).unwrap();
    assert_eq!(row["is_trade"], 1);
    assert_eq!(row["notes"], "for trade");

    // DELETE removes the row from the next read.
    let (s, _h, _v) = call_json(
        &r,
        Method::DELETE,
        "/api/collection/103",
        Some("tok-session"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (tag2, ids2, _) = read_after_write(&r, &tag1).await;
    assert_ne!(tag2, tag1);
    assert_eq!(ids2, vec![101, 102, 104]);

    // Bulk condition shows up.
    let (s, _h, _v) = call_json(
        &r,
        Method::POST,
        "/api/collection/bulk",
        Some("tok-session"),
        Some(r#"{"entry_ids":[104],"action":"condition","value":"Damaged"}"#),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (tag3, _, rows) = read_after_write(&r, &tag2).await;
    assert_ne!(tag3, tag2);
    let row = rows.iter().find(|r| r["entry_id"] == 104).unwrap();
    assert_eq!(row["condition"], "Damaged");

    // POST add appends a new row.
    let (s, _h, v) = call_json(
        &r,
        Method::POST,
        "/api/collection",
        Some("tok-session"),
        Some(r#"{"card_id":"c3"}"#),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let new_id = v["id"].as_i64().unwrap();
    let (tag4, mut ids4, rows4) = read_after_write(&r, &tag3).await;
    assert_ne!(tag4, tag3);
    ids4.sort_unstable();
    let mut want = vec![101, 102, 104, new_id];
    want.sort_unstable();
    assert_eq!(ids4, want);
    let added = rows4.iter().find(|r| r["entry_id"] == new_id).unwrap();
    assert_eq!(added["card_id"], "c3");

    other_user_write_leaves_rows(&r, &rows4).await;
}

// ---------------------------------------------------------------------------
// /api/search-history cross-user isolation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn search_history_is_isolated_per_user() {
    let (_d, db) = db();
    let r = router(db.clone(), &["search_history"]);
    let (s, _h, v) = call_json(
        &r,
        Method::POST,
        "/api/search-history",
        Some("tok-session"),
        Some(r#"{"q":"t:dragon"}"#),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v.as_array().unwrap().len(), 1);
    assert_eq!(v[0]["q"], "t:dragon");

    // User 3 sees nothing of user 1's history.
    let (s, _h, v) = call_json(
        &r,
        Method::GET,
        "/api/search-history",
        Some("tok-empty"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v, json!([]));

    // User 3 writes its own entry; user 1's list is unchanged.
    let (s, _h, v) = call_json(
        &r,
        Method::POST,
        "/api/search-history",
        Some("tok-empty"),
        Some(r#"{"q":"c:blue"}"#),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v.as_array().unwrap().len(), 1);
    assert_eq!(v[0]["q"], "c:blue");

    // User 3 clearing (DELETE {}) and deleting user 1's query by name
    // leaves user 1's history intact.
    let (s, _h, _v) = call_json(
        &r,
        Method::DELETE,
        "/api/search-history",
        Some("tok-empty"),
        Some(r#"{"q":"t:dragon"}"#),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _h, v) = call_json(
        &r,
        Method::DELETE,
        "/api/search-history",
        Some("tok-empty"),
        Some("{}"),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v, json!([]));

    let (s, _h, v) = call_json(
        &r,
        Method::GET,
        "/api/search-history",
        Some("tok-session"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let qs: Vec<&str> = v
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["q"].as_str().unwrap())
        .collect();
    assert_eq!(qs, vec!["t:dragon"]);
    assert_eq!(
        scalar(&db, "SELECT COUNT(*) FROM search_history WHERE user_id = 1"),
        1
    );
}
