//! Native /api/cards oracle + tag views (Lane B unit 2a): auth gate,
//! closure-fold shape of /oracle-tags (direct + inherited, via lists),
//! role-tags grouping/validation, tag-stats noise filter + ranking, and the
//! getOracleText cached/fetch legs incl. rules-text-only backfill.
#![expect(
    clippy::panic,
    reason = "integration test crate: panic is the assertion for a missing harness fixture (RUST-STANDARDS tests policy)"
)]

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::http::header;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::Router;
use rusqlite::Connection;
use serde_json::{json, Value};
use tower::ServiceExt;

use scrybox_server::app;
use scrybox_server::scryfall::Scry;
use scrybox_server::scryfall::ScryEnv;
use scrybox_server::AppState;
use scrybox_server::Config;

/// A failed `Result` here means the harness built a broken fixture — the
/// same programmer error `unwrap()` reports. Panicking aborts the running
/// test; no production path ever reaches these helpers.
#[track_caller]
fn fixture<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    // INFALLIBLE: reached only from test-harness code; a panic here is the
    // harness reporting a broken fixture (RUST-STANDARDS tests policy).
    result.expect("harness fixture")
}

/// Lock one of the fetch-mock's in-process mutexes. The mock handler only
/// pushes/clones plain data while holding them, so a poison here means a
/// sibling test panicked mid-handler; failing fast surfaces the real bug
/// instead of reaching inside a poisoned lock (SB017).
#[track_caller]
fn mock_state<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // INFALLIBLE: harness-only lock over push/clone critical sections that
    // never panic; a poison would be a sibling test bug, reported by the
    // panic itself (RUST-STANDARDS tests policy).
    mutex.lock().expect("mock-state mutex lock")
}

/// Find a tag-stats entry by slug. A miss means the harness's own seeded
/// fixture row vanished — the same programmer error `unwrap()` reports.
#[track_caller]
fn find_tag<'a>(tags: &'a [Value], slug: &str) -> &'a Value {
    // INFALLIBLE: reached only from test-harness code after seeding this
    // exact slug; a panic here is the harness reporting a broken fixture.
    let miss = || panic!("tag '{slug}' missing from {tags:?}");
    tags.iter()
        .find(|t| t["slug"] == json!(slug))
        .unwrap_or_else(miss)
}

async fn spawn_fake_node() -> SocketAddr {
    let echo = axum::routing::any(fake_node_echo);
    let health =
        axum::routing::get(|| async { (StatusCode::OK, axum::Json(json!({"status":"ok"}))) });
    let r = Router::new().route("/api/health", health).fallback(echo);
    let l = fixture(tokio::net::TcpListener::bind("127.0.0.1:0").await);
    let addr = fixture(l.local_addr());
    tokio::spawn(async move {
        fixture(axum::serve(l, r).await);
    });
    addr
}

async fn fake_node_echo(req: Request) -> Response {
    let parts = req.into_parts().0;
    // INFALLIBLE: server-side request URIs always carry path+query.
    let pq = parts
        .uri
        .path_and_query()
        .expect("request uri has path+query")
        .as_str();
    (
        StatusCode::OK,
        [("x-node", "1")],
        axum::Json(json!({"pq": pq})),
    )
        .into_response()
}

fn seeded_db(dir: &std::path::Path, name: &str) -> Connection {
    let path = dir.join(name);
    // INFALLIBLE: checked-in fixture schemas + fixed seed INSERTs against a
    // brand-new tempdir db; a failure is a fixture bug named by the expect.
    let conn = Connection::open(&path).expect("open test sqlite db");
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS collection_snapshot (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE IF NOT EXISTS deck_list_revision (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL DEFAULT 0);
         INSERT OR IGNORE INTO collection_snapshot (id, revision) VALUES (1, 0);",
    )
    // INFALLIBLE: fixed snapshot-bootstrap DDL on a fresh db.
    .expect("create snapshot tables");
    // INFALLIBLE: checked-in schemas on a fresh db, in fixture order.
    conn.execute_batch(include_str!("schema_fixture.sql"))
        .expect("apply schema_fixture.sql");
    conn.execute_batch(include_str!("scry_schema.sql"))
        .expect("apply scry_schema.sql");
    conn.execute_batch(include_str!("oracle_tag_schema.sql"))
        .expect("apply oracle_tag_schema.sql");
    conn.execute_batch(
        "INSERT INTO users (id, username, password_hash, role, api_key, share_token) VALUES (1,'u1','x','admin','tok-api','share-1');
         INSERT INTO sessions (token, user_id, expires_at) VALUES ('tok-session', 1, '2099-01-01 00:00:00');",
    )
    // INFALLIBLE: fixed seed INSERTs against the just-applied fixture schema.
    .expect("seed user + session");
    conn
}

