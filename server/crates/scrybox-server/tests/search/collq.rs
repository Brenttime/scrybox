use crate::harness::{
    burst, cqc_row, get_json, now_ms, q_row_keys, router_for, router_for_idx_owned_sidecar,
    router_for_sidecar_mode, seed_cqc, seeded_db, sidecar_router, sidecar_state,
};
use crate::harness::{CqcSeed, IdxOwned};
use crate::stubs::{spawn_fake_node, spawn_fake_sidecar};
use axum::http::HeaderMap;
use axum::http::StatusCode;
use rusqlite::Connection;
use scrybox_server::app;
use scrybox_server::name_index::NameIndex;
use scrybox_server::name_index::OwnedCache;
use serde_json::json;
use serde_json::Value;

// --- collection-scope q leg (iter 9) ---------------------------------------
//
// Node answers `scope=collection&q=…` via resolveCollectionQuery: a match
// list from the durable collection_query_cache (walked through the sidecar
// on miss), intersected with the LIVE collection via ownedByNames. Rust
// serves ONLY the name-only free-text branch natively; every structured
// query stays on Node, and the deterministic engine verdicts (404 empty,
// 400/422 invalid) reproduce Node's contract byte-for-byte.

/// Seed the durable 'sol ring' entry: the match list Node's walk would have
/// produced (3 owned printings, upstream total 4, complete).
fn seed_sol_ring_durable(path: &std::path::Path) {
    seed_cqc(
        path,
        &CqcSeed {
            query: "sol ring",
            lang: "en",
            names: r#"["sol ring"]"#,
            total: 4,
            complete: 1,
            resolved_at: now_ms(),
        },
    );
}

/// Seed an INCOMPLETE durable row (complete=0, upstream total 1) under the
/// given query — the stale/fresh window probes hang off this shape.
fn seed_incomplete_row(path: &std::path::Path, query: &str, names: &str, resolved_at: i64) {
    seed_cqc(
        path,
        &CqcSeed {
            query,
            lang: "en",
            names,
            total: 1,
            complete: 0,
            resolved_at,
        },
    );
}

/// How many sidecar walks were logged for the exact walk string.
fn walked_count(seen: &std::sync::Mutex<Vec<(String, i64)>>, query: &str) -> usize {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(q, _)| q.as_str() == query)
        .count()
}

/// Walk-string prefix counter (prefix form: which spelling was walked).
fn walked_prefix_count(seen: &std::sync::Mutex<Vec<(String, i64)>>, prefix: &str) -> usize {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(q, _)| q.starts_with(prefix))
        .count()
}

/// Did the exact walk string ever hit the sidecar?
fn walked(seen: &std::sync::Mutex<Vec<(String, i64)>>, query: &str) -> bool {
    seen.lock()
        .unwrap()
        .iter()
        .any(|(q, _)| q.as_str() == query)
}

/// The durable upsert the walk persists: the 'sol ring' match list,
/// upstream total 4, complete=1 — under the given query key.
fn assert_sol_ring_durable_row(path: &std::path::Path, query: &str) {
    let (names, total, complete) = cqc_row(path, query, "en").expect("row persisted");
    assert_eq!(
        names, r#"["sol ring"]"#,
        "durable names for query {query:?}"
    );
    assert_eq!(total, Some(4), "durable upstream total for query {query:?}");
    assert_eq!(complete, 1, "durable complete flag for query {query:?}");
}

