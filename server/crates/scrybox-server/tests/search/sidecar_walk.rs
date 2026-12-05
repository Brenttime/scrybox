use crate::harness::{auth, get, seeded_db, sidecar_router, sidecar_state};
use crate::mock_scryfall;
use crate::stubs::{spawn_fake_node, spawn_fake_sidecar};
use axum::http::StatusCode;
use rusqlite::Connection;
use scrybox_server::app;
use scrybox_server::name_index::NameIndex;
use scrybox_server::name_index::OwnedCache;
use scrybox_server::AppState;
use scrybox_server::Config;
use serde_json::json;
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::Arc;

/// Node's `normalizeCard` key order (the object-literal order, with
/// `owned_qty` appended last and `finishes` omitted, as Node emits it).
fn node_card_key_order() -> Vec<&'static str> {
    vec![
        "id",
        "oracle_id",
        "scryfall_search_eligible",
        "name",
        "supertype",
        "subtypes",
        "types",
        "rarity",
        "set_id",
        "set_name",
        "number",
        "image_url",
        "price_trend",
        "price_normal",
        "price_holofoil",
        "price_etched",
        "cmc",
        "color_identity",
        "language",
        "printed_name",
        "tcgplayer_url",
        "cardmarket_url",
        "tcgplayer_product_id",
        "price_source",
        "price_currency",
        "released_at",
        "oracle_text",
        "oracle_faces",
        "owned_qty",
    ]
}

/// Zero local rows → native walk: X-Source: scryfall, X-Total-Count from the
/// broad query, and Node's normalizeCard shape (key order included) with
/// `owned_qty` appended last.
#[tokio::test]
async fn sidecar_walk_serves_zero_row_name_with_node_contract() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    let upstream = format!("http://{}", spawn_fake_node().await);
    let (sidecar, seen) = spawn_fake_sidecar().await;
    let r = sidecar_router(path, &upstream, &sidecar);

    let (s, h, b) = get(
        &r,
        "/api/search?scope=database&name=Kodama%20of%20the%20West%20Tree&page=1&limit=20",
        &auth(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h.get("x-source").unwrap(), "scryfall");
    assert_eq!(h.get("x-total-count").unwrap(), "7");
    assert_eq!(
        h.get("access-control-expose-headers").unwrap(),
        "X-Total-Count, X-Source"
    );
    let cards: Vec<Value> = serde_json::from_slice(&b).unwrap();
    assert_eq!(cards.len(), 7);
    assert_eq!(
        cards[0]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        node_card_key_order(),
        "normalized key order must match the Node object literal (finishes omitted)"
    );
    assert_eq!(cards[0]["types"], json!(["Green"]));
    assert_eq!(
        cards[0]["subtypes"],
        json!(["Legendary", "Creature", "Spirit"])
    );
    assert_eq!(cards[0]["rarity"], "Mythic");
    assert_eq!(
        cards[0]["price_normal"],
        Value::Null,
        "no prices object → all-null money"
    );
    assert_eq!(cards[0]["price_source"], Value::Null);
    assert_eq!(cards[0]["price_currency"], "USD");
    assert_eq!(cards[0]["language"], "English");
    assert_eq!(cards[0]["scryfall_search_eligible"], 1);
    assert_eq!(cards[0]["oracle_faces"], Value::Null);
    assert_eq!(cards[0]["image_url"], "https://x/normal.jpg");
    assert_eq!(cards[0]["released_at"], "2022-02-18");
    assert_eq!(cards[0]["owned_qty"], 0);
    // Only the broad query ran (it produced cards → no fallback).
    let got = seen.lock().unwrap().clone();
    assert_eq!(
        got,
        vec![(
            "Kodama of the West Tree unique:prints -is:digital".to_string(),
            1
        )]
    );
}

