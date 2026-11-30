use crate::harness::{auth, get, router_for_live, seeded_db};
use crate::mock_scryfall;
use crate::stubs::spawn_fake_node;
use axum::http::StatusCode;
use rusqlite::Connection;
use serde_json::json;
use serde_json::Value;

// --- live specific/broad/fallback merge (iter 10) --------------------------
//
// runSearch's merge block (scryfallApi.js:776-881) ported natively: the
// field-filter legs after queryLocal comes back empty (scope=database) or
// is skipped (scope=internet). These are the Rust twins of the Node e2e
// cases F5-TC3 (set+number pin) and F3-TC9 (internet multilingual), plus
// mergeSearchPrices' cache/upstream price merge.

#[tokio::test]
async fn live_merge_set_number_pinned_skips_broad() {
    // F5-TC3 twin: set+number lands on the specific query; the exact hit
    // (numberPinnedIt) short-circuits the broad leg entirely, X-Total-Count
    // is the exact count (1), X-Source: scryfall, and the awaited
    // cacheCards write lands in card_cache.
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    let upstream = format!("http://{}", spawn_fake_node().await);
    let (mock, ms) = mock_scryfall::spawn_mock().await;
    *ms.search.lock().unwrap() = json!({
        "data": [mock_scryfall::raw_card("zz1-232", "Zzland", "zz1", "232", Some(2.5))],
        "total_cards": 7, "has_more": false,
    });
    let r = router_for_live(
        path.clone(),
        &["search"],
        &format!("http://{upstream}"),
        mock_scryfall::scry_for(mock, 0.0),
    );

    let (s, h, b) = get(&r, "/api/search?set=zz1&number=232", &auth()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h.get("x-node"), None);
    let body: Value = serde_json::from_slice(&b).unwrap();
    let cards = body.as_array().unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(
        cards[0]["id"],
        json!("mtg-zz1-232"),
        "normalizeCard mtg-id prefix"
    );
    assert_eq!(
        h.get("x-total-count").unwrap(),
        "1",
        "numberPinnedIt → exact count, not total_cards"
    );
    assert_eq!(h.get("x-source").unwrap(), "scryfall");
    // Only the specific query went out — the broad leg was skipped.
    let search_hits = ms.hits_for("GET /cards/search");
    assert_eq!(
        search_hits.len(),
        1,
        "broad leg skipped after number-pinned exact"
    );
    assert!(
        search_hits[0].0.contains("q=set%3Azz1%20cn%3A232"),
        "{}",
        search_hits[0].0
    );
    // cacheCards was awaited before the response: the row is queryable.
    let conn = Connection::open(&path).unwrap();
    let cached_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM card_cache WHERE id = 'mtg-zz1-232'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cached_rows, 1, "merge response awaited the cache write");
}

/// The sidecar-shaped single ja card the broad leg answers with in
/// `live_merge_internet_ja_lang_search` (F3-TC9 twin input).
fn ja_black_lotus_search_payload() -> Value {
    json!({
        "data": [{
            "id": "jp123", "oracle_id": "oj", "name": "Black Lotus",
            "printed_name": "\u{9ed2}\u{304d}\u{8472}", "lang": "ja",
            "layout": "normal", "rarity": "uncommon", "type_line": "Artifact",
            "collector_number": "1", "set": "zzj", "set_name": "Zz Japan",
            "cmc": 0, "colors": [], "color_identity": [],
        }],
        "total_cards": 1, "has_more": false,
    })
}