/// One cold burst hit on the operator query: served natively (no x-node
/// hop), resolved via the sidecar walk, 3 Sol Ring printings in
/// `q_row_keys` order.
fn assert_native_operator_hit(status: StatusCode, headers: &HeaderMap, body: &[u8]) {
    assert_eq!(status, StatusCode::OK, "operator hit must answer 200");
    assert!(
        headers.get("x-node").is_none(),
        "operator conjunction must not proxy"
    );
    assert_eq!(
        headers["x-catalog-cache"], "resolved",
        "operator hit must resolve via walk"
    );
    assert_eq!(
        headers["x-source"], "sidecar",
        "operator hit must be sidecar-sourced"
    );
    assert_eq!(
        headers["x-total-count"], "3",
        "operator hit must report 3 printings"
    );
    let v: Value = serde_json::from_slice(body).unwrap();
    let rows = v.as_array().unwrap();
    assert_eq!(rows.len(), 3, "operator hit body must carry 3 rows");
    assert_eq!(rows[0]["name"], "Sol Ring", "row 0 must be Sol Ring");
    assert_eq!(
        rows[0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        q_row_keys(),
        "row 0 keys must follow q_row_keys order"
    );
}

/// Real collection mutation + the DB trigger that follows it: inserting an
/// owned row must bump the catalog revision to 5.
fn insert_owned_row_bumping_revision(path: &std::path::Path) {
    let conn = Connection::open(path).unwrap();
    // Real collection mutation: inserting an owned row must bump the
    // catalog revision via the DB trigger.
    conn.execute(
        "INSERT INTO collection (id, card_id, quantity, condition, printing, language, purchase_price, added_at, notes, is_trade, user_id, is_proxy)
         VALUES (9, 'cc1', 1, 'Near Mint', 'Normal', 'English', NULL, '2024-02-01 00:00:00', '', 0, 1, 0)",
        [],
    )
    .unwrap();
    let rev: i64 = conn
        .query_row(
            "SELECT revision FROM collection_snapshot WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rev, 5, "collection trigger bumps the catalog revision");
}

#[tokio::test]
async fn collq_durable_hit_serves_native_shape_and_headers() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    // Durable entry: the match list Node's walk would have produced. No
    // sidecar is wired at all — a walk attempt would show as an x-node hop.
    seed_sol_ring_durable(path.as_path());
    let upstream = spawn_fake_node().await;
    // Sidecar mode: the durable/walk contract is the LOCAL_SCRYFALL parity
    // arm — upstream mode answers this query via the iter-14 SQLite legs.
    let r = router_for_sidecar_mode(path.clone(), &["search"], &format!("http://{upstream}"));
    // Whitespace/case normalization must land on the durable key 'sol ring'.
    let (s, h, b) = get_json(
        &r,
        "/api/search?scope=collection&q=%20SOL%20%20Ring%20&limit=60&page=1",
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        h.get("x-node").is_none(),
        "durable hit must not walk or proxy"
    );
    assert_eq!(
        h["x-total-count"], "3",
        "user 1 owns three Sol Ring printings"
    );
    assert_eq!(h["x-catalog-complete"], "1");
    assert_eq!(h["x-catalog-upstream-total"], "4");
    assert_eq!(h["x-catalog-cache"], "fresh");
    assert_eq!(
        h["x-catalog-snapshot"], "remote:29e29f45850c995b7b8a:4",
        "membershipVersion must match Node's sha256"
    );
    // resolveCollectionQuery answers with LIVE_SOURCE on every sidecar path;
    // only X-Catalog-Cache carries the age.
    assert_eq!(h["x-source"], "sidecar");
    assert_eq!(
        h["access-control-expose-headers"],
        "X-Total-Count, X-Catalog-Complete, X-Catalog-Upstream-Total, X-Catalog-Cache, X-Catalog-Snapshot, X-Source"
    );
    let rows = b.as_array().unwrap();
    assert_eq!(rows.len(), 3);
    // ORDER BY added_at DESC, id DESC → entry 3? (2024-01-05 > 04 > 03) → 1,2,3.
    assert_eq!(rows[0]["entry_id"], 1);
    assert_eq!(rows[1]["entry_id"], 2);
    assert_eq!(rows[2]["entry_id"], 3);
    assert_eq!(
        rows[0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        q_row_keys()
    );
    // price_trend override: cc1 price_trend 4.01 (normal path of resolveCardPrice).
    assert_eq!(rows[0]["price_trend"], serde_json::json!(4.01));
    assert_eq!(rows[0]["subtypes"], serde_json::json!(["Artifact"]));
    assert_eq!(rows[0]["base_rarity"], "Uncommon");

    // count=0 suppresses X-Total-Count only (Node: includeTotal false).
    let (s, h, _) = get_json(
        &r,
        "/api/search?scope=collection&q=sol%20ring&limit=60&page=1&count=0",
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(h.get("x-total-count").is_none());
}

/// iter-16: the walk leg's `readCatalogSnapshot` expectedSnapshot contract.
/// Node verifies the caller's token against the CURRENT
/// `remote:{membershipVersion}:{revision}` on EVERY request (fresh build or
/// cached replay — the token is not part of the response-cache key) and
/// throws `CATALOG_SNAPSHOT_CHANGED` on mismatch; the route answers
/// 409 `{error: 'CATALOG_SNAPSHOT_CHANGED'}` (collection.js:221). Falsy
/// `snapshot` (route line 140: typeof !== 'string' for a duplicated key →
/// null) skips the check and never proxies.
#[tokio::test]
async fn collq_walk_snapshot_contract() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    seed_sol_ring_durable(path.as_path());
    let upstream = spawn_fake_node().await;
    let r = router_for_sidecar_mode(path.clone(), &["search"], &format!("http://{upstream}"));

    let good = "remote:29e29f45850c995b7b8a:4";
    let base = "/api/search?scope=collection&q=sol%20ring&limit=60&page=1";

    // Cold build, no snapshot: the token the caller would echo next.
    let (s, h, _) = get_json(&r, base).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h["x-catalog-snapshot"], good);

    // Matching token (warm replay path — same response-cache key) answers
    // natively with the full walk-leg contract.
    let (s, h, b) = get_json(&r, &format!("{base}&snapshot={good}")).await;
    assert_eq!(s, StatusCode::OK, "matching snapshot must answer natively");
    assert!(h.get("x-node").is_none(), "snapshot match must not proxy");
    assert_eq!(h["x-catalog-snapshot"], good);
    assert_eq!(h["x-total-count"], "3");
    assert_eq!(h["x-source"], "sidecar");
    assert_eq!(b.as_array().unwrap().len(), 3);

    // Mismatch → 409 with Node's exact body, answered natively.
    let (s, h, b) = get_json(&r, &format!("{base}&snapshot=x")).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(
        h.get("x-node").is_none(),
        "409 is answered natively, not proxied"
    );
    assert_eq!(
        b,
        serde_json::json!({ "error": "CATALOG_SNAPSHOT_CHANGED" })
    );
    // ...and the check never poisons the shared cache entry.
    let (s, _, _) = get_json(&r, base).await;
    assert_eq!(s, StatusCode::OK, "a 409 must not evict the cached body");

    // Falsy snapshot skips the check (Node `if (expectedSnapshot && ...)`).
    let (s, h, _) = get_json(&r, &format!("{base}&snapshot=")).await;
    assert_eq!(s, StatusCode::OK, "empty snapshot is falsy → no check");
    assert!(h.get("x-node").is_none());

    // Duplicated key parses as a qs array: typeof !== 'string' → Node passes
    // expectedSnapshot null — no check anywhere, no proxy.
    let (s, h, _) = get_json(&r, &format!("{base}&snapshot=x&snapshot=y")).await;
    assert_eq!(
        s,
        StatusCode::OK,
        "array snapshot is null in Node → no check"
    );
    assert!(h.get("x-node").is_none());

    // A real collection mutation bumps BOTH revision counters via triggers:
    // the pre-bump token must now 409, and the fresh token mint at the new
    // revision must 200 (header + check agree, like Node's single txn).
    insert_owned_row_bumping_revision(path.as_path());
    let (s, _h, b) = get_json(&r, &format!("{base}&snapshot={good}")).await;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "token minted at the old revision is stale"
    );
    assert_eq!(
        b,
        serde_json::json!({ "error": "CATALOG_SNAPSHOT_CHANGED" })
    );
    let fresh = "remote:29e29f45850c995b7b8a:5";
    let (s, h, b) = get_json(&r, &format!("{base}&snapshot={fresh}")).await;
    assert_eq!(s, StatusCode::OK);
    assert!(h.get("x-node").is_none());
    assert_eq!(h["x-catalog-snapshot"], fresh);
    assert_eq!(
        b.as_array().unwrap().len(),
        4,
        "the new owned row is in the answer"
    );
}