/// Apply a fixed mutation to a freshly-seeded fixture db.
fn exec(conn: &Connection, sql: &str) {
    // INFALLIBLE: fixed statement over the just-seeded fixture schema; a
    // failure is a fixture bug named by the expect.
    conn.execute(sql, []).expect("apply fixed fixture mutation");
}

fn router_for(db_path: std::path::PathBuf, routes: &[&str], upstream: &str) -> Router {
    let cfg = Config {
        // INFALLIBLE: literal loopback socket address.
        bind: "127.0.0.1:0".parse().expect("literal bind addr"),
        node_upstream: upstream.to_string(),
        static_dir: None,
        rust_routes: routes
            .iter()
            .copied()
            .map(str::to_string)
            .collect::<BTreeSet<_>>(),
        db_path: Some(db_path),
        sidecar_url: None,
    };
    app(AppState::new(cfg))
}

fn router_for_scry(
    db_path: std::path::PathBuf,
    routes: &[&str],
    upstream: &str,
    scry: Scry,
) -> Router {
    let cfg = Config {
        // INFALLIBLE: literal loopback socket address.
        bind: "127.0.0.1:0".parse().expect("literal bind addr"),
        node_upstream: upstream.to_string(),
        static_dir: None,
        rust_routes: routes
            .iter()
            .copied()
            .map(str::to_string)
            .collect::<BTreeSet<_>>(),
        db_path: Some(db_path),
        sidecar_url: None,
    };
    let mut st = AppState::new(cfg);
    st.scry = Arc::new(scry);
    app(st)
}

/// One in-memory oneshot reply: status, headers, and the owned body bytes.
struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    bytes: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        // INFALLIBLE: pins call this only on routes that answer with JSON;
        // a non-JSON body is a regression reported by the expect message.
        serde_json::from_slice(&self.bytes).expect("response body is JSON")
    }

    fn text(&self) -> String {
        // INFALLIBLE: every pinned body is UTF-8 JSON emitted by res.json;
        // a non-UTF-8 body is a regression named by the expect.
        String::from_utf8(self.bytes.clone()).expect("body is UTF-8")
    }
}

