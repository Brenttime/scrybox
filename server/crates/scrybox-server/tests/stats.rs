//! Ported `GET /api/stats` tests.
//!
//! The expected bodies (`expected_stats_user{1,2}.json`) are the byte-exact
//! `JSON.stringify` output of the REAL Node handler logic over the same
//! `stats_seed.sql` fixture. They were produced by an ad-hoc Node harness
//! ("stats-oracle", not checked in) that extracted the SQL template literals
//! verbatim from backend/src/routes/stats.js — the same extraction
//! `scripts/gen_stats_sql.py` performs for the Rust constants — ran them over
//! node:sqlite, and called the real utils/priceHelpers.js (applyProxyRarity,
//! resolveCardPrice, isVintageSet) and utils/deckOwnership.js. The fixture
//! pins every timestamp far in the past or the future, so the rolling 7d/30d
//! windows classify identically forever; bench/parity.mjs additionally
//! re-validates these bodies against the live Node handler every iteration.
// One-line form: the custom linter reads the attribute head line only, so
// `reason = ".."` must live on the same line as `#![expect(`.
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS: tests may unwrap)"
)]

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::PathBuf;

use axum::{
    body::Body,
    extract::Request,
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::IntoResponse,
    routing::any,
    Router,
};
use rusqlite::Connection;
use scrybox_server::app;
use scrybox_server::collection::body_etag;
use scrybox_server::AppState;
use scrybox_server::Config;
use serde_json::{json, Value};
use tower::ServiceExt;

const EXPECTED_USER1: &str = include_str!("expected_stats_user1.json");
const EXPECTED_USER2: &str = include_str!("expected_stats_user2.json");

fn seeded_stats_db(dir: &std::path::Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    let conn = Connection::open(&path).unwrap();
    // The fixture's collection triggers reference collection_snapshot (a live
    // table in the real schema); stub it like the collection/search tests.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS collection_snapshot (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL DEFAULT 0);
         INSERT OR IGNORE INTO collection_snapshot (id, revision) VALUES (1, 0);",
    )
    .unwrap();
    conn.execute_batch(include_str!("schema_fixture.sql"))
        .unwrap();
    conn.execute_batch(include_str!("stats_seed.sql")).unwrap();
    conn.execute_batch(
        "INSERT INTO collection_read_revision (id, revision) VALUES (1, 1);
         INSERT OR IGNORE INTO deck_list_revision (id, revision) VALUES (1, 0);
         INSERT OR IGNORE INTO stats_aux_revision (id, revision) VALUES (1, 0);",
    )
    .unwrap();
    path
}

/// Fake Node: echoes so proxy-path assertions can see the hop happened.
async fn spawn_fake_node() -> SocketAddr {
    let echo = any(|req: Request| async move {
        let (parts, body) = req.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        let mut out = HeaderMap::new();
        out.insert(
            HeaderName::from_static("x-node"),
            HeaderValue::from_static("1"),
        );
        (
            StatusCode::OK,
            out,
            axum::Json(json!({
                "method": parts.method.as_str(),
                "pq": parts.uri.path_and_query().unwrap().as_str(),
                "body": String::from_utf8_lossy(&body),
            })),
        )
            .into_response()
    });
    let health =
        axum::routing::get(|| async { (StatusCode::OK, axum::Json(json!({"status":"ok"}))) });
    let r = Router::new().route("/api/health", health).fallback(echo);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(l, r).await.unwrap();
    });
    addr
}

fn router_for(db_path: PathBuf, routes: &[&str], upstream: &str) -> Router {
    let cfg = Config {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        node_upstream: upstream.to_string(),
        static_dir: None,
        rust_routes: routes
            .iter()
            .map(ToString::to_string)
            .collect::<BTreeSet<_>>(),
        db_path: Some(db_path),
        sidecar_url: None,
    };
    app(AppState::new(cfg))
}