#[tokio::test]
async fn live_merge_internet_ja_lang_search() {
    // F3-TC9 twin: scope=internet skips queryLocal and answers from the
    // merge; a non-English lang feeds langSearch's resolve so the broad
    // query carries lang:ja + include_multilingual, and the sidecar-shaped
    // raw card comes back normalizeCard'd (language display name,
    // printed_name kept, owned_qty attached).
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    let upstream = format!("http://{}", spawn_fake_node().await);
    let (mock, ms) = mock_scryfall::spawn_mock().await;
    *ms.search.lock().unwrap() = ja_black_lotus_search_payload();
    let r = router_for_live(
        path,
        &["search"],
        &format!("http://{upstream}"),
        mock_scryfall::scry_for(mock, 0.0),
    );

    let (s, h, b) = get(
        &r,
        "/api/search?scope=internet&name=Black%20Lotus&lang=ja",
        &auth(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h.get("x-node"), None, "internet scope answers natively now");
    let body: Value = serde_json::from_slice(&b).unwrap();
    let cards = body.as_array().unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0]["id"], json!("mtg-jp123"));
    assert_eq!(
        cards[0]["language"],
        json!("Japanese"),
        "langSearch language survives"
    );
    assert_eq!(cards[0]["printed_name"], json!("\u{9ed2}\u{304d}\u{8472}"));
    assert_eq!(
        cards[0]["name"],
        json!("Black Lotus"),
        "canonical name kept"
    );
    assert_eq!(
        cards[0]["owned_qty"],
        json!(0),
        "internet rows get owned_qty too"
    );
    assert_eq!(h.get("x-source").unwrap(), "scryfall");
    assert_eq!(
        h.get("x-total-count").unwrap(),
        "1",
        "broad meta total rides through"
    );
    let search_hits = ms.hits_for("GET /cards/search");
    assert!(
        search_hits
            .iter()
            .any(|(k, _)| k.contains("lang%3Aja") && k.contains("include_multilingual=true")),
        "ja leg: {:?}",
        search_hits.iter().map(|(k, _)| k).collect::<Vec<_>>()
    );
    assert!(
        search_hits.iter().all(|(k, _)| k.contains("lang%3Aja")),
        "no English leg for a non-English lang"
    );
}

#[tokio::test]
async fn live_merge_first_word_fallback_queried() {
    // Multi-word name: broad empty → the first-word fallback query goes
    // out with the same suffix (Node's fallback leg).
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    let upstream = format!("http://{}", spawn_fake_node().await);
    let (mock, ms) = mock_scryfall::spawn_mock().await; // default search: data []
    let r = router_for_live(
        path,
        &["search"],
        &format!("http://{upstream}"),
        mock_scryfall::scry_for(mock, 0.0),
    );

    let (s, _h, b) = get(&r, "/api/search?name=Zzadamant%20Will", &auth()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&b)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        0
    );
    let asked: Vec<String> = ms
        .hits_for("GET /cards/search")
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    assert!(
        asked
            .iter()
            .any(|k| k.contains("q=Zzadamant%20Will%20unique%3Aprints")),
        "broad asked: {asked:?}"
    );
    assert!(
        asked
            .iter()
            .any(|k| k.contains("q=Zzadamant%20unique%3Aprints")),
        "fallback asked: {asked:?}"
    );
}

#[tokio::test]
async fn live_merge_internet_upstream_dead_serves_local_rows() {
    // Node's merge catch under scope=internet still answers from the
    // already-resolved queryLocal rows when it has them — here upstream
    // is scripted dead, so the cached row must come back, not a proxy hop.
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO card_cache (id, name, language, last_updated) VALUES ('zzq1', 'Zzqx Oracle', 'English', '2026-01-01 00:00:00')",
            [],
        ).unwrap();
    }
    let upstream = format!("http://{}", spawn_fake_node().await);
    let (mock, ms) = mock_scryfall::spawn_mock().await;
    ms.statuses
        .lock()
        .unwrap()
        .insert("GET /cards/search".into(), vec![500]);
    let r = router_for_live(
        path,
        &["search"],
        &format!("http://{upstream}"),
        mock_scryfall::scry_for(mock, 0.0),
    );

    let (s, h, b) = get(&r, "/api/search?scope=internet&name=Zzqx%20Oracle", &auth()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        h.get("x-node"),
        None,
        "catch answers from local rows, no proxy"
    );
    let body: Value = serde_json::from_slice(&b).unwrap();
    let cards = body.as_array().unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0]["id"], json!("zzq1"));
    assert_eq!(h.get("x-source").unwrap(), "cache");
}