fn build(method: &str, uri: &str, auth: Option<&str>, body: Option<&Value>) -> Request {
    let mut b = Request::builder().method(method).uri(uri);
    if body.is_some() {
        b = b.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(t) = auth {
        // INFALLIBLE: fixed literal bearer tokens parse as header values.
        b = b.header(
            "authorization",
            t.parse::<axum::http::HeaderValue>()
                .expect("literal auth header"),
        );
    }
    // INFALLIBLE: fixed literal request parts cannot fail to build.
    match body {
        Some(j) => b
            .body(Body::from(j.to_string()))
            .expect("build json request"),
        None => b.body(Body::empty()).expect("build empty request"),
    }
}

async fn send(router: &Router, req: Request) -> Reply {
    // INFALLIBLE: in-memory oneshot over an owned body — no transport layer;
    // reading an owned in-memory body cannot fail.
    let res = router
        .clone()
        .oneshot(req)
        .await
        .expect("oneshot in-memory route");
    let status = res.status();
    let headers = res.headers().clone();
    // INFALLIBLE: reading an owned in-memory body cannot fail.
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("read owned body")
        .to_vec();
    Reply {
        status,
        headers,
        bytes,
    }
}

async fn get(router: &Router, uri: &str, auth: Option<&str>) -> Reply {
    send(router, build("GET", uri, auth, None)).await
}

async fn post(router: &Router, uri: &str, auth: Option<&str>, body: &Value) -> Reply {
    send(router, build("POST", uri, auth, Some(body))).await
}

/// String view of a pinned JSON string array (the expect message echoes the
/// offending value's shape when a pin regresses).
fn str_refs(v: &Value) -> Vec<&str> {
    // INFALLIBLE: pins call this only on values their preceding asserts
    // already proved to be arrays of strings.
    v.as_array()
        .expect("value is a JSON array")
        .iter()
        .map(|s| s.as_str().expect("array item is a string"))
        .collect()
}

const SESS: Option<&str> = Some("Bearer tok-session");

// ---------------------------------------------------------------------------
// Tag fixtures
// ---------------------------------------------------------------------------

fn seed_tag_data(conn: &Connection) {
    conn.execute_batch(
        "INSERT INTO oracle_tag_generations (id, source_updated_at, imported_at, active)
         VALUES (7,'2026-01-01',1,1),(8,'2026-01-02',2,0);
         INSERT INTO oracle_tags (generation_id, tag_id, slug, label, description) VALUES
           (7,'t-parent','has-land','Has Land',NULL),
           (7,'t-child','land-fallback','Land Fallback','desc'),
           (7,'t-grand','land-type','Land Type',NULL),
           (7,'t-noise','has-rambly','Has Rambly','noise'),
           (7,'t-untagged','pun-solo','Pun Solo',NULL),
           (8,'t-old','stale-tag','Stale',NULL);
         INSERT INTO oracle_tag_closure (generation_id, ancestor_tag_id, descendant_tag_id) VALUES
           (7,'t-parent','t-parent'),(7,'t-child','t-child'),(7,'t-grand','t-grand'),
           (7,'t-grand','t-parent'),(7,'t-grand','t-child'),(7,'t-parent','t-child'),
           (7,'t-noise','t-noise'),(7,'t-untagged','t-untagged');
         INSERT INTO oracle_tag_assignments (generation_id, tag_id, oracle_id) VALUES
           (7,'t-child','oid-1'),(7,'t-parent','oid-1'),
           (7,'t-child','oid-2'),
           (7,'t-noise','oid-1'),(7,'t-noise','oid-2'),
           (7,'t-untagged','oid-3'),
           (8,'t-old','oid-1');
         INSERT INTO card_cache (id, name) VALUES
           ('mtg-aaaa1111-1111-1111-1111-111111111111','Card One'),
           ('mtg-bbbb2222-2222-2222-2222-222222222222','Card Two'),
           ('mtg-cccc3333-3333-3333-3333-333333333333','Card Three');
         UPDATE card_cache SET oracle_id='oid-1' WHERE id LIKE 'mtg-aaaa%';
         UPDATE card_cache SET oracle_id='oid-2' WHERE id LIKE 'mtg-bbbb%';
         UPDATE card_cache SET oracle_id='oid-3' WHERE id LIKE 'mtg-cccc%';",
    )
    // INFALLIBLE: fixed tag fixtures over the just-applied oracle_tag schema.
    .expect("seed tag fixtures");
}

const C1: &str = "mtg-aaaa1111-1111-1111-1111-111111111111";
const C2: &str = "mtg-bbbb2222-2222-2222-2222-222222222222";
const C3: &str = "mtg-cccc3333-3333-3333-3333-333333333333";

// ---------------------------------------------------------------------------
// GET /api/cards/:id/oracle-tags
// ---------------------------------------------------------------------------

#[tokio::test]
async fn oracle_tags_direct_inherited_and_via() {
    let dir = fixture(tempfile::tempdir());
    let conn = seeded_db(dir.path(), "ct.db");
    seed_tag_data(&conn);
    drop(conn);
    let node = spawn_fake_node().await;
    let router = router_for(
        dir.path().join("ct.db"),
        &["cards_tags"],
        &format!("http://{node}"),
    );

    // oid-1: direct child+parent; grand is inherited via both, deduped rows
    // grouped with via list in (anc.slug, via.slug) order.
    let rep = get(&router, &format!("/api/cards/{C1}/oracle-tags"), SESS).await;
    assert_eq!(rep.status, StatusCode::OK);
    assert_eq!(
        rep.headers["content-type"],
        "application/json; charset=utf-8"
    );
    let v = rep.json();
    assert_eq!(v["ready"], json!(true));
    assert_eq!(v["oracle_id"], json!("oid-1"));
    // Direct tags ordered by slug: has-land, has-rambly, land-fallback.
    // tag_id stripped. NOTE: /oracle-tags has NO noise filter (TAG_NOISE only
    // gates tag-stats), so the fixture's t-noise/has-rambly assignment shows
    // here exactly like Node's cardOracleTags returns it.
    assert_eq!(
        v["tags"],
        json!([
            {"slug":"has-land","label":"Has Land","description":null},
            {"slug":"has-rambly","label":"Has Rambly","description":"noise"},
            {"slug":"land-fallback","label":"Land Fallback","description":"desc"}
        ])
    );
    // Inherited: grand only (parent is direct -> skipped; self rows excluded).
    assert_eq!(
        v["inherited"],
        json!([
            {"slug":"land-type","label":"Land Type","description":null,"via":["has-land","land-fallback"]}
        ])
    );

    // oid-2: direct child only -> parent AND grand inherited with via lists.
    let rep = get(&router, &format!("/api/cards/{C2}/oracle-tags"), SESS).await;
    let v = rep.json();
    assert_eq!(
        v["tags"],
        json!([{"slug":"has-rambly","label":"Has Rambly","description":"noise"},{"slug":"land-fallback","label":"Land Fallback","description":"desc"}])
    );
    assert_eq!(
        v["inherited"],
        json!([
            {"slug":"has-land","label":"Has Land","description":null,"via":["land-fallback"]},
            {"slug":"land-type","label":"Land Type","description":null,"via":["land-fallback"]}
        ])
    );
}

#[tokio::test]
async fn oracle_tags_no_gen_no_oracle_and_fallback() {
    let dir = fixture(tempfile::tempdir());
    let conn = seeded_db(dir.path(), "ct.db");
    seed_tag_data(&conn);
    exec(
        &conn,
        "UPDATE card_cache SET oracle_id=NULL WHERE id LIKE 'mtg-cccc%'",
    );
    drop(conn);
    let node = spawn_fake_node().await;
    let router = router_for(
        dir.path().join("ct.db"),
        &["cards_tags"],
        &format!("http://{node}"),
    );

    // Card without oracle_id -> ready:true, nulls.
    let rep = get(&router, &format!("/api/cards/{C3}/oracle-tags"), SESS).await;
    let v = rep.json();
    assert_eq!(
        v,
        json!({"ready":true,"oracle_id":null,"tags":[],"inherited":[]})
    );

    // ?oracle_id= fallback answers for the same card (query-string decoded).
    let rep = get(
        &router,
        &format!("/api/cards/{C3}/oracle-tags?oracle_id=oid-1&x=1"),
        SESS,
    )
    .await;
    let v = rep.json();
    assert_eq!(v["oracle_id"], json!("oid-1"));
    assert_eq!(v["tags"].as_array().map(Vec::len), Some(3)); // incl. t-noise (no filter here)

    // Unknown card + no fallback -> ready:true nulls (row absent === no id).
    let rep = get(&router, "/api/cards/mtg-nope/oracle-tags", SESS).await;
    let v = rep.json();
    assert_eq!(
        v,
        json!({"ready":true,"oracle_id":null,"tags":[],"inherited":[]})
    );

    // Inactive-only generation -> ready:false.
    let dir2 = fixture(tempfile::tempdir());
    let conn2 = seeded_db(dir2.path(), "ct.db");
    seed_tag_data(&conn2);
    exec(&conn2, "UPDATE oracle_tag_generations SET active = 0");
    drop(conn2);
    let router2 = router_for(
        dir2.path().join("ct.db"),
        &["cards_tags"],
        &format!("http://{node}"),
    );
    let rep = get(&router2, &format!("/api/cards/{C1}/oracle-tags"), SESS).await;
    let v = rep.json();
    assert_eq!(
        v,
        json!({"ready":false,"oracle_id":null,"tags":[],"inherited":[]})
    );
}

#[tokio::test]
async fn oracle_tags_auth_gate_and_proxy() {
    let dir = fixture(tempfile::tempdir());
    let conn = seeded_db(dir.path(), "ct.db");
    seed_tag_data(&conn);
    drop(conn);
    let node = spawn_fake_node().await;
    let router = router_for(
        dir.path().join("ct.db"),
        &["cards_tags"],
        &format!("http://{node}"),
    );

    // No token -> 401, Node's exact body.
    let rep = get(&router, &format!("/api/cards/{C1}/oracle-tags"), None).await;
    assert_eq!(rep.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        rep.text(),
        "{\"error\":\"Access denied. No token provided.\"}"
    );

    // Bad token -> 401 invalid.
    let rep = get(
        &router,
        &format!("/api/cards/{C1}/oracle-tags"),
        Some("Bearer nope"),
    )
    .await;
    assert_eq!(rep.status, StatusCode::UNAUTHORIZED);

    // API keys answer GETs (authenticateToken parity).
    let rep = get(
        &router,
        &format!("/api/cards/{C1}/oracle-tags"),
        Some("Bearer tok-api"),
    )
    .await;
    assert_eq!(rep.status, StatusCode::OK);

    // GET on the POST-only paths is NOT ours -> proxied untouched.
    let rep = get(&router, "/api/cards/role-tags", SESS).await;
    assert_eq!(rep.headers["x-node"], "1");
    let rep = get(&router, "/api/cards/tag-stats", SESS).await;
    assert_eq!(rep.headers["x-node"], "1");

    // #196: no per-group kill switch. An empty `rust_routes` still serves
    // the owned path natively with the same answer as the named group.
    let off = router_for(dir.path().join("ct.db"), &[], &format!("http://{node}"));
    let path = format!("/api/cards/{C1}/oracle-tags");
    let rep_off = get(&off, &path, SESS).await;
    let rep_on = get(&router, &path, SESS).await;
    assert!(rep_off.headers.get("x-node").is_none(), "must stay native");
    assert_eq!(rep_off.status, StatusCode::OK);
    assert_eq!(rep_off.text(), rep_on.text());
}

// ---------------------------------------------------------------------------
// POST /api/cards/role-tags
// ---------------------------------------------------------------------------

#[tokio::test]
async fn role_tags_groups_by_card() {
    let dir = fixture(tempfile::tempdir());
    let conn = seeded_db(dir.path(), "ct.db");
    seed_tag_data(&conn);
    drop(conn);
    let node = spawn_fake_node().await;
    let router = router_for(
        dir.path().join("ct.db"),
        &["cards_tags"],
        &format!("http://{node}"),
    );

    let rep = post(
        &router,
        "/api/cards/role-tags",
        SESS,
        &json!({"ids":[C1,C2,C1,C3,7,"  "],"slugs":["land-type","land-fallback","land-type"]}),
    )
    .await;
    assert_eq!(rep.status, StatusCode::OK);
    // c1 carries both slugs (direct parent/child + inherited grand);
    // c2 carries both too (child direct, parent+grand inherited);
    // c3 (pun-solo only) has neither -> absent from the map entirely.
    // Distinct rows come in card_cache id order (cc.id drives the plan).
    let v = rep.json();
    assert_eq!(v["ready"], json!(true));
    // INFALLIBLE: the ready:true assert above pins the grouped-map reply.
    let tags = v["tags"].as_object().expect("tags is a JSON object");
    let c1 = str_refs(&tags[C1]);
    let c2 = str_refs(&tags[C2]);
    assert!(
        c1.contains(&"land-type") && c1.contains(&"land-fallback"),
        "{c1:?}"
    );
    assert!(
        c2.contains(&"land-type") && c2.contains(&"land-fallback"),
        "{c2:?}"
    );
    assert!(!tags.contains_key(C3));
}

#[tokio::test]
async fn role_tags_validation_and_ready_false() {
    let dir = fixture(tempfile::tempdir());
    let conn = seeded_db(dir.path(), "ct.db");
    seed_tag_data(&conn);
    drop(conn);
    let node = spawn_fake_node().await;
    let router = router_for(
        dir.path().join("ct.db"),
        &["cards_tags"],
        &format!("http://{node}"),
    );

    let bad = |body: Value| {
        let router = router.clone();
        async move {
            let rep = post(&router, "/api/cards/role-tags", SESS, &body).await;
            assert_eq!(rep.status, StatusCode::BAD_REQUEST);
            assert_eq!(
                rep.text(),
                "{\"error\":\"ids (1-1000) and slugs (1-100) are required\"}"
            );
        }
    };
    bad(json!({"ids":[],"slugs":["a"]})).await;
    bad(json!({"ids":[C1],"slugs":[]})).await;
    bad(json!({"ids":[7,8],"slugs":["a"]})).await; // non-strings filtered => empty
    bad(json!({"ids":[C1],"slugs":(0..101).map(|i| format!("s{i}")).collect::<Vec<_>>()})).await;
    bad(json!({"ids":(0..1001).map(|i| format!("id{i}")).collect::<Vec<_>>(),"slugs":["a"]})).await;
    bad(json!({})).await;

    // The GLOBAL app.use('/api', authenticateToken) gate runs before the
    // route body (server.js:430): a bad-shape request without a token
    // answers 401, not 400. (Parse failures still outrank auth — that is the
    // express.json middleware ahead of the gate, covered by the Invalid arm.)
    let rep = post(
        &router,
        "/api/cards/role-tags",
        None,
        &json!({"ids":[],"slugs":[]}),
    )
    .await;
    assert_eq!(rep.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        rep.text(),
        "{\"error\":\"Access denied. No token provided.\"}"
    );

    // Valid shape, no token -> 401.
    let rep = post(
        &router,
        "/api/cards/role-tags",
        None,
        &json!({"ids":[C1],"slugs":["land-type"]}),
    )
    .await;
    assert_eq!(rep.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        rep.text(),
        "{\"error\":\"Access denied. No token provided.\"}"
    );

    // API keys are GET-only: middleware/auth.js answers 403 with its own
    // message (NOT the 401 a bad token gets).
    let rep = post(
        &router,
        "/api/cards/role-tags",
        Some("Bearer tok-api"),
        &json!({"ids":[C1],"slugs":["land-type"]}),
    )
    .await;
    assert_eq!(rep.status, StatusCode::FORBIDDEN);
    assert_eq!(
        rep.text(),
        "{\"error\":\"API keys are read-only. Use a login session for this request.\"}"
    );

    role_tags_ready_false(node).await;
}

/// Second half of `role_tags_validation_and_ready_false`: no active generation.
#[expect(
    clippy::missing_assert_message,
    reason = "integration-test helper: the #[test]-scope assert allowlist does not reach helpers; the fn name identifies the twin arm"
)]
async fn role_tags_ready_false(node: SocketAddr) {
    // No active generation -> {ready:false, tags:{}}.
    let dir2 = fixture(tempfile::tempdir());
    let conn2 = seeded_db(dir2.path(), "ct.db");
    seed_tag_data(&conn2);
    exec(&conn2, "DELETE FROM oracle_tag_generations");
    drop(conn2);
    let router2 = router_for(
        dir2.path().join("ct.db"),
        &["cards_tags"],
        &format!("http://{node}"),
    );
    let rep = post(
        &router2,
        "/api/cards/role-tags",
        SESS,
        &json!({"ids":[C1],"slugs":["land-type"]}),
    )
    .await;
    let v = rep.json();
    assert_eq!(v, json!({"ready":false,"tags":{}}));
}