async fn request(
    r: &Router,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    for (k, v) in headers {
        req.headers_mut().insert(
            HeaderName::from_bytes(k.as_bytes()).unwrap(),
            v.parse().unwrap(),
        );
    }
    let res = r.clone().oneshot(req).await.unwrap();
    let (parts, body) = res.into_parts();
    (
        parts.status,
        parts.headers,
        axum::body::to_bytes(body, usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
}

fn auth() -> Vec<(&'static str, &'static str)> {
    vec![("authorization", "Bearer tok-stats-rich")]
}

fn auth_json() -> Vec<(&'static str, &'static str)> {
    vec![
        ("authorization", "Bearer tok-stats-rich"),
        ("content-type", "application/json"),
    ]
}

/// Request with a body (owner ruling iter 21: revision-bump semantics must be
/// exercised through the REAL write surface — native Rust routes and proxied
/// writes — not only through hand-bumped revision tables).
async fn request_body(
    r: &Router,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::from(body.unwrap_or_default().to_string()))
        .unwrap();
    for (k, v) in headers {
        req.headers_mut().insert(
            HeaderName::from_bytes(k.as_bytes()).unwrap(),
            v.parse().unwrap(),
        );
    }
    let res = r.clone().oneshot(req).await.unwrap();
    let (parts, body) = res.into_parts();
    (
        parts.status,
        parts.headers,
        axum::body::to_bytes(body, usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
}

async fn get_json(r: &Router, path: &str) -> (StatusCode, HeaderMap, Value) {
    let (s, h, b) = request(r, "GET", path, &auth()).await;
    (s, h, serde_json::from_slice(&b).unwrap())
}

/// Owner ruling (iter 12): after a write, the stats handler may serve the
/// previous body while the replacement rebuilds in the background, bounded at
/// 5 s. Freshness tests therefore poll for the fresh state instead of
/// asserting it on the very next request; the bound makes a hang impossible
/// to mistake for success.
async fn get_stats_until(r: &Router, want_cache: &str, within_ms: u64) -> (HeaderMap, Value) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(within_ms);
    loop {
        let (_, h, b) = request(r, "GET", "/api/stats", &auth()).await;
        if h["x-stats-cache"] == want_cache {
            return (h, serde_json::from_slice(&b).unwrap());
        }
        assert!(
            std::time::Instant::now() < deadline,
            "x-stats-cache never became \"{want_cache}\" within {within_ms} ms (bounded-staleness violation)"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

// --- native path: byte parity against the Node oracle ---------------------

#[tokio::test]
async fn full_body_matches_node_oracle_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for(
        seeded_stats_db(dir.path(), "parity.db"),
        &["stats"],
        &format!("http://{upstream}"),
    );

    let (s, h, body) = request(&r, "GET", "/api/stats", &auth()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        h.get(header::CONTENT_TYPE).unwrap().to_str().unwrap(),
        "application/json; charset=utf-8"
    );
    assert!(h.get("x-node").is_none(), "must not hop to Node");
    assert!(h.get("x-source").is_none(), "/stats sets no X-Source");
    assert_eq!(h.get("x-stats-cache").unwrap().to_str().unwrap(), "miss");
    // The Express default ETag over the exact Node-produced bytes.
    assert_eq!(
        h.get(header::ETAG).unwrap().to_str().unwrap(),
        body_etag(EXPECTED_USER1.trim_end().as_bytes())
    );
    assert_eq!(
        String::from_utf8(body).unwrap(),
        EXPECTED_USER1.trim_end(),
        "response body must be byte-identical to the Node handler's JSON.stringify output"
    );
}

#[tokio::test]
async fn nested_key_orders_match_node() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for(
        seeded_stats_db(dir.path(), "keys.db"),
        &["stats"],
        &format!("http://{upstream}"),
    );
    let (s, _, value) = get_json(&r, "/api/stats").await;
    assert_eq!(s, StatusCode::OK);

    let top: Vec<&String> = value.as_object().unwrap().keys().collect();
    assert_eq!(
        top,
        vec![
            "summary",
            "types",
            "colorValues",
            "rarities",
            "sets",
            "topValuable",
            "recentAdditions",
            "setProgress",
            "decks"
        ]
    );
    let summary: Vec<&String> = value["summary"].as_object().unwrap().keys().collect();
    assert_eq!(
        summary,
        vec![
            "totalCards",
            "uniqueCards",
            "totalValue",
            "estimatedCards",
            "totalSpent",
            "roi",
            "avgCardValue",
            "duplicateCopies",
            "mintRate",
            "vintageRatio",
            "change7d",
            "change30d",
            "change1y",
            "change5y"
        ]
    );
    let roi: Vec<&String> = value["summary"]["roi"]
        .as_object()
        .unwrap()
        .keys()
        .collect();
    assert_eq!(roi, vec!["abs", "pct"]);
    let c7: Vec<&String> = value["summary"]["change7d"]
        .as_object()
        .unwrap()
        .keys()
        .collect();
    assert_eq!(c7, vec!["available", "abs", "pct"]);

    assert_top_valuable_and_decks_keys(&value);
}

/// Tail of `nested_key_orders_match_node`: topValuable row keys, proxy row, decks keys.
#[expect(
    clippy::missing_assert_message,
    reason = "integration-test helper: the #[test]-scope assert allowlist does not reach helpers; the fn name identifies the twin arm"
)]
fn assert_top_valuable_and_decks_keys(value: &Value) {
    // applyProxyRarity + price_trend overwrite semantics: existing columns
    // keep their SELECT position, base_rarity appends last.
    let row: Vec<&String> = value["topValuable"][0]
        .as_object()
        .unwrap()
        .keys()
        .collect();
    let mut expect_row: Vec<&str> = vec![
        "entry_id",
        "quantity",
        "condition",
        "printing",
        "language",
        "purchase_price",
        "is_trade",
        "is_proxy",
        "card_id",
        "name",
        "printed_name",
        "rarity",
        "set_name",
        "set_id",
        "number",
        "image_url",
        "supertype",
        "subtypes",
        "types",
        "cmc",
        "color_identity",
        "price_trend",
        "price_normal",
        "price_holofoil",
        "price_estimated",
    ];
    expect_row.push("base_rarity");
    assert_eq!(row, expect_row.iter().collect::<Vec<_>>());
    // Proxy row: rarity flipped in place, base_rarity carries the original.
    let proxy = value["topValuable"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["is_proxy"] == json!(1))
        .expect("proxy row");
    assert_eq!(proxy["rarity"], json!("Proxy"));
    assert_eq!(proxy["base_rarity"], json!("Rare"));
    assert_eq!(proxy["price_trend"], json!(0), "proxy price resolves to 0");
    // resolveCardPrice picked the holofoil for the Holofoil printing.
    assert_eq!(value["topValuable"][0]["price_trend"], json!(12.34));

    let decks: Vec<&String> = value["decks"].as_object().unwrap().keys().collect();
    assert_eq!(decks, vec!["count", "built", "needCards"]);
}

#[tokio::test]
async fn empty_collection_shape_matches_node() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for(
        seeded_stats_db(dir.path(), "empty.db"),
        &["stats"],
        &format!("http://{upstream}"),
    );
    let (s, h, body) = request(
        &r,
        "GET",
        "/api/stats",
        &[("authorization", "Bearer tok-stats-empty")],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(String::from_utf8(body).unwrap(), EXPECTED_USER2.trim_end());
    assert!(h.get(header::ETAG).is_some());
    // Sanity-pin the zero/empty contract explicitly too (roi null pct etc.).
    let v: Value = serde_json::from_str(EXPECTED_USER2.trim_end()).unwrap();
    assert_eq!(v["summary"]["roi"], json!({"abs": 0, "pct": null}));
    assert_eq!(
        v["summary"]["change7d"],
        json!({"available": false, "abs": null, "pct": null})
    );
    assert_eq!(v["decks"], json!({"count": 0, "built": 0, "needCards": 0}));
    assert_eq!(v["types"], json!([]));
    assert_eq!(v["sets"], json!([]));
}

async fn dashboard_after(sql: &str) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_stats_db(dir.path(), "identity.db");
    Connection::open(&path).unwrap().execute_batch(sql).unwrap();
    let r = router_for(path, &["stats"], "http://127.0.0.1:1");
    let (status, _, stats) = get_json(&r, "/api/stats").await;
    assert_eq!(status, StatusCode::OK, "dashboard response: {stats}");
    stats
}

#[tokio::test]
async fn dashboard_counts_distinct_full_names_across_printings() {
    let stats = dashboard_after(
        "DELETE FROM collection WHERE user_id = 1;
         INSERT INTO card_cache (id, name, oracle_id, printed_name) VALUES
           ('room-a', 'Meat Locker // Drowned Diner', 'a', NULL),
           ('room-b', '  MEAT LOCKER // drowned diner ', 'b', 'Localized Room'),
           ('other', 'Meat Locker', 'c', NULL);
         INSERT INTO collection (user_id, card_id) VALUES (1, 'room-a'), (1, 'room-b'), (1, 'other');",
    )
    .await;
    let summary = &stats["summary"];
    assert_eq!(summary["totalCards"], 3, "all three copies are owned");
    assert_eq!(summary["uniqueCards"], 2, "the full split name is the key");
    assert_eq!(summary["duplicateCopies"], 1, "only the room is repeated");
}

#[tokio::test]
async fn dashboard_keeps_printing_values_and_breakdowns_for_one_name() {
    // Give the rich fixture's normal, foil and proxy rows one name, including
    // several printings in the same set. All other summary fields stay put.
    let stats = dashboard_after("UPDATE card_cache SET name = 'Meat Locker // Drowned Diner'").await;
    let mut expected: Value = serde_json::from_str(EXPECTED_USER1).unwrap();
    expected["summary"]["uniqueCards"] = json!(1);
    expected["summary"]["duplicateCopies"] = json!(16); // 17 copies, one name
    for key in [
        "summary",
        "sets",
        "setProgress",
        "rarities",
        "types",
        "colorValues",
    ] {
        assert_eq!(stats[key], expected[key], "{key} must retain every printing");
    }
}