#[tokio::test]
async fn collq_structured_queries_and_params_proxy() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    seed_sol_ring_durable(path.as_path());
    let upstream = spawn_fake_node().await;
    // Sidecar mode (LOCAL_SCRYFALL parity): anything outside the proven walk
    // subset proxies. In upstream mode several of these are answered by the
    // iter-14 SQLite legs instead (pinned in gated_queries / collq_local).
    let r = router_for_sidecar_mode(
        path.clone(),
        &["search", "search_sidecar"],
        &format!("http://{upstream}"),
    );
    for url in [
        "/api/search?scope=collection&q=t%3Acreature%20and%20and%20c%3Ag&limit=60", // doubled 'and' → Node throws → raw-passthrough key
        "/api/search?scope=collection&q=colorless", // Node rewrites bare colorless to c:c
        "/api/search?scope=collection&q=t%3Acreature%20c%3Axyz&limit=60", // invalid color → Node throws → raw-passthrough key
        "/api/search?scope=collection&q=%21sol%20ring",                   // exact name
        "/api/search?scope=collection&q=sol%20ring%20or%20plains",        // keyword token
        "/api/search?scope=collection&q=sol%20ring%20not",                // keyword token
        "/api/search?scope=collection&q=sol%20%28ring%29",                // grouping
        "/api/search?scope=collection&q=%22sol%20ring%22",                // quoted
        "/api/search?scope=collection&q=t%3A%22big%20creature%22",        // quoted operator value
        "/api/search?scope=collection&q=t%3Dcreature",                    // '=' comparator
        "/api/search?scope=collection&q=unique%3Acards",                  // smuggled sidecar param
        // (iter-16: `&snapshot=…` is no longer a proxy pin — the walk-leg
        // readCatalogSnapshot check is native; pinned in
        // collq_walk_snapshot_contract.)
        "/api/search?scope=collection&q=sol%20ring&count=0&count=1", // qs array
        "/api/search?scope=database&q=sol%20ring",                   // other scope
    ] {
        let (s, h, _) = get_json(&r, url).await;
        assert_eq!(s, StatusCode::OK, "{url}");
        assert_eq!(h["x-node"], "1", "{url} must proxy to Node");
    }
}