// ---------------------------------------------------------------------------
// POST /api/cards/tag-stats
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tag_stats_filters_ranks_and_caps() {
    let dir = fixture(tempfile::tempdir());
    let conn = seeded_db(dir.path(), "ct.db");
    seed_tag_data(&conn);
    drop(conn);
    let node = spawn_fake_node().await;
    let router = router_for(
        dir.path().join("ct.db"),
        &["cards_tags"],
        &format!("http://{node}"),
    );

    // c1+c2 share has-land (noise: has-) and land-fallback (direct on both);
    // land-type (grand) is inherited for both; has-rambly noise; pun-solo
    // only c3 (<2 cards). Expected: land-fallback and land-type, both 2
    // cards, slug-ordered tie-break; noise dropped.
    let rep = post(
        &router,
        "/api/cards/tag-stats",
        SESS,
        &json!({"ids":[C1,C2,C3]}),
    )
    .await;
    let v = rep.json();
    assert_eq!(v["ready"], json!(true));
    // INFALLIBLE: the ready:true assert above pins the array reply shape.
    let tags = v["tags"].as_array().expect("tags is a JSON array");
    // INFALLIBLE: emitted tag rows always carry string slugs.
    let slugs: Vec<&str> = tags
        .iter()
        .map(|t| t["slug"].as_str().expect("slug is a string"))
        .collect();
    assert_eq!(slugs, vec!["land-fallback", "land-type"]);
    assert_eq!(tags[0]["label"], json!("Land Fallback"));
    assert_eq!(tags[0]["cards"].as_array().map(Vec::len), Some(2));

    // Single card -> every tag under the >=2 bar.
    let rep = post(&router, "/api/cards/tag-stats", SESS, &json!({"ids":[C1]})).await;
    let v = rep.json();
    assert_eq!(v["tags"], json!([]));

    // Validation + auth ordering mirrors role-tags: the global /api gate
    // answers 401 before the route's 400 shape check.
    let rep = post(&router, "/api/cards/tag-stats", None, &json!({"ids":[]})).await;
    assert_eq!(rep.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        rep.text(),
        "{\"error\":\"Access denied. No token provided.\"}"
    );
    let rep = post(&router, "/api/cards/tag-stats", None, &json!({"ids":[C1]})).await;
    assert_eq!(rep.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn tag_stats_null_label_falls_back_to_slug() {
    let dir = fixture(tempfile::tempdir());
    let conn = seeded_db(dir.path(), "ct.db");
    seed_tag_data(&conn);
    // A shared, non-noise tag with NULL label: only land-type has NULL label
    // already; assert its emitted label equals its slug ('Land Type' set, so
    // null out the other shared tag instead).
    exec(
        &conn,
        "UPDATE oracle_tags SET label = NULL WHERE slug = 'land-fallback'",
    );
    drop(conn);
    let node = spawn_fake_node().await;
    let router = router_for(
        dir.path().join("ct.db"),
        &["cards_tags"],
        &format!("http://{node}"),
    );
    let rep = post(
        &router,
        "/api/cards/tag-stats",
        SESS,
        &json!({"ids":[C1,C2]}),
    )
    .await;
    let v = rep.json();
    // INFALLIBLE: the route always answers tag-stats with an array body.
    let tags = v["tags"].as_array().expect("tags is a JSON array");
    let lf = find_tag(tags, "land-fallback");
    assert_eq!(lf["label"], json!("land-fallback"), "label || slug parity");
}

// ---------------------------------------------------------------------------
// GET /api/cards/:id/oracle
// ---------------------------------------------------------------------------

#[tokio::test]
async fn oracle_cached_row_paths() {
    let dir = fixture(tempfile::tempdir());
    seed_oracle_rows(dir.path());
    let node = spawn_fake_node().await;
    let router = router_for(
        dir.path().join("ct.db"),
        &["cards_tags"],
        &format!("http://{node}"),
    );

    // Cached text + faces passthrough (parsed JSON), byte-exact key order.
    let rep = get(
        &router,
        "/api/cards/mtg-dddd4444-4444-4444-4444-444444444444/oracle",
        SESS,
    )
    .await;
    assert_eq!(rep.status, StatusCode::OK);
    assert_eq!(
        rep.text(),
        "{\"oracle_text\":\"hello world\",\"faces\":[{\"name\":\"A\",\"mana_cost\":\"\",\"type_line\":\"T\",\"oracle_text\":\"x\"}]}"
    );

    // Unparseable faces JSON -> faces null (Node try/catch).
    let rep = get(
        &router,
        "/api/cards/mtg-eeee5555-5555-5555-5555-555555555555/oracle",
        SESS,
    )
    .await;
    assert_eq!(rep.text(), "{\"oracle_text\":\"text\",\"faces\":null}");
}

/// Seed the /oracle cached-row fixtures into a fresh tempdir db.
fn seed_oracle_rows(dir: &std::path::Path) {
    let conn = seeded_db(dir, "ct.db");
    exec(&conn, "INSERT INTO card_cache (id, name, oracle_text, oracle_faces) VALUES ('mtg-dddd4444-4444-4444-4444-444444444444','Texted','hello world','[{\"name\":\"A\",\"mana_cost\":\"\",\"type_line\":\"T\",\"oracle_text\":\"x\"}]'), ('mtg-eeee5555-5555-5555-5555-555555555555','BrokenFaces','text','{not json'), ('mtg-ffff6666-6666-6666-6666-666666666666','NullText',NULL,NULL)");
    // A non-mtg id row (local/custom card): never fetches.
    exec(
        &conn,
        "INSERT INTO card_cache (id, name, oracle_text) VALUES ('custom-1','Custom',NULL)",
    );
    drop(conn);
}

#[tokio::test]
async fn oracle_empty_shape_404_and_auth_gate() {
    let dir = fixture(tempfile::tempdir());
    seed_oracle_rows(dir.path());
    let node = spawn_fake_node().await;
    let router = router_for(
        dir.path().join("ct.db"),
        &["cards_tags"],
        &format!("http://{node}"),
    );

    // Non-mtg row answers the empty shape without touching the wire, and
    // unknown ids 404.
    let rep = get(&router, "/api/cards/custom-1/oracle", SESS).await;
    assert_eq!(rep.text(), "{\"oracle_text\":\"\",\"faces\":null}");

    let rep = get(&router, "/api/cards/custom-missing/oracle", SESS).await;
    assert_eq!(rep.status, StatusCode::NOT_FOUND);
    assert_eq!(rep.text(), "{\"error\":\"Card not found\"}");

    // Auth gate.
    let rep = get(
        &router,
        "/api/cards/mtg-dddd4444-4444-4444-4444-444444444444/oracle",
        None,
    )
    .await;
    assert_eq!(rep.status, StatusCode::UNAUTHORIZED);
}

struct FetchMock {
    addr: SocketAddr,
    hits: Arc<std::sync::Mutex<Vec<String>>>,
}

// The reply is computed synchronously; `async` here only satisfies the axum
// Handler shape used from spawn_card_mock's fallback closure.
#[expect(
    clippy::unused_async,
    reason = "axum Handler shape; body has no awaits"
)]
async fn card_mock_reply(
    hits: Arc<std::sync::Mutex<Vec<String>>>,
    st: Arc<std::sync::Mutex<Option<u16>>>,
    cd: Arc<std::sync::Mutex<Option<Value>>>,
    req: Request,
) -> Response {
    let path = req.uri().path().to_string();
    mock_state(&hits).push(format!("{} {path}", req.method()));
    let code = mock_state(&st).unwrap_or(200);
    let body = mock_state(&cd).clone();
    // INFALLIBLE: the pins pass 200/404/500 (or None -> 200) as mock codes.
    let status = StatusCode::from_u16(code).expect("pinned mock status is a valid http code");
    match body {
        Some(j) => (status, axum::Json(j)).into_response(),
        None => (status, axum::Json(json!({"object":"error"}))).into_response(),
    }
}