#[tokio::test]
async fn decks_and_set_progress_math() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for(
        seeded_stats_db(dir.path(), "decks.db"),
        &["stats"],
        &format!("http://{upstream}"),
    );
    let (_, _, value) = get_json(&r, "/api/stats").await;
    // built: checked_out 1; needCards: only the deck missing non-basic copies
    // (basic-lands-only deck exempt, NULL checked_out counts as not built,
    // user 3's deck is scoped out).
    assert_eq!(
        value["decks"],
        json!({"count": 3, "built": 1, "needCards": 1})
    );
    let sp = value["setProgress"].as_array().unwrap();
    assert_eq!(sp.len(), 3, "sets with size, top-4");
    assert_eq!(sp[0]["setId"], json!("lea"));
    assert_eq!(sp[0]["percent"], json!(1), "round(3/364*100) = 1");
    assert_eq!(
        sp[1]["setId"],
        json!("2ed"),
        "percent tie broken by setId ASC"
    );
    assert_eq!(sp[2]["setId"], json!("m11"));
    // xyz has printed_total 0/total 0 → size NULL → excluded from setProgress
    // but present in the value-sorted sets list.
    let sets: Vec<&str> = value["sets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(sets, vec!["lea", "2ed", "m11", "xyz"]);
    // Change windows flipped by the far-future price point (7.5 → 9.0).
    assert_eq!(
        value["summary"]["change7d"],
        json!({"available": true, "abs": 1.5, "pct": 20})
    );
    assert_eq!(
        value["summary"]["change30d"],
        json!({"available": true, "abs": 1.5, "pct": 20})
    );
    // toFixed(1) half-away-from-zero cases land exactly (58.823529... → 58.8).
    assert_eq!(value["summary"]["mintRate"], json!(58.8));
    assert_eq!(value["summary"]["vintageRatio"], json!(58.8));
    // Integral f64 must serialize without '.0' (Node JSON.stringify does not).
    let raw = String::from_utf8(request(&r, "GET", "/api/stats", &auth()).await.2).unwrap();
    assert!(
        raw.contains("\"count\":9"),
        "integer-valued floats render as integers: {raw}"
    );
    assert!(
        !raw.contains("\"value\":32.180000000000"),
        "shortest round-trip floats"
    );
}

// --- cache behaviour (statsCache.js mirror) --------------------------------

#[tokio::test]
async fn cache_miss_hit_and_304_replay() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for(
        seeded_stats_db(dir.path(), "cache.db"),
        &["stats"],
        &format!("http://{upstream}"),
    );

    let (s1, h1, b1) = request(&r, "GET", "/api/stats", &auth()).await;
    assert_eq!(s1, StatusCode::OK);
    assert_eq!(h1["x-stats-cache"], "miss");
    let (s2, h2, b2) = request(&r, "GET", "/api/stats", &auth()).await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(h2["x-stats-cache"], "hit");
    assert_eq!(b1, b2, "cached replay is byte-stable");
    assert_eq!(h1[header::ETAG], h2[header::ETAG]);

    let etag = h2[header::ETAG].to_str().unwrap().to_string();
    let (s3, h3, b3) = request(
        &r,
        "GET",
        "/api/stats",
        &[
            ("authorization", "Bearer tok-stats-rich"),
            ("if-none-match", etag.as_str()),
        ],
    )
    .await;
    assert_eq!(s3, StatusCode::NOT_MODIFIED);
    assert!(b3.is_empty(), "304 carries no body");
    assert_eq!(h3[header::ETAG], etag.as_str());
    assert_eq!(
        h3["x-stats-cache"], "hit",
        "Node sets X-Stats-Cache before the freshness check"
    );

    // '*' also matches (Node's etag_matches).
    let (s4, _, _) = request(
        &r,
        "GET",
        "/api/stats",
        &[
            ("authorization", "Bearer tok-stats-rich"),
            ("if-none-match", "*"),
        ],
    )
    .await;
    assert_eq!(s4, StatusCode::NOT_MODIFIED);

    // A different user has their own cache slot but the same data for
    // user-independent shapes — user 2's body differs, proving per-user keys.
    let (s5, h5, _) = request(
        &r,
        "GET",
        "/api/stats",
        &[("authorization", "Bearer tok-stats-empty")],
    )
    .await;
    assert_eq!(s5, StatusCode::OK);
    assert_eq!(h5["x-stats-cache"], "miss");
}

/// `(collection_snapshot, collection_read_revision, deck_list_revision)`
/// for the seeded single-row revision tables.
fn revision_triple(db_path: &std::path::Path) -> (i64, i64, i64) {
    let snap = |t: &str| -> i64 {
        Connection::open(db_path)
            .unwrap()
            .query_row(
                &format!("SELECT revision FROM {t} WHERE id = 1"),
                [],
                |row| row.get(0),
            )
            .unwrap()
    };
    (
        snap("collection_snapshot"),
        snap("collection_read_revision"),
        snap("deck_list_revision"),
    )
}

#[tokio::test]
async fn revision_bumps_invalidate_all_three_counters() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = seeded_stats_db(dir.path(), "rev.db");
    let upstream = spawn_fake_node().await;
    let r = router_for(db_path.clone(), &["stats"], &format!("http://{upstream}"));

    let (_, h, _) = request(&r, "GET", "/api/stats", &auth()).await;
    assert_eq!(h["x-stats-cache"], "miss");
    let (_, h, _) = request(&r, "GET", "/api/stats", &auth()).await;
    assert_eq!(h["x-stats-cache"], "hit");

    for table in [
        "collection_read_revision",
        "deck_list_revision",
        "stats_aux_revision",
    ] {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(&format!(
            "UPDATE {table} SET revision = revision + 1 WHERE id = 1;"
        ))
        .unwrap();
        drop(conn);
        // The very next request must not get a fresh store hit on the old
        // key: the header still matches Node (Node had no entry at this
        // instant either). Under SWR it is served the previous body while
        // the replacement rebuilds in the background (owner ruling, iter 12).
        let (_, h, _) = request(&r, "GET", "/api/stats", &auth()).await;
        assert_eq!(h["x-stats-cache"], "miss", "{table} bump must invalidate");
        // …and the fresh body must re-cache — bounded, not instant.
        get_stats_until(&r, "hit", 2000).await;
    }

    // Owner ruling (iter 21, collection_writes port): the hand-bumps above
    // pin the INVALIDATION side; this phase pins the BUMP side — every
    // Rust-native write must bump the revision counters ON COMMIT (the db.js
    // AFTER triggers fire inside the route's write transaction, so the bump
    // lands with the data), and a native write that never commits must not
    // bump at all.
    let r2 = router_for(
        db_path.clone(),
        &["stats", "collection_writes"],
        &format!("http://{upstream}"),
    );
    let counters = || revision_triple(&db_path);

    let (_, h, _) = request(&r2, "GET", "/api/stats", &auth()).await;
    assert_eq!(h["x-stats-cache"], "miss");
    get_stats_until(&r2, "hit", 2000).await;

    revision_bumps_on_put_and_bulk(&r2, &counters).await;
}