#[tokio::test]
async fn collq_walk_resolves_persists_and_joins_single_flight() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    let upstream = spawn_fake_node().await;
    let (sidecar, seen) = spawn_fake_sidecar().await;
    let st = sidecar_state(path.clone(), &format!("http://{upstream}"), &sidecar);
    let r = app(st.clone());

    let hits = burst(
        &r,
        "/api/search?scope=collection&q=Sol%20Ring&limit=60&page=1",
    )
    .await;
    for (s, h, b) in &hits {
        assert_eq!(*s, StatusCode::OK);
        // The requests that performed the walk report resolved/sidecar —
        // Node's contract for the resolving request.
        assert_eq!(h["x-catalog-cache"], "resolved");
        assert_eq!(h["x-source"], "sidecar");
        assert_eq!(h["x-total-count"], "3");
        let v: Value = serde_json::from_slice(b).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 3);
    }
    assert_eq!(
        walked_count(&seen, "sol ring unique:cards"),
        1,
        "burst of 8 must pay exactly ONE sidecar walk"
    );
    // Durable upsert with Node's row shape.
    let (names, total, complete) = cqc_row(&path, "sol ring", "en").expect("row persisted");
    assert_eq!(names, r#"["sol ring"]"#);
    assert_eq!(total, Some(4));
    assert_eq!(complete, 1);
    assert_eq!(st.collq_cache.walks(), 1);

    // Second burst: in-memory entry, zero sidecar traffic, SearchCache hit.
    // X-Catalog-Cache ages per-request (Node semantics); X-Source stays
    // 'sidecar' — LIVE_SOURCE on every resolveCollectionQuery path.
    let hits2 = burst(
        &r,
        "/api/search?scope=collection&q=Sol%20Ring&limit=60&page=1",
    )
    .await;
    assert_eq!(hits2[0].1["x-catalog-cache"], "fresh");
    assert_eq!(hits2[0].1["x-source"], "sidecar");
    assert_eq!(
        walked_count(&seen, "sol ring unique:cards"),
        1,
        "warm entries must not re-walk"
    );
}

