
use crate::harness::{auth, get, seeded_db};
use crate::mock_scryfall;
use crate::stubs::{raw_card, spawn_fake_node};
use axum::http::StatusCode;
use axum::routing::any;
use rusqlite::Connection;
use scrybox_server::app;
use scrybox_server::AppState;
use scrybox_server::Config;
use serde_json::json;
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::Arc;

/// Poll until the fire-and-forget background refresh has cacheCards-written
/// `id` into `card_cache` (100 x 50ms grace, matching the old inline loop).
async fn refresh_landed(db: &std::path::Path, id: &str) -> bool {
    for _ in 0..100 {
        let conn = Connection::open(db).unwrap();
        if conn
            .query_row(
                "SELECT last_updated FROM card_cache WHERE id = ?1",
                [id],
                |r| r.get::<_, String>(0),
            )
            .is_ok()
        {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    false
}

/// Node's queryLocal stale leg (scryfallApi.js:756): rows older than
/// `CACHE_AGE_LIMIT_MS` (3 days) are answered from cache immediately AND
/// re-fetched fire-and-forget through bulkFetchByIdentifier → cacheCards.
/// F3-TC8 drives the same contract over HTTP; this pins the internals: the
/// batch shape (identifier pick), the cache write, and that fresh rows are
/// never collected.
#[tokio::test]
async fn stale_rows_trigger_background_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let db = seeded_db(dir.path());
    {
        let conn = Connection::open(&db).unwrap(); // F3-TC8 shape: the Sol Ring printings are 4 days old; cc2 (Plains)
                                                   // is reset to CURRENT_TIMESTAMP as the never-collected control
                                                   // (the fixture stamps every row '2026-01-01', which is >3 days ago).
        conn.execute(
            "UPDATE card_cache SET last_updated = '2020-01-01T00:00:00.000Z' WHERE id IN ('cc1','cc6','cc7')",
            [],
        ).unwrap();
        conn.execute(
            "UPDATE card_cache SET last_updated = CURRENT_TIMESTAMP WHERE id = 'cc2'",
            [],
        )
        .unwrap();
    }

    let upstream = format!("http://{}", spawn_fake_node().await);
    let (scry_addr, scry) = mock_scryfall::spawn_mock().await;
    scry.collection_batches.lock().unwrap().push(json!({
        "object": "list",
        "data": [mock_scryfall::raw_card("stale1", "Sol Ring", "brc", "160", Some(3.5))],
        "not_found": []
    }));

    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        node_upstream: upstream,
        static_dir: None,
        rust_routes: ["search".to_string()].into_iter().collect::<BTreeSet<_>>(),
        db_path: Some(db.clone()),
        sidecar_url: None,
    };
    let mut st = AppState::new(cfg);
    st.stale_refresh = true;
    st.scry = Arc::new(mock_scryfall::scry_for(scry_addr, 0.0));
    let r = app(st);

    // The cached (stale) rows go out untouched, source cache, no Node hop.
    let (s, h, body) = get(&r, "/api/search?name=Sol%20Ring", &auth()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h.get("x-source").unwrap(), "cache");
    assert!(h.get("x-node").is_none());
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        body.as_array().unwrap().len(),
        3,
        "cached answer unchanged by the stale leg (cc1/cc6/cc7; cc-ja is language-filtered)"
    );

    // The background refresh lands: cacheCards wrote the mock's normalized
    // card (normalizeCard prefixes 'mtg-').
    let landed = refresh_landed(&db, "mtg-stale1").await;
    assert!(landed, "background refresh must cacheCards the stale rows");

    let hits = scry.hits_for("POST /cards/collection");
    assert_eq!(hits.len(), 1, "one batch for ≤75 stale rows");
    let sent: Value = serde_json::from_str(&hits[0].1).unwrap();
    let idents = sent["identifiers"].as_array().unwrap();
    // Identifier pick (bulkFetchByIdentifier): cc1/cc6/cc7 all carry
    // set_id+number → {set, collector_number} (lowercased), never {name}.
    assert_eq!(idents.len(), 3, "only the three stale rows are collected");
    assert!(idents
        .iter()
        .all(|i| i.get("set").is_some() && i.get("collector_number").is_some()));
    assert!(idents
        .iter()
        .any(|i| i["set"] == json!("brc") && i["collector_number"] == json!("160")));
    assert!(idents
        .iter()
        .any(|i| i["set"] == json!("lea") && i["collector_number"] == json!("1")));

    // Fresh rows are never collected: the Plains search (cc2, CURRENT_TIMESTAMP)
    // adds no new batch.
    let (s, _h, _body) = get(&r, "/api/search?name=Plains", &auth()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        scry.hits_for("POST /cards/collection").len(),
        1,
        "fresh rows trigger no refresh"
    );
}