/// Second half of `revision_bumps_invalidate_all_three_counters`: native PUT and bulk bump on commit.
async fn revision_bumps_on_put_and_bulk(r2: &Router, counters: &impl Fn() -> (i64, i64, i64)) {
    // Native PUT (row 4, c-plains): commit => each collection-driven counter
    // moves exactly one step and the stats cache drops the old key.
    let before = counters();
    let (s, _, _) = request_body(
        r2,
        "PUT",
        "/api/collection/4",
        &auth_json(),
        Some("{\"notes\":\"bump\"}"),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "native PUT must be served by Rust (group owned)"
    );
    let after = counters();
    assert_eq!(
        after.0,
        before.0 + 1,
        "collection_snapshot trigger bump on commit"
    );
    assert_eq!(
        after.1,
        before.1 + 1,
        "collection_read_revision trigger bump on commit"
    );
    assert_eq!(
        after.2,
        before.2 + 1,
        "deck_list_revision trigger bump on commit"
    );
    let (_, h, _) = request(r2, "GET", "/api/stats", &auth()).await;
    assert_eq!(
        h["x-stats-cache"], "miss",
        "native PUT must invalidate via trigger bump"
    );
    get_stats_until(r2, "hit", 2000).await;

    // Native bulk condition (row 3) — same contract through the bulk route.
    let before = counters();
    let (s, _, b) = request_body(
        r2,
        "POST",
        "/api/collection/bulk",
        &auth_json(),
        Some("{\"entry_ids\":[3],\"action\":\"condition\",\"value\":\"Heavily Played\"}"),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "bulk body was {}",
        String::from_utf8_lossy(&b)
    );
    let after = counters();
    assert_eq!(
        after.1,
        before.1 + 1,
        "bulk condition must bump collection_read_revision"
    );
    let (_, h, _) = request(r2, "GET", "/api/stats", &auth()).await;
    assert_eq!(h["x-stats-cache"], "miss", "native bulk must invalidate");
    get_stats_until(r2, "hit", 2000).await;

    revision_bumps_on_delete_not_on_rollback(r2, counters).await;
}

/// Tail of `revision_bumps_invalidate_all_three_counters`: DELETE bumps, an uncommitted write does not.
#[expect(
    clippy::missing_assert_message,
    reason = "integration-test helper: the #[test]-scope assert allowlist does not reach helpers; the fn name identifies the twin arm"
)]
async fn revision_bumps_on_delete_not_on_rollback(
    r2: &Router,
    counters: &impl Fn() -> (i64, i64, i64),
) {
    // Native DELETE (row 6, no deck refs) bumps too.
    let before = counters();
    let (s, _, _) = request(r2, "DELETE", "/api/collection/6", &auth()).await;
    assert_eq!(s, StatusCode::OK);
    let after = counters();
    assert_eq!(
        after.0,
        before.0 + 1,
        "collection_snapshot trigger bump on DELETE"
    );
    assert_eq!(
        after.1,
        before.1 + 1,
        "collection_read_revision trigger bump on DELETE"
    );
    let (_, h, _) = request(r2, "GET", "/api/stats", &auth()).await;
    assert_eq!(h["x-stats-cache"], "miss", "native DELETE must invalidate");
    get_stats_until(r2, "hit", 2000).await;

    // A native write that never commits must NOT bump (on-commit, not
    // before): the 404 path rolls its transaction back / never enters it.
    let before = counters();
    let (s, _, _) = request_body(
        r2,
        "PUT",
        "/api/collection/99999",
        &auth_json(),
        Some("{\"notes\":\"x\"}"),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(
        counters(),
        before,
        "uncommitted native write must not bump any counter"
    );
    let (_, h, _) = request(r2, "GET", "/api/stats", &auth()).await;
    assert_eq!(
        h["x-stats-cache"], "hit",
        "no bump => the cache key survives"
    );
}

#[tokio::test]
async fn price_history_write_bumps_aux_trigger_and_freshens_body() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = seeded_stats_db(dir.path(), "aux.db");
    let upstream = spawn_fake_node().await;
    let r = router_for(db_path.clone(), &["stats"], &format!("http://{upstream}"));

    let (_, _, old) = get_json(&r, "/api/stats").await;
    assert_eq!(old["summary"]["change7d"]["abs"], json!(1.5));

    // Node-side write simulation: a NEW price point for an owned card. This
    // rides through the fixture's stats_aux trigger (db.js does the same on
    // the live DB), so the cached body must be dropped AND the body must
    // reflect the new history (change7d abs re-computed).
    let conn = Connection::open(&db_path).unwrap();
    // Owner ruling (iter 21): the bump must land when the write COMMITS —
    // pin it as an exact delta (one trigger execution per statement), not
    // merely "> 0".
    let aux_before: i64 = conn
        .query_row(
            "SELECT revision FROM stats_aux_revision WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    conn.execute_batch(
        "INSERT INTO price_history (card_id, price, recorded_at) VALUES ('c-sol', 4.0, '2099-06-01 00:00:00');",
    )
    .unwrap();
    let aux_after: i64 = conn
        .query_row(
            "SELECT revision FROM stats_aux_revision WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        aux_after - aux_before,
        1,
        "one committed write bumps stats_aux_revision exactly once"
    );
    drop(conn);

    let (_, h, served) = get_json(&r, "/api/stats").await;
    assert_eq!(
        h["x-stats-cache"], "miss",
        "trigger-bumped revision invalidates"
    );
    // Owner ruling (iter 12): inside the 5 s grace the previous body may be
    // served while the replacement rebuilds in the background — and on this
    // single-threaded path it deterministically is (the miss above is what
    // starts the background build).
    assert_eq!(
        served, old,
        "within the grace the SWR path serves the last computed body"
    );

    let (_, fresh) = get_stats_until(&r, "hit", 2000).await;
    assert_ne!(
        fresh, old,
        "body must eventually reflect the new price point"
    );
    assert_eq!(
        fresh["summary"]["change7d"]["abs"],
        json!(4.5),
        "9.0→12.0 on qty 3"
    );
}