const ACCEPT: &[(&str, &str)] = &[
    // The bench route's query — byte-identical echo.
    ("t:creature c:g", "t:creature c:g"),
    // Keyword lowercased (tokenizer toLowerCase), value verbatim.
    ("T:Creature C:G", "t:Creature c:G"),
    ("C:WU", "c:WU"),
    // Whitespace collapses; JS trim drops edges.
    ("  t:creature   c:g ", "t:creature c:g"),
    ("t:creature\tand c:g", "t:creature c:g"),
    // 'and' strictly between terms is consumed by parseAnd.
    ("t:creature and c:g", "t:creature c:g"),
    ("rust and gold", "rust gold"),
    // Name + operator mixtures (all game-card terms → ownedByNames leg).
    ("sol ring t:creature", "sol ring t:creature"),
    ("t:cre aure", "t:cre aure"),
    // Keyword spellings ride through as typed (raw preserved).
    ("type:creature colour:green", "type:creature colour:green"),
    ("c:colorless", "c:colorless"),
    ("c:m t:creature", "c:m t:creature"),
    ("c:multicolor t:instant", "c:multicolor t:instant"),
    // Digit counts and letter runs pass the color classifier.
    ("c:5", "c:5"),
    // Values keep any interior punctuation Node's readBare keeps.
    ("t:a-b", "t:a-b"),
    ("t:>x", "t:>x"),
    ("t:creaturec:g", "t:creaturec:g"),
    // Unicode names keep iter-9 semantics.
    ("t:creature naïve", "t:creature naïve"),
    // Plain name-only queries keep the exact iter-9 output.
    ("Sol Ring", "sol ring"),
    // `is:` Scrybox extension: a TYPE_WORDS value is rewritten to the
    // canonical t: leaf by Node's own leafToScryfall (verified against
    // shared/scryfallQuery.js); hyphenated words gain a space and are
    // QUOTED; anything else is the isflag leaf, echoed verbatim.
    ("is:land", "t:land"),
    ("is:Land", "t:land"),
    ("is:world", "t:world"),
    ("is:basic-land", "t:\"basic land\""),
    ("is:Foo", "is:Foo"),
    ("is:land t:creature", "t:land t:creature"),
    // parseAnd consumes `and and` between two terms; Node walks the
    // serialised AST (local-scryfall's parser decides, not a scanner).
    ("t:a and and t:c", "t:a t:c"),
];
const REJECT: &[&str] = &[
    // Node's parser THROWS on these → sidecar mode walks the raw string
    // verbatim: a different durable key, so the gate must not accept.
    "c:xyz",
    "t:creature c:mono-b",
    "t:",
    "and",
    "and t:creature",
    "t:creature and",
    // Grammar structures outside the subset.
    "or",
    "sol ring or plains",
    "sol ring not",
    "unique:cards",
    "oracle:fire",
    "t=creature",
    "c!=g",
    "t:creature|instant",
    "\"sol ring\"",
    "sol (ring)",
    "!sol ring",
    "-t:artifact",
    "t:\"big creature\"",
    "t:/gob/",
    "/gob/",
    // The iter-9 parity hole: makeLeaf rewrites bare `colorless` to the
    // color leaf c:c — echoing it would walk a query Node never sends.
    "colorless",
    "COLORLESS goblin",
    "t:creature colorless",
];

/// Pure gate battery. Every ACCEPT expectation is pinned against the real
/// `shared/scryfallQuery.js` (`analyze` → `toScryfall(stripDirectives(…))`),
/// run as ground truth — if the grammar's re-serialization changes, this
/// test must change with it, and it should.
#[test]
fn collq_walk_base_operator_battery() {
    for (q, want) in ACCEPT {
        assert_eq!(
            scrybox_server::collq::walk_base(q).as_deref(),
            Some(*want),
            "accept {q:?}"
        );
    }
    for q in REJECT {
        assert_eq!(scrybox_server::collq::walk_base(q), None, "reject {q:?}");
    }
}