async fn spawn_card_mock(card: Option<Value>, status: Option<u16>) -> FetchMock {
    let hits: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let st: Arc<std::sync::Mutex<Option<u16>>> = Arc::new(std::sync::Mutex::new(status));
    let cd: Arc<std::sync::Mutex<Option<Value>>> = Arc::new(std::sync::Mutex::new(card));
    let hits_report = Arc::clone(&hits);
    let router = Router::new().fallback(move |req: Request| {
        let hits = Arc::clone(&hits);
        let st = Arc::clone(&st);
        let cd = Arc::clone(&cd);
        card_mock_reply(hits, st, cd, req)
    });
    let l = fixture(tokio::net::TcpListener::bind("127.0.0.1:0").await);
    let addr = fixture(l.local_addr());
    tokio::spawn(async move {
        fixture(axum::serve(l, router).await);
    });
    FetchMock {
        addr,
        hits: hits_report,
    }
}

/// Fire a GET at /api/cards/<id>/oracle against a scry mock at `addr`.
async fn oracle_get(
    dir: &std::path::Path,
    node: &SocketAddr,
    mock_addr: SocketAddr,
    id: &str,
) -> Reply {
    let scry = Scry::new(ScryEnv {
        local: false,
        local_url: format!("http://{mock_addr}"),
        base_url: format!("http://{mock_addr}"),
        gap_scale: 0.0,
    });
    let router = router_for_scry(
        dir.join("ct.db"),
        &["cards_tags"],
        &format!("http://{node}"),
        scry,
    );
    get(&router, &format!("/api/cards/{id}/oracle"), SESS).await
}

