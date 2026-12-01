use crate::harness::{auth, card_keys, get, get_json, router_for, router_for_live, seeded_db};
use crate::mock_scryfall;
use crate::stubs::spawn_fake_node;
use axum::http::header;
use axum::http::StatusCode;
use rusqlite::Connection;
use serde_json::json;
use serde_json::Value;

#[tokio::test]
async fn db_name_search_shape_and_headers() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for(
        seeded_db(dir.path()),
        &["search"],
        &format!("http://{upstream}"),
    );

    let (s, h, body) = get_json(&r, "/api/search?scope=database&name=Sol%20Ring").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        h.get(header::CONTENT_TYPE).unwrap().to_str().unwrap(),
        "application/json; charset=utf-8"
    );
    assert_eq!(h.get("x-source").unwrap().to_str().unwrap(), "cache");
    assert_eq!(
        h.get("access-control-expose-headers")
            .unwrap()
            .to_str()
            .unwrap(),
        "X-Total-Count, X-Source"
    );
    assert!(h.get("x-node").is_none(), "must not hop to Node");
    assert!(h.get(header::ETAG).is_some());
    assert!(
        h.get("x-total-count").is_none(),
        "field-filter path never sets meta.total"
    );

    // Bare JSON array, not {cards,total,source}.
    let cards = body.as_array().expect("body is an array");
    assert_eq!(
        cards.len(),
        3,
        "cc1, cc6, cc7 (LIKE is ASCII-case-insensitive)"
    );
    // Column order from SELECT *, arrays parsed in place, owned_qty appended.
    let keys: Vec<&String> = cards[0].as_object().unwrap().keys().collect();
    assert_eq!(keys, card_keys());
    assert_eq!(cards[0]["id"], json!("cc1"));
    assert_eq!(cards[0]["subtypes"], json!(["Artifact"]));
    assert_eq!(cards[0]["types"], json!([]));
    // Owned by user 1: 2 (cc1) + 1 (cc6) + 1 (cc7 'SOL RING ' — LOWER(TRIM) key).
    for c in cards {
        assert_eq!(
            c["owned_qty"],
            json!(4),
            "owned count across printings for {}",
            c["name"]
        );
    }
}

#[tokio::test]
async fn number_and_json_float_formatting() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for(
        seeded_db(dir.path()),
        &["search"],
        &format!("http://{upstream}"),
    );

    let (s, _, raw) = get(
        &r,
        "/api/search?name=Sol%20Ring&number=%23160%2Fbrc",
        &auth(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let text = String::from_utf8(raw).unwrap();
    let body: Value = serde_json::from_str(&text).unwrap();
    let cards = body.as_array().unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0]["id"], json!("cc1"));
    // JS JSON.stringify: integral REAL prints without a fraction; 4.01 stays.
    assert!(
        text.contains("\"cmc\":1"),
        "cmc integral REAL must print as 1: {text}"
    );
    assert!(text.contains("\"price_trend\":4.01"));
    assert!(text.contains("\"price_holofoil\":null"));
}

#[tokio::test]
async fn set_and_lang_and_pagination() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for(
        seeded_db(dir.path()),
        &["search"],
        &format!("http://{upstream}"),
    );

    // set=lea narrows to cc6.
    let (_, _, body) = get_json(&r, "/api/search?name=Sol%20Ring&set=lea").await;
    assert_eq!(body.as_array().unwrap().len(), 1);
    assert_eq!(body[0]["id"], json!("cc6"));

    // lang by display name and by code resolve to the same filter.
    for q in ["lang=Japanese", "lang=ja", "lang=JAPANESE"] {
        let (_, _, body) = get_json(
            &r,
            &format!("/api/search?name=%E3%82%BD%E3%83%BC%E3%83%AB&{q}"),
        )
        .await;
        let cards = body.as_array().unwrap();
        assert_eq!(cards.len(), 1, "{q}");
        assert_eq!(cards[0]["id"], json!("cc-ja"));
    }
    // Unknown lang falls back to English rows.
    let (_, _, body) = get_json(&r, "/api/search?name=Sol%20Ring&lang=xx").await;
    assert_eq!(body.as_array().unwrap().len(), 3);

    // page/limit window the ordered result set.
    let (_, _, p1) = get_json(&r, "/api/search?name=Sol%20Ring&limit=2&page=1").await;
    let (_, _, p2) = get_json(&r, "/api/search?name=Sol%20Ring&limit=2&page=2").await;
    let p1 = p1.as_array().unwrap();
    let p2 = p2.as_array().unwrap();
    assert_eq!(p1.len(), 2);
    assert_eq!(p2.len(), 1);
    assert_eq!(p1[0]["id"], json!("cc1"));
    assert_eq!(p2[0]["id"], json!("cc7"));

    // A blank q is trimmed to '' by Node and behaves as absent — native.
    let (s, h, _) = get(&r, "/api/search?name=Sol%20Ring&q=%20", &auth()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h.get("x-source").unwrap().to_str().unwrap(), "cache");
    assert!(h.get("x-node").is_none());
}