/// offset 200 past a 7-result broad query: empty window → the first-word
/// fallback (also empty there) → Node's `[] + X-Source: cache` WITH the
/// broad query's X-Total-Count, and no upsert side effects.
#[tokio::test]
async fn sidecar_walk_empty_returns_cache_source_with_total() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    let upstream = format!("http://{}", spawn_fake_node().await);
    let (sidecar, seen) = spawn_fake_sidecar().await;
    let r = sidecar_router(path, &upstream, &sidecar);

    let (s, h, b) = get(
        &r,
        "/api/search?scope=database&name=Kodama%20of%20the%20West%20Tree&page=3&limit=100",
        &auth(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        h.get("x-source").unwrap(),
        "cache",
        "empty merge → Node labels it cache"
    );
    assert_eq!(
        h.get("x-total-count").unwrap(),
        "7",
        "broad query's total survives"
    );
    assert_eq!(b, b"[]");
    let got = seen.lock().unwrap().clone();
    assert_eq!(
        got,
        vec![
            ("Kodama of the West Tree unique:prints -is:digital".to_string(), 2),
            ("Kodama unique:prints -is:digital".to_string(), 2),
        ],
        "offset 200 → window page 2 (skip 25) of the 175 math; fallback runs only after empty broad"
    );
}

/// Multi-page window math: offset 200, limit 100 → fetch page 2 (skip 25),
/// then page 3 while short of the limit; stable sort by printed number.
#[tokio::test]
async fn sidecar_walk_multi_page_window_math() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    let upstream = format!("http://{}", spawn_fake_node().await);
    let (sidecar, seen) = spawn_fake_sidecar().await;
    let r = sidecar_router(path, &upstream, &sidecar);

    let (s, h, b) = get(
        &r,
        "/api/search?scope=database&name=Elvish%20Mystic&page=3&limit=100",
        &auth(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h.get("x-source").unwrap(), "scryfall");
    assert_eq!(h.get("x-total-count").unwrap(), "200");
    let cards: Vec<Value> = serde_json::from_slice(&b).unwrap();
    assert_eq!(cards.len(), 100);
    let nums: Vec<i64> = cards
        .iter()
        .map(|c| c["number"].as_str().unwrap().parse().unwrap())
        .collect();
    let mut sorted = nums.clone();
    sorted.sort_unstable();
    assert_eq!(nums, sorted, "stable parseInt(number)||0 ascending sort");
    assert_eq!(
        nums.first().copied(),
        Some(101),
        "window page 2 (sidecar pages at 75) skip 25 → item 101"
    );
    let pages: Vec<i64> = seen.lock().unwrap().iter().map(|(_, p)| *p).collect();
    assert_eq!(
        pages,
        vec![2, 3],
        "175-window pagination, continues while short of limit"
    );
}

/// A sidecar 500 must not 500 or fabricate: the request proxies and Node
/// answers verbatim (its own retries/503/upsert semantics preserved).
#[tokio::test]
async fn sidecar_failure_proxies_to_node() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    let upstream = format!("http://{}", spawn_fake_node().await);
    let (sidecar, _seen) = spawn_fake_sidecar().await;
    // Walk fails (boom card) AND the iter-10 live merge fails (scripted
    // 500) — the request then keeps Node's problem, exactly like Node's
    // own catch → next(err).
    let (mock, ms) = mock_scryfall::spawn_mock().await;
    ms.statuses
        .lock()
        .unwrap()
        .insert("GET /cards/search".into(), vec![500]);
    let mut st = sidecar_state(path, &upstream, &sidecar);
    st.scry = Arc::new(mock_scryfall::scry_for(mock, 0.0));
    let r = app(st);

    let (s, h, _b) = get(
        &r,
        "/api/search?scope=database&name=boom%20card&page=1&limit=20",
        &auth(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h.get("x-node").unwrap(), "1", "must have gone through Node");
}