#[tokio::test]
async fn collq_operator_conjunction_walks_persists_and_serves_natively() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    let upstream = spawn_fake_node().await;
    let (sidecar, seen) = spawn_fake_sidecar().await;
    let st = sidecar_state(path.clone(), &format!("http://{upstream}"), &sidecar);
    let router = app(st.clone());

    // Cold burst on the operator query: served NATIVELY (no x-node hop), one
    // single-flight walk, on the byte-exact toScryfall spelling Node uses —
    // keyword lowercased, value verbatim, ' unique:cards' scope appended.
    let hits = burst(
        &router,
        "/api/search?scope=collection&q=T%3ACreature%20c%3AG&limit=60&page=1",
    )
    .await;
    for (status, headers, body) in &hits {
        assert_native_operator_hit(*status, headers, body);
    }
    assert_eq!(
        walked_count(&seen, "t:Creature c:G unique:cards"),
        1,
        "burst pays exactly ONE walk, on the Node-identical query"
    );
    // Durable row lands under Node's own key (same bytes → shared answer).
    assert_sol_ring_durable_row(&path, "t:Creature c:G");
    assert_eq!(st.collq_cache.walks(), 1);

    // Warm burst: memory hit, zero new sidecar traffic.
    let hits2 = burst(
        &router,
        "/api/search?scope=collection&q=T%3ACreature%20c%3AG&limit=60&page=1",
    )
    .await;
    assert_eq!(hits2[0].1["x-catalog-cache"], "fresh");
    assert_eq!(hits2[0].1["x-source"], "sidecar");
    assert_eq!(walked_count(&seen, "t:Creature c:G unique:cards"), 1);

    // The 'and'-elision spelling normalizes the keyword away; values keep
    // their typed case (Node's leafToScryfall is verbatim on values), so
    // this lowercase spelling is a SEPARATE durable key that pays its own
    // single walk — and the walked string proves 'and' never reaches the
    // sidecar.
    let (status, headers, body) = get_json(
        &router,
        "/api/search?scope=collection&q=t%3Acreature%20and%20c%3Ag&limit=60&page=1",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get("x-node").is_none());
    assert_eq!(headers["x-catalog-cache"], "resolved");
    assert_eq!(headers["x-total-count"], "3");
    assert_eq!(body.as_array().unwrap().len(), 3);
    assert_eq!(walked_prefix_count(&seen, "t:creature and"), 0);
    assert_eq!(walked_count(&seen, "t:creature c:g unique:cards"), 1);
    // And it lands its own Node-shaped durable row under that key.
    assert_sol_ring_durable_row(&path, "t:creature c:g");
}

#[tokio::test]
async fn collq_404_is_durable_empty_answer() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    let upstream = spawn_fake_node().await;
    let (sidecar, _seen) = spawn_fake_sidecar().await;
    let r = sidecar_router(path.clone(), &format!("http://{upstream}"), &sidecar);
    let (s, h, b) = get_json(
        &r,
        "/api/search?scope=collection&q=nomatch%20card&limit=20&page=1",
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h["x-catalog-cache"], "resolved");
    assert_eq!(h["x-catalog-complete"], "1");
    assert_eq!(h["x-catalog-upstream-total"], "0");
    assert_eq!(h["x-total-count"], "0");
    assert_eq!(h["x-source"], "sidecar");
    assert_eq!(b, json!([]));
    let (names, total, complete) =
        cqc_row(&path, "nomatch card", "en").expect("404 answer persisted");
    assert_eq!(names, "[]");
    assert_eq!(total, Some(0));
    assert_eq!(complete, 1);
}

#[tokio::test]
async fn collq_engine_422_is_400_invalid_query_and_stays_uncached() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    let upstream = spawn_fake_node().await;
    let (sidecar, seen) = spawn_fake_sidecar().await;
    let r = sidecar_router(path.clone(), &format!("http://{upstream}"), &sidecar);
    let (s, _h, b) = get_json(&r, "/api/search?scope=collection&q=invalidq%20name").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(b, json!({ "error": "INVALID_QUERY" }));
    assert!(
        cqc_row(&path, "invalidq name", "en").is_none(),
        "400 must not persist an entry"
    );
    // Node re-walks on every retry (its catch caches nothing) — so must we.
    drop(get_json(&r, "/api/search?scope=collection&q=invalidq%20name").await);
    let n = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(q, _)| q.starts_with("invalidq name"))
        .count();
    assert_eq!(n, 2, "invalid answers are never cached");
}