#[tokio::test]
async fn background_refresher_prebuilds_post_bump_body() {
    // Owner ruling (iter 12 note #1, implemented iter 13): the background
    // refresher may pre-build the post-write body so requests never pay the
    // blocking compute after a bump — but only while keeping the 5 s bound.
    // This pins both halves: the pre-build happens with NO request in
    // flight (computes grows while the endpoint is idle), and the result is
    // a store `hit` carrying the NEW data. The immediate post-write request
    // staying `miss` is pinned by the two bump tests above, which now run
    // with the refresher active (app() spawns it) — the debounce makes that
    // deterministic.
    let dir = tempfile::tempdir().unwrap();
    let db_path = seeded_stats_db(dir.path(), "refresher.db");
    let upstream = spawn_fake_node().await;
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        node_upstream: format!("http://{upstream}"),
        static_dir: None,
        rust_routes: ["stats".to_string()].into_iter().collect(),
        db_path: Some(db_path.clone()),
        sidecar_url: None,
    };
    let state = AppState::new(cfg);
    let cache = std::sync::Arc::clone(&state.stats_cache);
    let r = app(state);

    // Prime: the user becomes active for the refresher; store + SWR slot
    // hold the rev-A body.
    let (_, h, _) = get_json(&r, "/api/stats").await;
    assert_eq!(h["x-stats-cache"], "miss");
    let base_computes = cache.computes();
    assert_eq!(base_computes, 1);

    // Node-side write: a new price point fires the stats_aux trigger.
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "INSERT INTO price_history (card_id, price, recorded_at) VALUES ('c-sol', 4.0, '2099-06-01 00:00:00');",
    )
    .unwrap();
    drop(conn);

    // NO stats requests at all — the refresher must notice and build.
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(4000);
    while cache.computes() == base_computes {
        assert!(
            std::time::Instant::now() < deadline,
            "background refresher never computed the post-bump body (bounded-staleness violation)"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // The fresh body must already be in the store: one request, `hit`,
    // already reflecting the new price point.
    let (_, h, fresh) = get_json(&r, "/api/stats").await;
    assert_eq!(
        h["x-stats-cache"], "hit",
        "post-bump body must be pre-built, not request-computed"
    );
    assert_eq!(
        fresh["summary"]["change7d"]["abs"],
        json!(4.5),
        "9.0→12.0 on qty 3"
    );
}

/// Gate D iter-25: the /stats cold compute queues on the shared build
/// budget (same shape as the collection cache's builds). Saturate the
/// budget, start one cold /stats request, and it must sit queued until a
/// permit is released. Guards the gate itself: the pre-iter-25 unbounded
/// code answers during the sleep and fails this assertion.
#[tokio::test]
async fn cold_build_waits_for_the_build_budget() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = seeded_stats_db(dir.path(), "budget.db");
    let upstream = spawn_fake_node().await;
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        node_upstream: format!("http://{upstream}"),
        static_dir: None,
        rust_routes: ["stats".to_string()].into_iter().collect(),
        db_path: Some(db_path),
        sidecar_url: None,
    };
    let state = AppState::new(cfg);
    let cache = std::sync::Arc::clone(&state.stats_cache);
    let r = app(state);
    assert_eq!(
        cache.build_permits_available(),
        2,
        "stats build budget is 2 (collection parity)"
    );

    let p1 = cache.build_permit().await;
    let p2 = cache.build_permit().await;
    assert_eq!(cache.build_permits_available(), 0);

    let h = {
        let r = r.clone();
        tokio::spawn(async move {
            let req = Request::builder()
                .method("GET")
                .uri("/api/stats")
                .header("authorization", "Bearer tok-stats-rich")
                .body(Body::empty())
                .unwrap();
            r.oneshot(req).await.unwrap().status()
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        !h.is_finished(),
        "cold /stats build must queue while the budget is saturated"
    );
    drop((p1, p2));
    let status = tokio::time::timeout(std::time::Duration::from_secs(10), h)
        .await
        .expect("request must complete once the budget frees")
        .unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cache.computes(), 1);
}

#[tokio::test]
async fn write_bumps_user_generation() {
    // Owner ruling (iter 21, collection_writes port): EVERY authenticated
    // write bumps the writer's stats generation (statsCache.invalidateOnWrite
    // twin). Before #196 this test switched collection_writes off so the
    // writes rode the proxy. The group now always mounts, so the collection
    // writes are NATIVE; and since a native write also moves the global DB
    // revision (which alone would turn the next GET into a miss), the bump
    // is observed directly on the generation counter. Writes to a path no
    // native group owns still ride the proxy and must bump the same way.
    let dir = tempfile::tempdir().unwrap();
    let db_path = seeded_stats_db(dir.path(), "gen.db");
    let upstream = spawn_fake_node().await;
    let cfg = Config {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        node_upstream: format!("http://{upstream}"),
        static_dir: None,
        rust_routes: ["stats".to_string()].into_iter().collect::<BTreeSet<_>>(),
        db_path: Some(db_path),
        sidecar_url: None,
    };
    let st = AppState::new(cfg);
    let cache = std::sync::Arc::clone(&st.stats_cache);
    let r = app(st);

    let (_, h, _) = request(&r, "GET", "/api/stats", &auth()).await;
    assert_eq!(h["x-stats-cache"], "miss");
    let (_, h, _) = request(&r, "GET", "/api/stats", &auth()).await;
    assert_eq!(h["x-stats-cache"], "hit");

    assert_each_write_bumps_once(&r, &cache).await;

    // HEAD and unauthenticated writes must NOT bump (Node's middleware skips
    // HEAD and never reaches a user for unauth) — on the native path and on
    // the proxied one.
    let before = cache.gen_of(STATS_RICH_USER);
    let (s, _, _) = request(
        &r,
        "POST",
        "/api/collection",
        &[("authorization", "Bearer bogus")],
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (_, h, _) = request(
        &r,
        "POST",
        "/api/no-such-native-route",
        &[("authorization", "Bearer bogus")],
    )
    .await;
    assert_eq!(h["x-node"], "1");
    request(&r, "HEAD", "/api/collection", &auth()).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        cache.gen_of(STATS_RICH_USER),
        before,
        "unauth/HEAD writes never bump"
    );
    let (_, h, _) = request(&r, "GET", "/api/stats", &auth()).await;
    assert_eq!(h["x-stats-cache"], "hit", "unauth/HEAD writes never bump");
}

/// tok-stats-rich's user id.
const STATS_RICH_USER: i64 = 1;

