//! Path-level tests for the iter-27 groups: `search_history`
//! (GET/POST/DELETE /api/search-history) and `shared`
//! (public GET /api/shared/:token).
//!
//! Live byte-vs-Node equality is bench/parity.mjs (shx_*/shrd_* cases,
//! including the cross-side deflate-raw read-back). These tests pin the
//! contract locally: kill-switch proxying, the auth gate (401/403), the
//! parse-before-auth ORDER (malformed JSON POST answers 500 without a
//! token), the merge/dedupe/sort rules, blob persistence readable
//! independently, `Express` default `ETag` 304 replay, and the shared route's
//! key order / proxy-rarity / stats fold / qs quirks on a deterministic
//! fixture.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;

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
use serde_json::json;
use serde_json::Value;
use tower::ServiceExt;

async fn spawn_fake_node() -> SocketAddr {
    let echo = any(|req: Request| async move {
        let (parts, body) = req.into_parts();
        // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
        let body = axum::body::to_bytes(body, usize::MAX).await.expect("response body collects");
        let mut out = HeaderMap::new();
        out.insert(HeaderName::from_static("x-node"), HeaderValue::from_static("1"));
        // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
        let path_and_query = parts.uri.path_and_query().expect("test request has path_and_query");
        // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
        (
            StatusCode::OK,
            out,
            axum::Json(json!({
                "method": parts.method.as_str(),
                "pq": path_and_query.as_str(),
                "body": String::from_utf8_lossy(&body),
            })),
        )
            .into_response()
    });
    let health = axum::routing::get(|| async { (StatusCode::OK, axum::Json(json!({"status":"ok"}))) });
    let r = Router::new().route("/api/health", health).fallback(echo);
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("ephemeral loopback bind");
    let addr = l.local_addr().expect("listener has a local addr");
    tokio::spawn(async move { axum::serve(l, r).await.expect("mock server serves") });
    addr
}

fn seeded_db(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let conn = Connection::open(&path).expect("test db opens");
    conn.execute_batch(include_str!("schema_fixture.sql")).expect("test SQL runs");
    conn.execute_batch(
        "CREATE TABLE search_history (
            user_id INTEGER PRIMARY KEY,
            data BLOB NOT NULL,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
         );
         INSERT INTO users (id, username, password_hash, role, share_token, share_enabled, api_key)
           VALUES (1,'u1','x','member','tok-public',1,NULL),
                  (2,'u2','x','member','tok-off',0,'k59'),
                  (3,'u3','x','member','tok-empty',1,NULL);
         INSERT INTO sessions (token, user_id, expires_at) VALUES ('sess-1', 1, '2099-01-01 00:00:00');
         INSERT INTO card_cache (id,name,supertype,subtypes,types,rarity,set_id,set_name,number,image_url,price_trend,price_normal,price_holofoil,price_estimated)
           VALUES ('c-holo','Holo Card','Creature','[\"Bird\"]','[\"Creature\",\"Bird\"]','Rare','who','Doctor Who','57',null,0.32,0.32,3.91,0),
                  ('c-norm','Norm Card','Creature','[\"Cat\"]','[\"Creature\",\"Cat\"]','Common','dmu','Dominaria','43',null,0.12,0.12,0.10,0),
                  ('c-null','Null Card',null,null,null,null,null,null,null,null,null,null,null,0);
         -- added_at DESC order: holo(2x, trade=0), norm(1x trade=1), norm-proxy(3x), null-price
         INSERT INTO collection (id,card_id,quantity,condition,printing,language,added_at,is_trade,user_id,is_proxy)
           VALUES (1,'c-holo',2,'Near Mint','Holofoil','English','2026-01-04 10:00:00',0,1,0),
                  (2,'c-norm',1,'Lightly Played','Normal','English','2026-01-03 10:00:00',1,1,0),
                  (3,'c-norm',3,'Near Mint','Normal','Japanese','2026-01-02 10:00:00',0,1,1),
                  (4,'c-null',4,'Near Mint','Normal','English','2026-01-01 10:00:00',0,1,0);
         INSERT INTO collection_read_revision (id, revision) VALUES (1, 1);
         INSERT OR IGNORE INTO deck_list_revision (id, revision) VALUES (1, 0);
         INSERT OR IGNORE INTO stats_aux_revision (id, revision) VALUES (1, 0);",
    )
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    .expect("test SQL runs");
    path
}