#[tokio::test]
async fn etag_is_express_body_tag_and_replays_304() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for(
        seeded_db(dir.path()),
        &["search"],
        &format!("http://{upstream}"),
    );

    let (_, h, body) = get(&r, "/api/search?name=Sol%20Ring", &auth()).await;
    let tag = h.get(header::ETAG).unwrap().to_str().unwrap().to_string();
    let etag = scrybox_server::collection::body_etag(&body);
    assert_eq!(tag, etag, "route tag must be the Express default body tag");

    let (s, h, b) = get(
        &r,
        "/api/search?name=Sol%20Ring",
        &[
            ("authorization", "Bearer tok-session"),
            ("if-none-match", tag.as_str()),
        ],
    )
    .await;
    assert_eq!(s, StatusCode::NOT_MODIFIED);
    assert_eq!(b.len(), 0, "304 replay must carry an empty body");
    assert_eq!(h.get(header::ETAG).unwrap().to_str().unwrap(), tag);
}

#[tokio::test]
async fn cache_invalidated_by_revision_bump() {
    let dir = tempfile::tempdir().unwrap();
    let db = seeded_db(dir.path());
    let upstream = spawn_fake_node().await;
    let r = router_for(db.clone(), &["search"], &format!("http://{upstream}"));

    let (_, _, body) = get_json(&r, "/api/search?name=Sol%20Ring").await;
    assert_eq!(body.as_array().unwrap().len(), 3);

    // Node writes bump collection_read_revision via the schema triggers
    // (db.js; the fixture omits the card_cache leg, so bump it here the way
    // the trigger would). The cache must not keep serving the pre-write entry.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "INSERT INTO card_cache (id, name, subtypes, types, color_identity)
             VALUES ('cc8', 'Sol Rings', '[]', '[]', '[]');
             UPDATE collection_read_revision SET revision = revision + 1 WHERE id = 1;",
        )
        .unwrap();
    }
    let (_, _, body) = get_json(&r, "/api/search?name=Sol%20Ring").await;
    assert_eq!(
        body.as_array().unwrap().len(),
        4,
        "revision bump must invalidate the cached body"
    );
}

#[tokio::test]
async fn zero_rows_live_merge_answers_empty() {
    // Node's runSearch answers a zero-row field-filter search itself from
    // the specific/broad/fallback merge — with every leg empty that is
    // `res.json([])` with X-Source: cache, no proxy hop (iter-10 port).
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let (mock, ms) = mock_scryfall::spawn_mock().await;
    let r = router_for_live(
        seeded_db(dir.path()),
        &["search"],
        &format!("http://{upstream}"),
        mock_scryfall::scry_for(mock, 0.0),
    );

    let (s, h, body) = get(&r, "/api/search?name=NoCardNamedThis", &auth()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h.get("x-node"), None, "must NOT have gone through Node");
    let cards: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(cards.as_array().unwrap().len(), 0);
    assert_eq!(
        h.get("x-source").unwrap().to_str().unwrap(),
        "cache",
        "empty merge = cache source"
    );
    assert_eq!(h.get("x-total-count"), None, "no meta on the empty answer");
    // The broad leg was actually asked, with Node's exact suffix.
    let asked = ms
        .hits_for("GET /cards/search")
        .iter()
        .any(|(k, _)| k.contains("q=NoCardNamedThis%20unique%3Aprints%20-is%3Adigital"));
    assert!(asked, "broad query must reach the live client");
}

#[tokio::test]
async fn zero_rows_upstream_error_proxies() {
    // Upstream errors stay Node's problem: a search whose merge legs all
    // fail must proxy verbatim (Node's own catch → next(err)), never a
    // half-baked native 500.
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let (mock, ms) = mock_scryfall::spawn_mock().await;
    ms.statuses
        .lock()
        .unwrap()
        .insert("GET /cards/search".into(), vec![500]);
    let r = router_for_live(
        seeded_db(dir.path()),
        &["search"],
        &format!("http://{upstream}"),
        mock_scryfall::scry_for(mock, 0.0),
    );
    let (s, h, _b) = get(
        &r,
        "/api/search?scope=database&name=ZzqxGone&page=1&limit=20",
        &auth(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        h.get("x-node").unwrap().to_str().unwrap(),
        "1",
        "merge failure must proxy to Node"
    );
}

#[tokio::test]
async fn gated_queries_proxy_to_node() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for(
        seeded_db(dir.path()),
        &["search"],
        &format!("http://{upstream}"),
    );

    for q in [
        "/api/search?q=t%3Acreature%20c%3Ag", // raw query → parser/sidecar
        // scope=collection + q is NO LONGER a proxy case in upstream mode:
        // Node answers data-backed queries from the owned rows (answerLocally)
        // and Rust now does too — pinned natively below and in
        // tests/collq_local.rs.
        // scope=internet no longer proxies: the iter-10 live merge leg
        // answers it natively — see the live_merge_* tests below.
        "/api/search?name=Sol%20Ring&prints=1", // allPrints walk
        "/api/search?name=Sol%20Ring&image=abc", // cvScan ranking
        "/api/search?name=a&name=b",            // qs array shape
        "/api/search?scope=database&name=Sol%20Ring&page=1&page=2", // repeated page
    ] {
        let (s, h, _) = get(&r, q, &auth()).await;
        assert_eq!(s, StatusCode::OK, "{q}");
        assert_eq!(
            h.get("x-node").unwrap().to_str().unwrap(),
            "1",
            "{q} must proxy"
        );
    }
    // scope=collection + name NO LONGER proxies: it is the native
    // cardSearchSql.collectionQuery leg (F8-TC5) — see the
    // collection_scope_* tests below for its contract.
    let (s, h, _) = get(&r, "/api/search?scope=collection&name=Sol%20Ring", &auth()).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        h.get("x-node").is_none(),
        "collection field-filter must answer natively"
    );
}