#[tokio::test]
async fn collq_transport_failure_proxies_and_cold_key_walks() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    let upstream = spawn_fake_node().await;
    let (sidecar, seen) = spawn_fake_sidecar().await;
    let r = sidecar_router(path.clone(), &format!("http://{upstream}"), &sidecar);
    let (s, h, _) = get_json(&r, "/api/search?scope=collection&q=boom%20thing").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        h["x-node"], "1",
        "sidecar 500 → Node answers (local-fallback/503 is Node's)"
    );
    assert_eq!(h["x-source"], "live");

    // #196 removed the per-group kill switch: naming only `search` (not
    // `search_sidecar`) no longer turns the walk off. A cold key with no
    // durable row is walked on the sidecar natively instead of proxying.
    let r2 = router_for_idx_owned_sidecar(
        path.clone(),
        &["search"],
        &format!("http://{upstream}"),
        IdxOwned {
            idx: NameIndex::new(),
            owned: OwnedCache::new(),
        },
        Some(sidecar.clone()),
    );
    let walked_before = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(q, _)| q.contains("cold"))
        .count();
    let (_s, h2, _) = get_json(&r2, "/api/search?scope=collection&q=some%20cold%20name").await;
    assert!(
        h2.get("x-node").is_none(),
        "cold key is walked natively, not proxied"
    );
    let walked_after = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(q, _)| q.contains("cold"))
        .count();
    assert!(
        walked_after > walked_before,
        "the sidecar walk ran for the cold key"
    );
}

#[tokio::test]
async fn collq_window_semantics_and_stale_bounds() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    seed_sol_ring_durable(path.as_path());
    let upstream = spawn_fake_node().await;
    let r = router_for(path.clone(), &["search"], &format!("http://{upstream}"));

    // No page/limit keys → the COMPLETE owned result (no window), total set.
    let (s, h, b) = get_json(&r, "/api/search?scope=collection&q=sol%20ring").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b.as_array().unwrap().len(), 3);
    assert_eq!(h["x-total-count"], "3");
    // Explicit page=2&limit=2 → window (third entry), total unaffected.
    let (_, _h, b2) = get_json(
        &r,
        "/api/search?scope=collection&q=sol%20ring&page=2&limit=2",
    )
    .await;
    let rows = b2.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["entry_id"], 3);
    // Empty-string page key still counts as "explicit pagination" (qs != null).
    let (_, _h, b3) = get_json(&r, "/api/search?scope=collection&q=sol%20ring&page=").await;
    assert_eq!(
        b3.as_array().unwrap().len(),
        3,
        "page='' → parseInt NaN → 1 → full window fits"
    );

    // Incomplete + older than the stale bound (7d) → re-walk required.
    seed_incomplete_row(
        path.as_path(),
        "plains",
        "[]",
        now_ms() - 8 * 24 * 3600 * 1000,
    );
    let (sidecar, seen) = spawn_fake_sidecar().await;
    let r2 = sidecar_router(path.clone(), &format!("http://{upstream}"), &sidecar);
    let (s, _h, _b) = get_json(&r2, "/api/search?scope=collection&q=plains").await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        walked(&seen, "plains unique:cards"),
        "expired-incomplete entry must re-walk"
    );

    // Incomplete but within the stale bound → served immediately ('stale').
    seed_incomplete_row(
        path.as_path(),
        "swamp",
        r#"["swamp"]"#,
        now_ms() - 8 * 3600 * 1000,
    );
    let (s2, h2, _b2) = get_json(&r2, "/api/search?scope=collection&q=swamp").await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(h2["x-catalog-cache"], "stale");
    assert!(
        !walked(&seen, "swamp unique:cards"),
        "stale-usable entry must NOT walk"
    );
}

#[tokio::test]
async fn collq_dfc_walk_stores_full_and_face_names() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    let upstream = spawn_fake_node().await;
    let (sidecar, _seen) = spawn_fake_sidecar().await;
    let r = sidecar_router(path.clone(), &format!("http://{upstream}"), &sidecar);
    // A gated name query whose MATCH LIST contains a double-faced card: the
    // walk must persist the full "A // B" plus both faces (Node's Set).
    let (s, h, b) = get_json(&r, "/api/search?scope=collection&q=dfcwalk&limit=20&page=1").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h["x-catalog-cache"], "resolved");
    assert_eq!(h["x-catalog-upstream-total"], "1");
    assert_eq!(b, json!([]), "fixture owns no Fire // Ice printings");
    let (names, _t, _c) = cqc_row(&path, "dfcwalk", "en").expect("persisted");
    let parsed: Vec<String> = serde_json::from_str(&names).unwrap();
    assert_eq!(
        parsed,
        vec!["fire // ice", "fire", "ice"],
        "walk stores full + faces, insertion order"
    );
}