fn router_for(db_path: PathBuf, routes: &[&str], upstream: &str) -> Router {
    let cfg = Config {
        // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
        bind: "127.0.0.1:0".parse().expect("static test value parses"),
        node_upstream: upstream.to_string(),
        static_dir: None,
        rust_routes: routes.iter().copied().map(str::to_string).collect::<BTreeSet<_>>(),
        db_path: Some(db_path),
        sidecar_url: None,
    };
    app(AppState::new(cfg))
}

async fn request(r: &Router, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut rb = Request::builder().method(method).uri(path);
    for &(name, value) in headers {
        rb = rb.header(name, value);
    }
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let req = rb.body(Body::from(body.unwrap_or("").to_string())).expect("test request builds");
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let resp = r.clone().oneshot(req).await.expect("router answers");
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("response body collects").to_vec();
    (status, resp_headers, bytes)
}

fn json_body(b: &[u8]) -> Value {
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    serde_json::from_slice(b).expect("body is valid JSON")
}

const AUTH: [(&str, &str); 1] = [("authorization", "Bearer sess-1")];
const JSON_CT: [(&str, &str); 2] = [("authorization", "Bearer sess-1"), ("content-type", "application/json")];

/// Node's serialize, independently reproduced for blob verification.
fn raw_inflate(blob: &[u8]) -> String {
    use flate2::{Decompress, FlushDecompress, Status};
    let mut d = Decompress::new(false);
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let mut pos = 0usize;
    loop {
        let (in0, out0) = (d.total_in() as usize, d.total_out() as usize);
        // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
        let status = d.decompress(&blob[pos..], &mut buf, FlushDecompress::Finish).expect("decompress progresses");
        let (in1, out1) = (d.total_in() as usize, d.total_out() as usize);
        out.extend_from_slice(&buf[..out1 - out0]);
        pos += in1 - in0;
        if status == Status::StreamEnd {
            break;
        }
        assert!(!(in1 == in0 && out1 == out0), "stalled");
    }
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    String::from_utf8(out).expect("body is UTF-8")
}