/// Walk failure alone must NOT sink the request: the merge leg answers
/// from the live client while the sidecar is down (iter-10 fall-through).
#[tokio::test]
async fn sidecar_failure_falls_through_to_live_merge() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    let upstream = format!("http://{}", spawn_fake_node().await);
    let (sidecar, _seen) = spawn_fake_sidecar().await;
    let (mock, ms) = mock_scryfall::spawn_mock().await;
    *ms.search.lock().unwrap() = json!({
        "data": [mock_scryfall::raw_card("zboom-a1", "Boom Card Alpha", "zz1", "1", Some(1.0))],
        "total_cards": 1, "has_more": false,
    });
    let mut st = sidecar_state(path, &upstream, &sidecar);
    st.scry = Arc::new(mock_scryfall::scry_for(mock, 0.0));
    let r = app(st);

    // Distinct name from the proxy test above: the process-wide rawPageCache
    // would otherwise serve this merged answer to that one (and vice versa).
    let (s, h, b) = get(
        &r,
        "/api/search?scope=database&name=boom%20card%20alpha&page=1&limit=20",
        &auth(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h.get("x-node"), None, "merge leg answers without Node");
    let body: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(body.as_array().unwrap().len(), 1);
    assert_eq!(
        body[0]["id"],
        json!("mtg-zboom-a1"),
        "normalizeCard mtg-id prefix"
    );
    assert_eq!(h.get("x-source").unwrap(), "scryfall");
}

/// #196 removed the per-group kill switch: a `rust_routes` that names only
/// `search` (not `search_sidecar`) no longer skips the sidecar walk. With a
/// sidecar configured the request is walked natively and Node is never asked.
#[tokio::test]
async fn sidecar_walk_not_switchable_by_rust_routes() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    let upstream = format!("http://{}", spawn_fake_node().await);
    let (sidecar, seen) = spawn_fake_sidecar().await;
    let (mock, ms) = mock_scryfall::spawn_mock().await;
    *ms.search.lock().unwrap() = json!({
        "data": [mock_scryfall::raw_card("zswitch-1", "Kodama of the West Tree", "neo", "1", Some(1.0))],
        "total_cards": 1, "has_more": false,
    });
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        node_upstream: upstream.clone(),
        static_dir: None,
        rust_routes: ["search".to_string()].into_iter().collect::<BTreeSet<_>>(),
        db_path: Some(path),
        sidecar_url: Some(sidecar.clone()),
    };
    let mut st = AppState::new(cfg);
    st.stale_refresh = false;
    st.name_index = Arc::new(NameIndex::new());
    st.owned_index = Arc::new(OwnedCache::new());
    st.scry = Arc::new(mock_scryfall::scry_for(mock, 0.0));
    let r = app(st);
    let (s, h, b) = get(
        &r,
        "/api/search?scope=database&name=Kodama%20of%20the%20West%20Tree&page=1&limit=20",
        &auth(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h.get("x-node"), None, "answered without Node");
    // The sidecar walk's answer (7 printings, x-source scryfall), not the
    // one-card mock-Scryfall merge leg the pre-#196 kill switch fell back to.
    assert_eq!(h.get("x-source").unwrap(), "scryfall");
    assert_eq!(h.get("x-total-count").unwrap(), "7");
    let body: Vec<Value> = serde_json::from_slice(&b).unwrap();
    assert_eq!(body.len(), 7);
    assert!(
        !seen.lock().unwrap().is_empty(),
        "the sidecar walk runs whatever rust_routes names"
    );
}

/// Walked entries are cached per (params, rev) like cache-path entries:
/// repeat hits must not re-page the sidecar, and a revision bump must.
#[tokio::test]
async fn sidecar_walk_entry_caches_and_invalidates_with_rev() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    let upstream = format!("http://{}", spawn_fake_node().await);
    let (sidecar, seen) = spawn_fake_sidecar().await;
    let r = sidecar_router(path.clone(), &upstream, &sidecar);
    let url = "/api/search?scope=database&name=Kodama%20of%20the%20West%20Tree&page=1&limit=20";

    let (_, _, b1) = get(&r, url, &auth()).await;
    let (_, _, b2) = get(&r, url, &auth()).await;
    assert_eq!(b1, b2);
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "second request served from cache"
    );

    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("UPDATE collection_read_revision SET revision = revision + 1 WHERE id = 1;")
        .unwrap();
    drop(conn);
    let (_, _, b3) = get(&r, url, &auth()).await;
    assert_eq!(b3, b1, "same body after rebuild");
    assert_eq!(seen.lock().unwrap().len(), 2, "rev bump forced a re-walk");
}
