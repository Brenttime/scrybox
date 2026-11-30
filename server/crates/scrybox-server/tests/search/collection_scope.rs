use crate::harness::{card_ids, card_keys, get, get_json, owned_extra_db, router_for};
use crate::stubs::spawn_fake_node;
use axum::http::header;
use axum::http::StatusCode;
use serde_json::json;
use serde_json::Value;

#[tokio::test]
async fn collection_scope_shape_headers_and_cross_language() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for(
        owned_extra_db(dir.path()),
        &["search"],
        &format!("http://{upstream}"),
    );

    let (s, h, body) = get_json(&r, "/api/search?scope=collection&name=Sol%20Ring").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        h.get(header::CONTENT_TYPE).unwrap().to_str().unwrap(),
        "application/json; charset=utf-8"
    );
    // Node's route sets NO X-Source / Access-Control-Expose-Headers /
    // X-Total-Count on this leg (meta.source unset, meta.total null).
    assert!(
        h.get("x-source").is_none(),
        "collection leg never sets X-Source"
    );
    assert!(h.get("access-control-expose-headers").is_none());
    assert!(h.get("x-total-count").is_none());
    assert!(h.get(header::ETAG).is_some());
    assert!(h.get("x-node").is_none(), "must not hop to Node");

    // Card id ascending (matched ORDER BY card_id): the Japanese printing
    // sorts first ('-' 0x2D < '1'), matched via printed_name.
    assert_eq!(card_ids(&body), ["cc-ja", "cc1", "cc6", "cc7"]);
    // Column order = card_cache table order + appended owned_qty.
    let keys: Vec<&String> = body[0].as_object().unwrap().keys().collect();
    assert_eq!(keys, card_keys());

    // Logical totals: 'sol ring' group carries 2+1+1; the Japanese row is its
    // own card_key (ソール・リング) with its own 2.
    for c in body.as_array().unwrap() {
        let want = if c["id"] == json!("cc-ja") { 2 } else { 4 };
        assert_eq!(c["owned_qty"], json!(want), "owned_qty for {}", c["id"]);
    }

    // ETag replays as 304, WITHOUT the X-Source/expose headers.
    let etag = h.get(header::ETAG).unwrap().to_str().unwrap().to_string();
    let (s304, h304, b304) = get(
        &r,
        "/api/search?scope=collection&name=Sol%20Ring",
        &[
            ("authorization", "Bearer tok-session"),
            ("if-none-match", etag.as_str()),
        ],
    )
    .await;
    assert_eq!(s304, StatusCode::NOT_MODIFIED);
    assert!(h304.get("x-source").is_none());
    assert!(h304.get("access-control-expose-headers").is_none());
    assert_eq!(b304.len(), 0, "304 replay must carry an empty body");
}

#[tokio::test]
async fn collection_scope_number_cast_and_promo_guard() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for(
        owned_extra_db(dir.path()),
        &["search"],
        &format!("http://{upstream}"),
    );

    // "002" finds the stored "2" through the numeric CAST term.
    let (_, _, body) = get_json(&r, "/api/search?scope=collection&number=002").await;
    assert_eq!(card_ids(&body), ["cc2"]);

    // The un-anchored-CAST over-match guard: TG12 and SV49 both CAST to 0,
    // so only exact matching may apply — SV49 must not surface TG12.
    let (_, _, body) = get_json(&r, "/api/search?scope=collection&number=SV49").await;
    assert_eq!(card_ids(&body), ["cc-promo2"]);

    // Route-level number cleaning (# prefix, /b suffix) before numberClause.
    let (_, _, body) = get_json(
        &r,
        "/api/search?scope=collection&name=Sol%20Ring&number=%23160%2Fbrc",
    )
    .await;
    assert_eq!(card_ids(&body), ["cc1"]);
    assert_eq!(body[0]["owned_qty"], json!(4));
}

#[tokio::test]
async fn collection_scope_sets_pagination_and_empties() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for(
        owned_extra_db(dir.path()),
        &["search"],
        &format!("http://{upstream}"),
    );

    // set=lea: the 'sol ring' logical group collapses to the single printing
    // IN that set, while owned_qty stays the logical total.
    let (_, _, body) = get_json(&r, "/api/search?scope=collection&name=Sol%20Ring&set=lea").await;
    assert_eq!(card_ids(&body), ["cc6"]);
    assert_eq!(body[0]["owned_qty"], json!(4));

    // Multi-set "lea, 2ed" (comma + space) spans both printings.
    let (_, _, body) = get_json(
        &r,
        "/api/search?scope=collection&name=Sol%20Ring&set=lea%2C%202ed",
    )
    .await;
    assert_eq!(card_ids(&body), ["cc6", "cc7"]);

    // Window over the card_id-ordered rows: page 2 of 2.
    let (_, _, body) = get_json(
        &r,
        "/api/search?scope=collection&name=Sol%20Ring&page=2&limit=2",
    )
    .await;
    assert_eq!(card_ids(&body), ["cc6", "cc7"]);

    // Zero-quantity ownership is NOT an owned search result — and an empty
    // answer is served natively (no fall-through to Node, no 502 standalone).
    let (s, h, body) = get_json(&r, "/api/search?scope=collection&name=Zerocard").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body, json!([]));
    assert!(
        h.get("x-node").is_none(),
        "empty must not proxy on this leg"
    );

    // The other user's window is their OWN collection only (user 2 owns cc1 ×5).
    let (s, _h, body) = get(
        &r,
        "/api/search?scope=collection&name=Sol%20Ring",
        &[("authorization", "Bearer tok-u2")],
    )
    .await;
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(s, StatusCode::OK);
    assert_eq!(card_ids(&body), ["cc1"]);
    assert_eq!(body[0]["owned_qty"], json!(5));
}

#[tokio::test]
async fn collection_scope_prints_inert_and_image_proxies() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for(
        owned_extra_db(dir.path()),
        &["search"],
        &format!("http://{upstream}"),
    );

    // prints=1 is inert for collection scope (Node's allPrints branch is
    // gated scope !== 'collection') → still answered natively.
    let (_, h, _b) = get_json(&r, "/api/search?scope=collection&name=Plains&prints=1").await;
    assert!(
        h.get("x-node").is_none(),
        "prints must not force the proxy here"
    );

    // image is NOT inert: the route cvScan-ranks the rows afterwards, so the
    // request belongs to Node.
    let (_, h, _b) = get_json(&r, "/api/search?scope=collection&name=Plains&image=Zm9v").await;
    assert_eq!(
        h.get("x-node").unwrap().to_str().unwrap(),
        "1",
        "image must hop to Node"
    );
}