#[tokio::test]
async fn oracle_legacy_row_fetch_backfills_rules_columns() {
    let dir = fixture(tempfile::tempdir());
    let conn = seeded_db(dir.path(), "ct.db");
    exec(
        &conn,
        "INSERT INTO card_cache (id, name, oracle_text, oracle_faces, price_normal) VALUES
         ('mtg-99999999-9999-9999-9999-999999999999','Legacy',NULL,NULL,1.5)",
    );
    drop(conn);
    let node = spawn_fake_node().await;
    let mock = spawn_card_mock(
        Some(json!({
            "id": "99999999-9999-9999-9999-999999999999",
            "name": "Legacy",
            "oracle_text": "Draw a card.",
            "card_faces": [
                {"name":"A","mana_cost":"{W}","type_line":"Creature","oracle_text":"first"},
                {"name":"B","mana_cost":"","type_line":"Instant","oracle_text":"second"}
            ]
        })),
        None,
    )
    .await;
    let rep = oracle_get(
        dir.path(),
        &node,
        mock.addr,
        "mtg-99999999-9999-9999-9999-999999999999",
    )
    .await;
    assert_eq!(rep.status, StatusCode::OK);
    let v = rep.json();
    assert_eq!(v["oracle_text"], json!("Draw a card."));
    // oracleFields join fallback: top-level text wins (raw oracle_text set).
    // faces come from the >1 card_faces projection.
    // INFALLIBLE: the ok reply above pins a multi-face projection body.
    let faces = v["faces"].as_array().expect("faces is a JSON array");
    assert_eq!(faces.len(), 2);
    assert_eq!(faces[1]["oracle_text"], json!("second"));

    // Wire: exactly one GET to /cards/<uuid>.
    let hits = mock_state(&mock.hits).clone();
    assert_eq!(
        hits,
        vec!["GET /cards/99999999-9999-9999-9999-999999999999"]
    );

    // Rules-text-only backfill; prices untouched.
    // INFALLIBLE: the harness db exists post-request and the fixed SELECT
    // over the fixture schema always yields the seeded row.
    let conn = Connection::open(dir.path().join("ct.db")).expect("open harness sqlite db");
    let (text, faces_json, price): (Option<String>, Option<String>, Option<f64>) = conn
        .query_row(
            "SELECT oracle_text, oracle_faces, price_normal FROM card_cache WHERE id LIKE 'mtg-9999%'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        // INFALLIBLE: single-row SELECT over the row just backfilled.
        .expect("read back the backfilled row");
    assert_eq!(text.as_deref(), Some("Draw a card."));
    assert!(faces_json.as_deref().is_some_and(|f| f.contains("second")));
    assert_eq!(price, Some(1.5));
}

#[tokio::test]
async fn oracle_fetch_404_and_error_ladder() {
    let dir = fixture(tempfile::tempdir());
    let conn = seeded_db(dir.path(), "ct.db");
    exec(
        &conn,
        "INSERT INTO card_cache (id, name, oracle_text) VALUES
         ('mtg-88888888-8888-8888-8888-888888888888','Gone',NULL)",
    );
    drop(conn);
    let node = spawn_fake_node().await;

    // 404 from Scryfall -> 404 Card not found.
    let mock = spawn_card_mock(None, Some(404)).await;
    let rep = oracle_get(
        dir.path(),
        &node,
        mock.addr,
        "mtg-88888888-8888-8888-8888-888888888888",
    )
    .await;
    assert_eq!(rep.status, StatusCode::NOT_FOUND);
    assert_eq!(rep.text(), "{\"error\":\"Card not found\"}");

    // 5xx -> 502 Could not load rules text.
    let mock = spawn_card_mock(None, Some(500)).await;
    let rep = oracle_get(
        dir.path(),
        &node,
        mock.addr,
        "mtg-88888888-8888-8888-8888-888888888888",
    )
    .await;
    assert_eq!(rep.status, StatusCode::BAD_GATEWAY);
    assert_eq!(rep.text(), "{\"error\":\"Could not load rules text\"}");
}