#[tokio::test]
async fn kill_switch_proxies_everything_untouched() {
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let dir = tempfile::tempdir().expect("tempdir sandbox");
    let upstream = spawn_fake_node().await;
    let r = router_for(seeded_db(dir.path(), "ks.db"), &[], &format!("http://{upstream}"));
    let (status, headers, body) = request(&r, "GET", "/api/search-history", &AUTH, None).await;
    assert_eq!(status, StatusCode::OK, "{:?} vs {:?}", status, StatusCode::OK);
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    assert_eq!(headers.get("x-node").expect("header present"), "1", "{:?} vs {:?}", headers.get("x-node").expect("header present"), "1");
    assert_eq!(json_body(&body)["pq"], "/api/search-history", "{:?} vs {:?}", json_body(&body)["pq"], "/api/search-history");
    let (status, headers, _) = request(&r, "GET", "/api/shared/tok-public", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{:?} vs {:?}", status, StatusCode::OK);
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    assert_eq!(headers.get("x-node").expect("header present"), "1", "{:?} vs {:?}", headers.get("x-node").expect("header present"), "1");
}

#[tokio::test]
async fn auth_gate_and_parse_order() {
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let dir = tempfile::tempdir().expect("tempdir sandbox");
    let upstream = spawn_fake_node().await;
    let r = router_for(seeded_db(dir.path(), "auth.db"), &["search_history"], &format!("http://{upstream}"));

    // No token -> 401 body from middleware/auth.js twin.
    let (status, _, body) = request(&r, "GET", "/api/search-history", &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{:?} vs {:?}", status, StatusCode::UNAUTHORIZED);
    assert_eq!(json_body(&body), json!({ "error": "Access denied. No token provided." }), "{:?} vs {:?}", json_body(&body), json!({ "error": "Access denied. No token provided." }));

    // Malformed JSON POST WITHOUT a token still answers 500 (body-parser
    // threw above the gate) — proves the parse/auth order.
    let (status, _, body) = request(&r, "POST", "/api/search-history", &[("content-type", "application/json")], Some("{oops")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{:?} vs {:?}", status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(json_body(&body), json!({ "error": "Internal server error" }), "{:?} vs {:?}", json_body(&body), json!({ "error": "Internal server error" }));

    // API key (GET-only credential) on POST -> 403.
    let (status, _, body) = request(
        &r,
        "POST",
        "/api/search-history",
        &[("authorization", "Bearer k59"), ("content-type", "application/json")],
        Some("{\"q\":\"x\"}"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{:?} vs {:?}", status, StatusCode::FORBIDDEN);
    assert_eq!(json_body(&body), json!({ "error": "API keys are read-only. Use a login session for this request." }), "{:?} vs {:?}", json_body(&body), json!({ "error": "API keys are read-only. Use a login session for this request." }));

    // Trailing slash is NOT owned -> proxied (Express loose-match policy).
    let (status, headers, _) = request(&r, "GET", "/api/search-history/", &AUTH, None).await;
    assert_eq!(status, StatusCode::OK, "{:?} vs {:?}", status, StatusCode::OK);
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    assert_eq!(headers.get("x-node").expect("header present"), "1", "{:?} vs {:?}", headers.get("x-node").expect("header present"), "1");

    // PUT is not routed -> proxied.
    let (_status, headers, _) = request(&r, "PUT", "/api/search-history", &AUTH, None).await;
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    assert_eq!(headers.get("x-node").expect("header present"), "1", "{:?} vs {:?}", headers.get("x-node").expect("header present"), "1");
}

/// The persisted blob must be raw deflate (no zlib header) holding the
/// [[q, at]] JSON, decodable independently — Node's inflateRaw twin.
fn assert_persisted_blob_is_raw_deflate_raw(db: &Path) {
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let conn = Connection::open(db).expect("test db opens");
    let blob: Vec<u8> = conn
        .query_row("SELECT data FROM search_history WHERE user_id = 1", [], |row| row.get(0))
        // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
        .expect("test query runs");
    assert_ne!(blob[0], 0x78, "zlib header on a deflateRaw blob");
    assert_eq!(
            raw_inflate(&blob),
            r#"[["emoji 🧪",1760000002],["spaced",1760000001],["delta force",1760000000]]"#,
            "{:?} vs {:?}", raw_inflate(&blob), r#"[["emoji 🧪",1760000002],["spaced",1760000001],["delta force",1760000000]]"#,
        );
}

/// GET mirrors the merged POST body; `ETag` replay answers a bodyless 304;
/// a request Cache-Control 'no-cache, must-revalidate' disables the 304
/// (Node answers the full 200 — verified against fresh@0.5.2 regex).
async fn assert_get_mirrors_post_with_etag_replay(r: &Router) {
    let (status, headers, body) = request(r, "GET", "/api/search-history", &AUTH, None).await;
    assert_eq!(status, StatusCode::OK, "{:?} vs {:?}", status, StatusCode::OK);
    assert_eq!(
            String::from_utf8_lossy(&body),
            r#"[{"q":"emoji 🧪","at":1760000002000},{"q":"spaced","at":1760000001000},{"q":"delta force","at":1760000000000}]"#,
            "{:?} vs {:?}", String::from_utf8_lossy(&body), r#"[{"q":"emoji 🧪","at":1760000002000},{"q":"spaced","at":1760000001000},{"q":"delta force","at":1760000000000}]"#,
        );
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let tag = headers.get(header::ETAG).expect("header present").clone();
    let (status, _, body) = request(
        r,
        "GET",
        "/api/search-history",
        // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
        &[("authorization", "Bearer sess-1"), ("if-none-match", tag.to_str().expect("header value is ASCII"))],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED, "{:?} vs {:?}", status, StatusCode::NOT_MODIFIED);
    assert_eq!(body.len(), 0, "{:?} vs {:?}", body.len(), 0);
    let (status, _, body) = request(
        r,
        "GET",
        "/api/search-history",
        &[
            ("authorization", "Bearer sess-1"),
            // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
            ("if-none-match", tag.to_str().expect("header value is ASCII")),
            ("cache-control", "no-cache, must-revalidate"),
        ],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{:?} vs {:?}", status, StatusCode::OK);
    assert_ne!(body.len(), 0, "{:?} vs {:?}", body.len(), 0);
}

/// DELETE one entry, then clear via `{}` body, then clear via no body.
async fn assert_delete_then_clear(r: &Router) {
    let (status, _, body) = request(r, "DELETE", "/api/search-history", &JSON_CT, Some("{\"q\":\"spaced\"}")).await;
    assert_eq!(status, StatusCode::OK, "{:?} vs {:?}", status, StatusCode::OK);
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let remaining: Vec<Value> = serde_json::from_slice(&body).expect("body is valid JSON");
    assert_eq!(remaining.iter().filter(|entry| entry["q"] == "spaced").count(), 0, "{:?} vs {:?}", remaining.iter().filter(|entry| entry["q"] == "spaced").count(), 0);
    assert_eq!(remaining.len(), 2, "{:?} vs {:?}", remaining.len(), 2);
    let (status, _, body) = request(r, "DELETE", "/api/search-history", &JSON_CT, Some("{}")).await;
    assert_eq!(status, StatusCode::OK, "{:?} vs {:?}", status, StatusCode::OK);
    assert_eq!(&body[..], b"[]", "{:?} vs {:?}", &body[..], b"[]");
    let (status, _, body) = request(r, "DELETE", "/api/search-history", &AUTH, None).await; // no body -> {} -> clear
    assert_eq!(status, StatusCode::OK, "{:?} vs {:?}", status, StatusCode::OK);
    assert_eq!(&body[..], b"[]", "{:?} vs {:?}", &body[..], b"[]");
}

#[tokio::test]
async fn post_merge_persists_and_replays_via_get() {
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let dir = tempfile::tempdir().expect("tempdir sandbox");
    let upstream = spawn_fake_node().await;
    let db = seeded_db(dir.path(), "post.db");
    let r = router_for(db.clone(), &["search_history"], &format!("http://{upstream}"));

    // 400: nothing survives cleaning.
    let (status, _, body) = request(&r, "POST", "/api/search-history", &JSON_CT, Some("{\"items\":[{\"q\":\"  \"},{}]}")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{:?} vs {:?}", status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body), json!({ "error": "q is required" }), "{:?} vs {:?}", json_body(&body), json!({ "error": "q is required" }));

    // Deterministic import: dedupe max-at wins, trim, empty filtered,
    // string at via Number(), stable sort desc.
    let items = json!({"items":[
        {"q":"delta force","at":1_760_000_000_000.0},
        {"q":"  spaced  ","at":1_760_000_001_000.0},
        {"q":"delta force","at":1_759_999_999_000.0},
        {"q":"   "},
        {"q":"emoji 🧪","at":"1760000002500"}
    ]});
    let (status, headers, body) = request(&r, "POST", "/api/search-history", &JSON_CT, Some(&items.to_string())).await;
    assert_eq!(status, StatusCode::OK, "{:?} vs {:?}", status, StatusCode::OK);
    assert_eq!(
            String::from_utf8_lossy(&body),
            r#"[{"q":"emoji 🧪","at":1760000002000},{"q":"spaced","at":1760000001000},{"q":"delta force","at":1760000000000}]"#,
            "{:?} vs {:?}", String::from_utf8_lossy(&body), r#"[{"q":"emoji 🧪","at":1760000002000},{"q":"spaced","at":1760000001000},{"q":"delta force","at":1760000000000}]"#,
        );
    // Express default body ETag on the write response.
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    assert_eq!(headers.get(header::ETAG).expect("header present").to_str().expect("header value is ASCII"), body_etag(&body), "{:?} vs {:?}", headers.get(header::ETAG).expect("header present").to_str().expect("header value is ASCII"), body_etag(&body));

    assert_persisted_blob_is_raw_deflate_raw(&db);
    assert_get_mirrors_post_with_etag_replay(&r).await;

    // A second add merges through the persisted blob (dedupe keeps the
    // newer at; sort stays descending).
    let (status, _, body) = request(&r, "POST", "/api/search-history", &JSON_CT, Some("{\"q\":\" delta force \"}")).await;
    assert_eq!(status, StatusCode::OK, "{:?} vs {:?}", status, StatusCode::OK);
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let merged: Vec<Value> = serde_json::from_slice(&body).expect("body is valid JSON");
    assert_eq!(merged[0]["q"], "delta force", "{:?} vs {:?}", merged[0]["q"], "delta force"); // moved to top (at = now)
    assert_eq!(merged.len(), 3, "{:?} vs {:?}", merged.len(), 3);

    assert_delete_then_clear(&r).await;
}

/// Key order on a formatted row, proxy copy rules, and JSON array decoding
/// of the shared collection payload's first four entries.
fn assert_public_collection_shape(v: &Value) {
    // Key order on a formatted row: SELECT order, base_rarity appended at
    // apply time, color_identity last; price_trend overwritten in place.
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let keys: Vec<&String> = v["collection"][0].as_object().expect("response JSON has the asserted shape").keys().collect();
    assert_eq!(
            keys,
            vec![
            "entry_id", "card_id", "quantity", "condition", "printing", "language", "added_at",
            "is_trade", "is_proxy", "name", "printed_name", "supertype", "subtypes", "types",
            "rarity", "set_id", "set_name", "number", "image_url", "price_trend", "price_normal",
            "price_holofoil", "price_estimated", "base_rarity", "color_identity"
        ],
            "{:?} vs {:?}", keys, vec![
            "entry_id", "card_id", "quantity", "condition", "printing", "language", "added_at",
            "is_trade", "is_proxy", "name", "printed_name", "supertype", "subtypes", "types",
            "rarity", "set_id", "set_name", "number", "image_url", "price_trend", "price_normal",
            "price_holofoil", "price_estimated", "base_rarity", "color_identity"
        ],
        );
    assert_eq!(v["collection"][0]["price_trend"], 3.91, "{:?} vs {:?}", v["collection"][0]["price_trend"], 3.91); // Holofoil branch
    assert_eq!(v["collection"][1]["printing"], "Normal", "{:?} vs {:?}", v["collection"][1]["printing"], "Normal");
    assert_eq!(v["collection"][2]["rarity"], "Proxy", "{:?} vs {:?}", v["collection"][2]["rarity"], "Proxy"); // proxy copy
    assert_eq!(v["collection"][2]["base_rarity"], "Common", "{:?} vs {:?}", v["collection"][2]["base_rarity"], "Common");
    assert_eq!(v["collection"][2]["price_trend"], 0, "{:?} vs {:?}", v["collection"][2]["price_trend"], 0); // proxy worth nothing
    assert_eq!(v["collection"][3]["price_trend"], 0, "{:?} vs {:?}", v["collection"][3]["price_trend"], 0); // all-null prices
    assert_eq!(v["collection"][0]["subtypes"], json!(["Bird"]), "{:?} vs {:?}", v["collection"][0]["subtypes"], json!(["Bird"]));
    assert_eq!(v["collection"][0]["color_identity"], json!([]), "{:?} vs {:?}", v["collection"][0]["color_identity"], json!([]));
}

/// Stats fold over rows in `added_at` DESC order, insertion-ordered keys.
fn assert_public_stats_shape(v: &Value) {
    // totalCards 2+1+3+4=10; value 2*3.91 + 1*0.12 + 3*0 + 4*0 = 7.94.
    let stats = &v["stats"];
    assert_eq!(stats["summary"]["totalCards"], 10, "{:?} vs {:?}", stats["summary"]["totalCards"], 10);
    assert_eq!(stats["summary"]["uniqueCards"], 4, "{:?} vs {:?}", stats["summary"]["uniqueCards"], 4);
    assert_eq!(stats["summary"]["totalValue"], 7.94, "{:?} vs {:?}", stats["summary"]["totalValue"], 7.94);
    assert_eq!(stats["summary"]["estimatedCards"], 0, "{:?} vs {:?}", stats["summary"]["estimatedCards"], 0);
    assert_eq!(stats["types"][0], json!({"name":"Creature","value":6}), "{:?} vs {:?}", stats["types"][0], json!({"name":"Creature","value":6})); // bird 2 + cat 1+3
    assert_eq!(stats["types"][1], json!({"name":"Bird","value":2}), "{:?} vs {:?}", stats["types"][1], json!({"name":"Bird","value":2}));
    assert_eq!(stats["types"][2], json!({"name":"Cat","value":4}), "{:?} vs {:?}", stats["types"][2], json!({"name":"Cat","value":4})); // 1+3
    assert_eq!(stats["types"][3], json!({"name":"Colorless","value":4}), "{:?} vs {:?}", stats["types"][3], json!({"name":"Colorless","value":4})); // null types row
    assert_eq!(stats["rarities"][0], json!({"name":"Rare","value":2}), "{:?} vs {:?}", stats["rarities"][0], json!({"name":"Rare","value":2}));
    assert_eq!(stats["rarities"][1], json!({"name":"Common","value":1}), "{:?} vs {:?}", stats["rarities"][1], json!({"name":"Common","value":1}));
    assert_eq!(stats["rarities"][2], json!({"name":"Proxy","value":3}), "{:?} vs {:?}", stats["rarities"][2], json!({"name":"Proxy","value":3}));
    assert_eq!(stats["rarities"][3], json!({"name":"Unknown","value":4}), "{:?} vs {:?}", stats["rarities"][3], json!({"name":"Unknown","value":4})); // null rarity
    // sets sorted by RAW value desc: who(7.82) dmu(0.12) null(0).
    assert_eq!(stats["sets"][0]["id"], "who", "{:?} vs {:?}", stats["sets"][0]["id"], "who");
    assert_eq!(stats["sets"][0]["value"], 7.82, "{:?} vs {:?}", stats["sets"][0]["value"], 7.82);
    assert_eq!(stats["sets"][1]["id"], "dmu", "{:?} vs {:?}", stats["sets"][1]["id"], "dmu");
    assert_eq!(stats["sets"][2]["id"], "null", "{:?} vs {:?}", stats["sets"][2]["id"], "null"); // JS key for null set_id
}

/// 304 replay of the route's own body `ETag` plus the `fresh@0.5.2`
/// case-sensitivity matrix (NO-CACHE/no-store do NOT disable the replay,
/// lowercase no-cache does).
async fn assert_etag_replay_matrix(r: &Router) {
    let (status, headers, _) = request(r, "GET", "/api/shared/tok-empty", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{:?} vs {:?}", status, StatusCode::OK);
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let tag = headers.get(header::ETAG).expect("header present").clone();
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let tag_str = tag.to_str().expect("header value is ASCII");
    let (status, _, body) = request(r, "GET", "/api/shared/tok-empty", &[("if-none-match", tag_str)], None).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED, "{:?} vs {:?}", status, StatusCode::NOT_MODIFIED);
    assert_eq!(body.len(), 0, "{:?} vs {:?}", body.len(), 0);
    // no-cache on the request kills the 304 (npm-fresh parity, live-pinned).
    let (status, _, _) = request(
        r,
        "GET",
        "/api/shared/tok-empty",
        &[("if-none-match", tag_str), ("cache-control", "NO-CACHE")],
        None,
    )
    .await;
    // Live-pinned vs Node :3312: NO-CACHE -> 304 (fresh@0.5.2 regex is
    // case-sensitive, so the directive does NOT disable the ETag replay).
    assert_eq!(status, StatusCode::NOT_MODIFIED, "{:?} vs {:?}", status, StatusCode::NOT_MODIFIED); // case-sensitive: NO-CACHE does NOT match
    let (status, _, _) = request(
        r,
        "GET",
        "/api/shared/tok-empty",
        &[("if-none-match", tag_str), ("cache-control", "no-store")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED, "{:?} vs {:?}", status, StatusCode::NOT_MODIFIED); // no-store is NOT the fresh directive
    let (status, _, _) = request(
        r,
        "GET",
        "/api/shared/tok-empty",
        &[("if-none-match", tag_str), ("cache-control", "no-cache")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{:?} vs {:?}", status, StatusCode::OK);
}

#[tokio::test]
async fn shared_public_read() {
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let dir = tempfile::tempdir().expect("tempdir sandbox");
    let upstream = spawn_fake_node().await;
    let r = router_for(seeded_db(dir.path(), "sh.db"), &["shared"], &format!("http://{upstream}"));

    // Unknown token -> 404; disabled share -> 404. No session needed.
    let (status, _, body) = request(&r, "GET", "/api/shared/nope", &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{:?} vs {:?}", status, StatusCode::NOT_FOUND);
    assert_eq!(json_body(&body), json!({ "error": "This card collection is private or does not exist." }), "{:?} vs {:?}", json_body(&body), json!({ "error": "This card collection is private or does not exist." }));
    let (status, _, _) = request(&r, "GET", "/api/shared/tok-off", &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{:?} vs {:?}", status, StatusCode::NOT_FOUND);

    let (status, headers, body) = request(&r, "GET", "/api/shared/tok-public", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{:?} vs {:?}", status, StatusCode::OK);
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    assert_eq!(headers.get(header::ETAG).expect("header present").to_str().expect("header value is ASCII"), body_etag(&body), "{:?} vs {:?}", headers.get(header::ETAG).expect("header present").to_str().expect("header value is ASCII"), body_etag(&body));
    let payload = json_body(&body);
    assert_eq!(payload["owner"], "u1", "{:?} vs {:?}", payload["owner"], "u1");

    assert_public_collection_shape(&payload);
    assert_public_stats_shape(&payload);

    // Trade filter: only the is_trade=1 row; entry_id keeps position.
    let (status, _, body) = request(&r, "GET", "/api/shared/tok-public?list=trade", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{:?} vs {:?}", status, StatusCode::OK);
    let trade_view = json_body(&body);
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    assert_eq!(trade_view["collection"].as_array().expect("response JSON has the asserted shape").len(), 1, "{:?} vs {:?}", trade_view["collection"].as_array().expect("response JSON has the asserted shape").len(), 1);
    assert_eq!(trade_view["collection"][0]["card_id"], "c-norm", "{:?} vs {:?}", trade_view["collection"][0]["card_id"], "c-norm");
    assert_eq!(trade_view["stats"]["summary"]["totalCards"], 1, "{:?} vs {:?}", trade_view["stats"]["summary"]["totalCards"], 1);

    // Repeated list= is an ARRAY in qs -> collection branch.
    let (_status, _, body) = request(&r, "GET", "/api/shared/tok-public?list=trade&list=trade", &[], None).await;
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    assert_eq!(json_body(&body)["collection"].as_array().expect("response JSON has the asserted shape").len(), 4, "{:?} vs {:?}", json_body(&body)["collection"].as_array().expect("response JSON has the asserted shape").len(), 4);

    // Percent-decoded token miss -> 404; invalid escape -> routing throw 500.
    let (status, _, _) = request(&r, "GET", "/api/shared/abc%2Fdef", &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{:?} vs {:?}", status, StatusCode::NOT_FOUND);
    let (status, _, body) = request(&r, "GET", "/api/shared/a%ZZb", &[], None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{:?} vs {:?}", status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(json_body(&body), json!({ "error": "Internal server error" }), "{:?} vs {:?}", json_body(&body), json!({ "error": "Internal server error" }));

    // Empty-collection owner shape.
    let (status, _, body) = request(&r, "GET", "/api/shared/tok-empty", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{:?} vs {:?}", status, StatusCode::OK);
    assert_eq!(json_body(&body)["collection"], json!([]), "{:?} vs {:?}", json_body(&body)["collection"], json!([]));

    // HEAD and other methods are not owned -> proxied untouched.
    let (status, headers, _) = request(&r, "HEAD", "/api/shared/tok-public", &[], None).await;
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    assert_eq!(headers.get("x-node").expect("header present"), "1", "{:?} vs {:?}", headers.get("x-node").expect("header present"), "1");
    assert_eq!(status, StatusCode::OK, "{:?} vs {:?}", status, StatusCode::OK);

    assert_etag_replay_matrix(&r).await;
}

#[tokio::test]
async fn shared_bad_array_column_is_500_with_route_body() {
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let dir = tempfile::tempdir().expect("tempdir sandbox");
    let upstream = spawn_fake_node().await;
    let db = seeded_db(dir.path(), "sh500.db");
    {
        // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
        let conn = Connection::open(&db).expect("test db opens");
        conn.execute("UPDATE card_cache SET types = 'oops' WHERE id = 'c-null'", []).expect("test SQL runs");
    }
    let r = router_for(db, &["shared"], &format!("http://{upstream}"));
    let (status, _, body) = request(&r, "GET", "/api/shared/tok-public", &[], None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{:?} vs {:?}", status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(json_body(&body), json!({ "error": "Failed to retrieve shared collection" }), "{:?} vs {:?}", json_body(&body), json!({ "error": "Failed to retrieve shared collection" }));
}

#[tokio::test]
async fn oversized_body_answers_the_413_shape() {
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let dir = tempfile::tempdir().expect("tempdir sandbox");
    let upstream = spawn_fake_node().await;
    let r = router_for(seeded_db(dir.path(), "big.db"), &["search_history"], &format!("http://{upstream}"));
    let big = format!("{{\"q\":\"{}\"}}", "x".repeat(1024 * 1024 + 16));
    let (status, _, body) = request(&r, "POST", "/api/search-history", &JSON_CT, Some(&big)).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{:?} vs {:?}", status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(json_body(&body), json!({ "error": "Upload too large. Try exporting/importing in smaller batches." }), "{:?} vs {:?}", json_body(&body), json!({ "error": "Upload too large. Try exporting/importing in smaller batches." }));
}

// ---------------------------------------------------------------------------
// Livelock guard (bench ALL_mixed stall, iter-78/81 memory note)
// ---------------------------------------------------------------------------

///
/// Everything the pinned runtime leg needs for one parked POST.
struct ParkedRun {
    db_path: PathBuf,
    pool: Arc<scrybox_server::db::DbPool>,
    release_rx: tokio::sync::oneshot::Receiver<()>,
    tx: mpsc::Sender<(u16, Vec<u8>)>,
}

/// Build the standalone app on the `live_max=1` pool, hold the only live
/// slot from a runtime task, fire the POST, and deliver (status, body).
async fn run_parked_post(run: ParkedRun) {
    let ParkedRun { db_path, pool, release_rx, tx } = run;
    let cfg = Config {
        // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
        bind: "127.0.0.1:0".parse().expect("static test value parses"),
        node_upstream: "http://127.0.0.1:9".to_string(),
        static_dir: None,
        rust_routes: ["search_history".to_string()].into_iter().collect(),
        db_path: Some(db_path),
        sidecar_url: None,
    };
    let mut st = AppState::new(cfg);
    st.db = Some(Arc::clone(&pool));
    let r = app(st);

    // Occupy the pool's single live slot from a runtime task: the
    // ONLY way to free it is another task on this same worker.
    let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
    {
        let pool_for_holder = Arc::clone(&pool);
        tokio::spawn(async move {
            // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
            let held = pool_for_holder.get().expect("pool checkout succeeds");
            held_tx.send(()).ok();
            // The parent releases after its 300 ms timer; the sender stays
            // alive until then, so this await only ends when the slot frees.
            release_rx.await.ok();
            drop(held);
        });
    }
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    held_rx.await.expect("slot holder announced itself");

    let req = Request::builder()
        .method("POST")
        .uri("/api/search-history")
        .header("authorization", "Bearer sess-1")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"q":"park probe"}"#))
        // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
        .expect("test request builds");
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let resp = r.oneshot(req).await.expect("router answers");
    let status = resp.status().as_u16();
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("response body collects").to_vec();
    tx.send((status, bytes)).ok();
}

/// The native POST handler must never park a tokio worker thread on the
/// `DbPool` live-cap `Condvar`. Historically it ran the auth gate through
/// the synchronous `auth::authenticate` and the read-modify-write through
/// synchronous `pool.get()` — INLINE ON THE WORKER (`db.rs` `get()` waits
/// on the live-cap `Condvar` when every live slot is checked out). With the
/// per-user `user_lock` held across those waits, the bench's 16-way mixed
/// search legs froze the server ("16 ESTAB sidecar conns idle, handlers
/// queued" — the iter-78/81 `ALL_mixed` stall, both Gate D arms).
///
/// Repro shape here: a single-worker runtime whose only live connection is
/// held by a task that releases it only when notified. If any handler step
/// parks the worker on the cap, the release task can never run, nothing on
/// the runtime progresses, and the request never completes — even though a
/// single POST is 2 ms in isolation. The fix (`authenticate_async` + the
/// load/merge/save RMW on the blocking pool) keeps every cap wait OFF the
/// runtime worker, so the release fires and the request answers.
#[test]
fn post_search_history_does_not_park_the_runtime_worker_at_the_live_cap() {
    // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
    let dir = tempfile::tempdir().expect("tempdir sandbox");
    let db_path = seeded_db(dir.path(), "park.db");
    let pool = Arc::new(
        scrybox_server::db::DbPool::open_with(
            &db_path,
            scrybox_server::db::PoolConfig { max: 1, cache_kb: 1024, mmap_kb: 0, live_max: 1 },
        )
        // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
        .expect("pool with live cap opens"),
    );

    let (tx, rx) = mpsc::channel::<(u16, Vec<u8>)>();
    // oneshot (not Notify): notify_waiters() stores no permit — a held task
    // registering after the parent's 300 ms timer loses the release under
    // load (same class as cardscan_park/marketplace, iter-15).
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let pool_for_rt = Arc::clone(&pool);
    let db_for_rt = db_path;

    std::thread::spawn(move || {
        // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime builds");
        rt.block_on(run_parked_post(ParkedRun {
            db_path: db_for_rt,
            pool: pool_for_rt,
            release_rx,
            tx,
        }));
    });

    // Give the POST task time to reach its cap wait, then free the pool.
    // Pre-fix this never helps: the worker parked on the Condvar cannot run
    // the releasing task either, so recv_timeout below expires.
    std::thread::sleep(std::time::Duration::from_millis(300));
    release_tx.send(()).ok();

    let (status, body) = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        // INFALLIBLE: test fixture step — the panic IS this test's failure report (RUST-STANDARDS tests policy).
        .expect("POST /api/search-history never completed: the handler parked the runtime worker on the DbPool live cap (synchronous pool.get()/authenticate inline on the worker)");
    assert_eq!(status, 200, "{:?} vs {:?}", status, 200);
    let payload = json_body(&body);
    assert_eq!(payload.as_array().map(Vec::len), Some(1), "response must be the merged history array: {payload}");
    assert_eq!(payload[0]["q"], "park probe", "{:?} vs {:?}", payload[0]["q"], "park probe");
    assert!(payload[0]["at"].is_i64(), "at must be the integer ms stamp, got {payload}");
    assert_eq!(pool.live_count(), 0, "every checkout must be returned to the pool");
}