/// Every authenticated write (native collection writes, proxied writes on an
/// unowned path) must move the writer's generation by exactly one and make
/// the next /api/stats a miss.
async fn assert_each_write_bumps_once(r: &Router, cache: &scrybox_server::stats::StatsCache) {
    for (method, path, body, native) in [
        (
            "POST",
            "/api/collection",
            Some("{\"card_id\":\"c-plains\"}"),
            true,
        ),
        (
            "PUT",
            "/api/collection/3",
            Some("{\"notes\":\"native\"}"),
            true,
        ),
        (
            "POST",
            "/api/collection/bulk",
            Some("{\"entry_ids\":[4],\"action\":\"condition\",\"value\":\"Damaged\"}"),
            true,
        ),
        ("DELETE", "/api/collection/6", None, true),
        ("PUT", "/api/no-such-native-route", Some("{}"), false),
        ("DELETE", "/api/no-such-native-route", None, false),
    ] {
        let before = cache.gen_of(STATS_RICH_USER);
        let (s, h, b) = request_body(r, method, path, &auth_json(), body).await;
        assert!(
            s.is_success(),
            "{method} {path}: {s} {}",
            String::from_utf8_lossy(&b)
        );
        assert_eq!(
            h.get("x-node").is_none(),
            native,
            "{method} {path} native={native}"
        );
        let mut after = cache.gen_of(STATS_RICH_USER);
        for _ in 0..50 {
            if after > before {
                break;
            }
            // The proxied-leg bump is fire-and-forget; give it a moment.
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            after = cache.gen_of(STATS_RICH_USER);
        }
        assert_eq!(after, before + 1, "{method} {path} must bump exactly once");
        let (_, h, _) = request(r, "GET", "/api/stats", &auth()).await;
        assert_eq!(h["x-stats-cache"], "miss", "{method} {path}");
        get_stats_until(r, "hit", 2000).await;
    }
}

// --- encoding / ETag --------------------------------------------------------

#[tokio::test]
async fn gzip_served_when_accepted_and_decompressed_matches() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for(
        seeded_stats_db(dir.path(), "gz.db"),
        &["stats"],
        &format!("http://{upstream}"),
    );
    let (s, h, body) = request(
        &r,
        "GET",
        "/api/stats",
        &[
            ("authorization", "Bearer tok-stats-rich"),
            ("accept-encoding", "gzip"),
        ],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h[header::CONTENT_ENCODING], "gzip");
    // unit-5a stack: User-Agent (COEP mw) + Origin (cors) precede the
    // compression leg (matches Node instance curl -D output).
    assert_eq!(h[header::VARY], "User-Agent, Origin, Accept-Encoding");
    // inflate and compare to the oracle bytes.
    let mut d = flate2::read::GzDecoder::new(&body[..]);
    let mut out = Vec::new();
    std::io::Read::read_to_end(&mut d, &mut out).unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), EXPECTED_USER1.trim_end());
}

// --- proxy paths (anything Node answers natively that we do not) ------------

#[tokio::test]
async fn rust_routes_without_stats_still_serves_natively() {
    // #196 removed the per-group kill switch: a `rust_routes` list that does
    // not name `stats` answers exactly like one that does, never via Node.
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for(
        seeded_stats_db(dir.path(), "off.db"),
        &["collection", "search"],
        &format!("http://{upstream}"),
    );
    let (s, h, body) = request(&r, "GET", "/api/stats", &auth()).await;
    assert_eq!(s, StatusCode::OK);
    assert!(h.get("x-node").is_none(), "must stay native");
    assert!(
        h.get("x-stats-cache").is_some(),
        "native stats cache answered"
    );
    assert_eq!(String::from_utf8(body).unwrap(), EXPECTED_USER1.trim_end());
}

#[tokio::test]
async fn post_and_head_proxies_even_authed() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for(
        seeded_stats_db(dir.path(), "post.db"),
        &["stats"],
        &format!("http://{upstream}"),
    );

    let (s, h, body) = request(&r, "POST", "/api/stats", &auth()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h["x-node"], "1", "POST is Node's business");
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["method"], "POST");
    assert_eq!(v["pq"], "/api/stats");

    let (s, h, _) = request(&r, "HEAD", "/api/stats", &auth()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        h["x-node"], "1",
        "HEAD goes to Node (Express answers it natively)"
    );
}

#[tokio::test]
async fn trailing_slash_and_subroutes_and_query_paths() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for(
        seeded_stats_db(dir.path(), "paths.db"),
        &["stats"],
        &format!("http://{upstream}"),
    );

    // Query string is ignored by Node's route → Rust answers natively.
    let (s, h, body) = request(&r, "GET", "/api/stats?ignored=1&foo=bar", &auth()).await;
    assert_eq!(s, StatusCode::OK);
    assert!(h.get("x-node").is_none());
    assert_eq!(String::from_utf8(body).unwrap(), EXPECTED_USER1.trim_end());

    // Trailing slash: Express matches it, but the Rust gate is exact — so it
    // proxies and Node's answer comes back untouched (byte-perfect by
    // construction against the same handler).
    let (s, h, body) = request(&r, "GET", "/api/stats/", &auth()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h["x-node"], "1");
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["pq"], "/api/stats/");

    // Sub-routes belong to sibling groups (stats_subs). Since #196 those
    // mount with the database whatever `rust_routes` names, so they answer
    // natively here instead of proxying.
    for p in [
        "/api/stats/history?period=30d",
        "/api/stats/networth",
        "/api/stats/top-mover",
    ] {
        let (s, h, _) = request(&r, "GET", p, &auth()).await;
        assert_eq!(s, StatusCode::OK, "{p}");
        assert!(h.get("x-node").is_none(), "{p} is native (sibling group)");
    }
    // commander-of-the-day (cards_meta) is native only in LOCAL_SCRYFALL
    // mode; in upstream mode (this fixture) it deliberately replays the
    // request to the upstream instead of modelling Node's Scryfall queue
    // (src/cards_meta/mod.rs "Sidecar legs").
    let (s, h, _) = request(&r, "GET", "/api/stats/commander-of-the-day", &auth()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h["x-node"], "1", "upstream-mode replay");
}

// --- auth contract (same bodies as auth.rs / Node middleware) ---------------

#[tokio::test]
async fn auth_failures_match_node_bodies() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for(
        seeded_stats_db(dir.path(), "auth.db"),
        &["stats"],
        &format!("http://{upstream}"),
    );

    let (s, h, body) = request(&r, "GET", "/api/stats", &[]).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(h[header::CONTENT_TYPE], "application/json; charset=utf-8");
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"error": "Access denied. No token provided."})
    );

    let (s, _, body) = request(
        &r,
        "GET",
        "/api/stats",
        &[("authorization", "Bearer bogus-token")],
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"error": "Invalid or expired session token."})
    );

    // API keys are GET-only: GET works natively...
    let (s, h, _) = request(
        &r,
        "GET",
        "/api/stats",
        &[("authorization", "Bearer tok-api-stats")],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(h.get("x-node").is_none());
    // ...POST with an API key goes to Node, whose middleware returns the
    // 403; in this harness the echo upstream stands in for it (the parity
    // bench checks the live body).
    let (s, h, v) = request(
        &r,
        "POST",
        "/api/stats",
        &[("authorization", "Bearer tok-api-stats")],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        h["x-node"], "1",
        "API-key POST proxied to Node (403 comes from Node)"
    );
    let _body_is_json: Value = serde_json::from_slice(&v).unwrap();
}