#[tokio::test]
async fn live_merge_prices_from_cache_without_upstream() {
    // mergeSearchPrices twin, cached-quote branch: a sidecar-shaped raw
    // card (no prices) gets its quote copied from card_cache — zero
    // /cards/collection traffic.
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO card_cache (id, name, language, price_source, price_normal, last_updated)
             VALUES ('mtg-zprice1', 'Zprice Card', 'English', 'tcgplayer', 4.5, '2026-01-01 00:00:00')",
            [],
        ).unwrap();
    }
    let upstream = format!("http://{}", spawn_fake_node().await);
    let (mock, ms) = mock_scryfall::spawn_mock().await;
    *ms.search.lock().unwrap() = json!({
        "data": [mock_scryfall::raw_card("zprice1", "Zprice Card", "zz1", "1", None)],
        "total_cards": 1, "has_more": false,
    });
    let r = router_for_live(
        path,
        &["search"],
        &format!("http://{upstream}"),
        mock_scryfall::scry_for(mock, 0.0),
    );

    let (s, _h, b) = get(&r, "/api/search?scope=internet&name=Zprice%20Card", &auth()).await;
    assert_eq!(s, StatusCode::OK);
    let body: Value = serde_json::from_slice(&b).unwrap();
    let cards = body.as_array().unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(
        cards[0]["price_normal"],
        json!(4.5),
        "quote merged from card_cache"
    );
    assert_eq!(cards[0]["price_source"], json!("tcgplayer"));
    assert!(
        ms.hits_for("POST /cards/collection").is_empty(),
        "cached quote needs no bulk fetch"
    );
}

#[tokio::test]
async fn live_merge_prices_never_checked_fetches_upstream() {
    // mergeSearchPrices twin, never-checked branch: a price-less card with
    // no card_cache row at all pins an upstream /cards/collection fetch
    // (upstream: true — TCGplayer quotes do not exist on the sidecar) and
    // the fresh quote rides the same response.
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    let upstream = format!("http://{}", spawn_fake_node().await);
    let (mock, ms) = mock_scryfall::spawn_mock().await;
    *ms.search.lock().unwrap() = json!({
        "data": [mock_scryfall::raw_card("zprice2", "Zprice Two", "zz1", "2", None)],
        "total_cards": 1, "has_more": false,
    });
    *ms.collection_batches.lock().unwrap() = vec![json!({
        "data": [mock_scryfall::raw_card("zprice2", "Zprice Two", "zz1", "2", Some(3.25))],
        "not_found": [],
    })];
    let r = router_for_live(
        path,
        &["search"],
        &format!("http://{upstream}"),
        mock_scryfall::scry_for(mock, 0.0),
    );

    let (s, _h, b) = get(&r, "/api/search?scope=internet&name=Zprice%20Two", &auth()).await;
    assert_eq!(s, StatusCode::OK);
    let body: Value = serde_json::from_slice(&b).unwrap();
    let cards = body.as_array().unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(
        cards[0]["price_normal"],
        json!(3.25),
        "fresh upstream quote merged in"
    );
    let bulk = ms.hits_for("POST /cards/collection");
    assert_eq!(bulk.len(), 1, "never-checked card triggered the bulk fetch");
    let idents: Vec<String> = serde_json::from_str::<Value>(&bulk[0].1).unwrap()["identifiers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            format!(
                "{}:{}",
                v["set"].as_str().unwrap_or_default(),
                v["collector_number"].as_str().unwrap_or_default()
            )
        })
        .collect();
    assert!(
        idents.contains(&"zz1:2".to_string()),
        "bulk asked by set+number: {idents:?}"
    );
}