#[tokio::test]
async fn concurrent_misses_coalesce_into_one_computation() {
    // The write-mix moment: a burst of concurrent requests hits a cold cache
    // (right after an invalidation). Without single-flight every one of them
    // runs the full build_body (Node does exactly this); with it, exactly
    // ONE computation serves the whole burst. computes()==1 is the contract.
    let dir = tempfile::tempdir().unwrap();
    let db = seeded_stats_db(dir.path(), "coalesce.db");
    let upstream = spawn_fake_node().await;
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        node_upstream: format!("http://{upstream}"),
        static_dir: None,
        rust_routes: ["stats".to_string()].into_iter().collect(),
        db_path: Some(db),
        sidecar_url: None,
    };
    let state = AppState::new(cfg);
    let cache = std::sync::Arc::clone(&state.stats_cache);
    let r = app(state);

    let mut handles = Vec::new();
    for _ in 0..8 {
        let r = r.clone();
        handles.push(tokio::spawn(async move {
            let req = Request::builder()
                .method("GET")
                .uri("/api/stats")
                .header("authorization", "Bearer tok-stats-rich")
                .body(Body::empty())
                .unwrap();
            let res = r.oneshot(req).await.unwrap();
            let (parts, body) = res.into_parts();
            (
                parts.status,
                axum::body::to_bytes(body, usize::MAX)
                    .await
                    .unwrap()
                    .to_vec(),
            )
        }));
    }
    let mut hits = Vec::new();
    for h in handles {
        hits.push(h.await.unwrap());
    }
    for (s, b) in &hits {
        assert_eq!(*s, StatusCode::OK);
        assert_eq!(
            b, &hits[0].1,
            "every waiter in the burst gets the same body"
        );
    }
    assert_eq!(
        cache.computes(),
        1,
        "burst of 8 cold requests must compute the body exactly once"
    );
}

// --- REVIEW-writes L1 / concurrency-jobs L2: native writes bump the gen ----
//
// Node's `app.use('/api', statsCache.invalidateOnWrite)` (server.js:445)
// bumps req.user's generation after authenticateToken on EVERY non-GET.
// Proxied writes reproduced that via stats::on_proxied_write, but natively
// served writes never bumped: a client that wrote through Rust and read
// /api/stats back could get the stale cached body (read-your-writes race).

/// Writer becomes admin so the settings PUT reaches the handler body;
/// `app_settings` mirrors the real schema (tests/settings.rs twin).
fn promote_writer_and_mirror_app_settings(db_path: &std::path::Path) {
    let conn = Connection::open(db_path).unwrap();
    conn.execute_batch(
        "UPDATE users SET role = 'admin' WHERE id = 1;
         CREATE TABLE app_settings (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            public_base_url TEXT DEFAULT '',
            price_refresh_days INTEGER DEFAULT 1,
            scan_exclude_tokens INTEGER DEFAULT 0,
            scan_exclude_art_cards INTEGER DEFAULT 0,
            scan_exclude_jumpstart INTEGER DEFAULT 0,
            scan_exclude_promos INTEGER DEFAULT 0,
            setup_complete INTEGER DEFAULT 0,
            moxfield_decklist_interval_min INTEGER DEFAULT 60,
            moxfield_content_interval_min INTEGER DEFAULT 1
         );
         INSERT INTO app_settings (id) VALUES (1);",
    )
    .unwrap();
}

/// Poll until the store settles to a hit. A read that wrongly bumps can
/// never settle — that is the "GET must not bump" assertion in the panic.
#[expect(
    clippy::panic,
    reason = "terminal red-pin of the read-your-writes contract (RUST-STANDARDS tests policy: panicking IS the assertion)"
)]
async fn wait_hit(r: &Router, headers: &[(&'static str, &'static str)]) {
    for _ in 0..400 {
        let (_, h, _) = request(r, "GET", "/api/stats", headers).await;
        if h["x-stats-cache"].to_str().unwrap() == "hit" {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("stats cache never settled to a hit — reads must not bump the gen");
}

/// One `/api/stats` read asserting the x-stats-cache header, with the
/// scenario note surfaced on failure.
async fn expect_cache_header(r: &Router, headers: &[(&str, &str)], want: &str, note: &str) {
    let (_, h, _) = request(r, "GET", "/api/stats", headers).await;
    assert_eq!(h["x-stats-cache"].to_str().unwrap(), want, "{note}");
}

#[tokio::test]
async fn native_write_bumps_gen_so_stats_read_your_writes() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = seeded_stats_db(dir.path(), "nativewrite.db");
    promote_writer_and_mirror_app_settings(&db_path);
    let upstream = spawn_fake_node().await;
    let r = router_for(
        db_path,
        &["stats", "settings", "decks_writes", "decks_reads"],
        &format!("http://{upstream}"),
    );

    // After an invalidation the handler serves the SWR stale body ('miss')
    // and rebuilds the key in the background; wait_hit polls until the store
    // settles to a hit.
    // Warm the cache: miss then hit.
    expect_cache_header(&r, &auth(), "miss", "cold first read must miss").await;
    expect_cache_header(&r, &auth(), "hit", "second read must hit").await;

    // Native deck create — a real collection-adjacent write. (The schema's
    // deck triggers bump deck_list_revision too, so this leg is not the
    // discriminator; the settings PUT below is.)
    let (s, _, _) = request_body(
        &r,
        "POST",
        "/api/decks",
        &auth_json(),
        Some(r#"{"name":"bump probe"}"#),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::CREATED,
        "deck create must succeed for the probe"
    );
    expect_cache_header(
        &r,
        &auth(),
        "miss",
        "REVIEW-writes L1: native non-GET must invalidate the writer's stats cache",
    )
    .await;

    // A plain GET must NOT bump: the refill then replays warm.
    wait_hit(&r, &auth()).await;

    // settings PUT touches NONE of the three dataRevision counters — the gen
    // bump is the only Node-side invalidation path for this write.
    let (s, _, _) = request_body(
        &r,
        "PUT",
        "/api/settings",
        &auth_json(),
        Some(r#"{"price_refresh_days":7}"#),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    expect_cache_header(
        &r,
        &auth(),
        "miss",
        "settings PUT (no revision change) must still bump via invalidateOnWrite",
    )
    .await;
    wait_hit(&r, &auth()).await;

    gen_bump_member_403_and_unauth_write(&r).await;
}

/// Tail of `native_write_bumps_gen_so_stats_read_your_writes`: the member 403 bumps, the unauthenticated write does not.
#[expect(
    clippy::missing_assert_message,
    reason = "integration-test helper: the #[test]-scope assert allowlist does not reach helpers; the fn name identifies the twin arm"
)]
async fn gen_bump_member_403_and_unauth_write(r: &Router) {
    // Node bumps BEFORE requireAdmin: user 2 (member) gets 403 but is still
    // a write to invalidateOnWrite — their warm cache must drop.
    let u2: Vec<(&'static str, &'static str)> = vec![("authorization", "Bearer tok-stats-empty")];
    let u2j: Vec<(&'static str, &'static str)> = vec![
        ("authorization", "Bearer tok-stats-empty"),
        ("content-type", "application/json"),
    ];
    expect_cache_header(r, &u2, "miss", "user 2 cold first read must miss").await;
    expect_cache_header(r, &u2, "hit", "user 2 second read must hit").await;
    let (s403, _, _) = request_body(r, "PUT", "/api/settings", &u2j, Some("{}")).await;
    assert_eq!(s403, StatusCode::FORBIDDEN);
    expect_cache_header(
        r,
        &u2,
        "miss",
        "role-gated 403 still bumped in Node (bump runs before requireAdmin)",
    )
    .await;

    // Unauthenticated write: no req.user in Node, so nobody bumps —
    // user 1's freshly warm slot survives untouched.
    expect_cache_header(r, &auth(), "hit", "user 1 slot warm before unauth write").await;
    let (s401, _, _) = request_body(
        r,
        "PUT",
        "/api/settings",
        &[("content-type", "application/json")],
        Some("{}"),
    )
    .await;
    assert_eq!(s401, StatusCode::UNAUTHORIZED);
    expect_cache_header(r, &auth(), "hit", "unauth write (no req.user) bumps nobody").await;
}

// --- connection-starvation pins (iter-83, ALL_mixed freeze family) --------
//
// iter-78/81/82 left one frozen shape on the bench: two concurrent cold
// stats builds (each `fetch_all` holds 1 conn per leg WHILE the other legs
// wait for theirs) plus ordinary single-conn load (search-history RMW, auth,
// revision probes) collectively filled the pool's live cap -> every leg
// parked on the live Condvar holding its slot, every queued handler parked
// waiting for a slot no leg would return until its build finished ->
// all-futex_wait freeze (srv log: "stats build elapsed_ms=3857..6388" vs
// ~10 ms in isolation, then the RMW storm timing out at 000). Two fixes are
// pinned here: the pool build gate (db.rs `acquire_build_gate`, taken by
// fetch_all BEFORE any leg checkout) and the phase-1 async checkout
// (handler: get_async instead of inline get on the runtime worker).

/// Single-live-slot pool: every checkout beyond `live_max` blocks, which
/// is what pins the phase-1 probe against parking the worker.
fn single_live_pool(db_path: &std::path::Path) -> scrybox_server::db::DbPool {
    scrybox_server::db::DbPool::open_with(
        db_path,
        scrybox_server::db::PoolConfig {
            max: 1,
            cache_kb: 1024,
            mmap_kb: 0,
            live_max: 1,
        },
    )
    .unwrap()
}

fn parked_stats_config(db: PathBuf) -> Config {
    Config {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        node_upstream: "http://127.0.0.1:9".to_string(),
        static_dir: None,
        rust_routes: ["stats".to_string()].into_iter().collect(),
        db_path: Some(db),
        sidecar_url: None,
    }
}

#[test]
fn stats_phase1_probe_does_not_park_the_runtime_worker_at_the_live_cap() {
    // Mirror of iter-82's search_history pin for the /api/stats request
    // path. GREEN PIN here; the RED for this defect class was measured on
    // the live bench (iter-82 verify-stall: 266 s frozen GETs while the
    // RMW storm timed out at 000, srv-verify.log). It cannot be made
    // deterministically red in-process any more: authenticate_async's
    // blocking-pool hop (iter-82) absorbs the single-conn contention before
    // the phase-1 probe runs, and get_async's idle-pop then serves phase 1
    // without ever needing the cap — precisely the behaviour this pin
    // freezes. It asserts the two properties that were violated: the cold
    // request completes with ALL live slots held by a runtime task (the
    // handler must never park the worker), and every checkout returns.
    // Path: a current_thread runtime whose pool has its single live slot
    // held by a runtime task that only frees it when notified. The phase-1
    // revision probe pre-fix ran pool.get() INLINE on the worker (stats.rs
    // handle()) — the worker parked on the Condvar, the releasing task
    // never ran, and every route on that runtime froze (the ALL_mixed
    // 266 s GET /api/search-history hang class). Post-fix the probe and
    // auth gate both go through get_async's blocking-pool hop.
    use std::sync::{mpsc, Arc};

    let dir = tempfile::tempdir().unwrap();
    let db_path = seeded_stats_db(dir.path(), "park.db");
    let pool = Arc::new(single_live_pool(&db_path));

    let (tx, rx) = mpsc::channel::<(u16, Vec<u8>)>();
    let pool_for_rt = Arc::clone(&pool);
    let db_for_rt = db_path;

    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let mut st = AppState::new(parked_stats_config(db_for_rt));
            st.db = Some(Arc::clone(&pool_for_rt));
            let r = app(st);

            // Occupy the pool's only live slot from a runtime task, and
            // schedule the RELEASE as another runtime task: the ONLY way
            // the conn can ever come back is the worker staying free to
            // poll tasks. A handler that parks the worker on the Condvar
            // deadlocks the release with it — exactly the ALL_mixed shape.
            let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
            {
                let pool2 = Arc::clone(&pool_for_rt);
                tokio::spawn(async move {
                    let held = pool2.get().unwrap();
                    // Receiver is alive by construction; ignore the send
                    // result without a non-binding `let _`.
                    held_tx.send(()).ok();
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    drop(held);
                });
            }
            held_rx.await.unwrap();

            let req = Request::builder()
                .method("GET")
                .uri("/api/stats")
                .header("authorization", "Bearer tok-stats-rich")
                .body(Body::empty())
                .unwrap();
            let resp = r.oneshot(req).await.unwrap();
            let status = resp.status().as_u16();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec();
            // The main test thread blocks on recv_timeout with this channel's
            // receiver alive by construction; the send cannot fail before the
            // response lands, so ignore the result without a non-binding
            // `let _`.
            tx.send((status, bytes)).ok();
        });
    });

    let (status, body) = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("GET /api/stats never completed: the handler parked the runtime worker on the DbPool live cap (inline pool.get() in the phase-1 probe)");
    assert_eq!(status, 200, "body: {}", String::from_utf8_lossy(&body));
    let v: Value = serde_json::from_slice(&body).expect("stats body must be JSON");
    assert_eq!(
        v["summary"]["totalCards"].as_i64(),
        Some(17),
        "expected the seeded stats body, got {}",
        String::from_utf8_lossy(&body[..body.len().min(200)])
    );
    assert_eq!(
        pool.live_count(),
        0,
        "every checkout must be returned to the pool"
    );
}
