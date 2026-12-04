//! Native card-art reads + stateless catalog reads (Lane B unit 2b):
//! /api/card-art/index ids fold (sorted readdir, bundled-then-user, dedup),
//! /api/card-art/:id.png serving + validation, /api/scan-sets set counts /
//! local / published / builtLangs, and /api/admin/catalogs/languages auth
//! ladder + per-language counts. Mutating card-art routes and the catalog
//! build controls must fall through to the proxy.
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy; clippy allow-*-in-tests does not reach helpers)"
)]

use std::{collections::BTreeSet, net::SocketAddr};

use axum::{
    body::Body,
    extract::Request,
    http::{header, StatusCode},
    Router,
};
use rusqlite::Connection;
use serde_json::{json, Value};
use tower::ServiceExt;

use scrybox_server::{app, AppState, Config};

async fn spawn_fake_node() -> SocketAddr {
    let echo = axum::routing::any(|req: Request| async move {
        let parts = req.into_parts().0;
        (
            StatusCode::OK,
            [("x-node", "1")],
            axum::Json(json!({"pq": parts.uri.path_and_query().unwrap().as_str()})),
        )
    });
    let health =
        axum::routing::get(|| async { (StatusCode::OK, axum::Json(json!({"status":"ok"}))) });
    let r = Router::new().route("/api/health", health).fallback(echo);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, r).await.unwrap() });
    addr
}

fn seeded_db(dir: &std::path::Path, name: &str) -> Connection {
    let path = dir.join(name);
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS collection_snapshot (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE IF NOT EXISTS deck_list_revision (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL DEFAULT 0);
         INSERT OR IGNORE INTO collection_snapshot (id, revision) VALUES (1, 0);",
    )
    .unwrap();
    conn.execute_batch(include_str!("schema_fixture.sql"))
        .unwrap();
    conn.execute_batch(
        "INSERT INTO users (id, username, password_hash, role, api_key, share_token) VALUES (1,'u1','x','admin','tok-api','share-1');
         INSERT INTO sessions (token, user_id, expires_at) VALUES ('tok-session', 1, '2099-01-01 00:00:00');
         INSERT INTO users (id, username, password_hash, role, share_token) VALUES (2,'u2','x','member','share-2');
         INSERT INTO sessions (token, user_id, expires_at) VALUES ('tok-member', 2, '2099-01-01 00:00:00');",
    )
    .unwrap();
    conn
}

/// shared/ fixture: languages.json (same shape as the repo file) + card-art/
/// layer dirs created by the caller under it.
fn write_shared(dir: &std::path::Path) -> std::path::PathBuf {
    let shared = dir.join("shared");
    std::fs::create_dir_all(shared.join("card-art")).unwrap();
    std::fs::write(
        shared.join("languages.json"),
        serde_json::to_vec(&json!([
            {"code": "en", "name": "English", "scryfall": "en"},
            {"code": "ja", "name": "Japanese", "scryfall": "ja"},
            {"code": "de", "name": "German", "scryfall": "de"},
            {"code": "es", "name": "Spanish", "scryfall": "es"}
        ]))
        .unwrap(),
    )
    .unwrap();
    shared
}

fn write_png(path: &std::path::Path, marker: &[u8]) {
    std::fs::write(
        path,
        [b"\x89PNG\r\n\x1a\n".to_vec(), marker.to_vec()].concat(),
    )
    .unwrap();
}

fn router_for(
    db_path: std::path::PathBuf,
    routes: &[&str],
    upstream: &str,
    shared: Option<std::path::PathBuf>,
    model: Option<std::path::PathBuf>,
) -> Router {
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        node_upstream: upstream.to_string(),
        static_dir: None,
        rust_routes: routes
            .iter()
            .map(ToString::to_string)
            .collect::<BTreeSet<_>>(),
        db_path: Some(db_path),
        sidecar_url: None,
    };
    let mut st = AppState::new(cfg);
    st.shared_dir = shared;
    st.model_dir = model;
    app(st)
}

fn get_uri(uri: &str, auth: Option<&str>) -> Request {
    let mut b = Request::get(uri).body(Body::empty()).unwrap();
    if let Some(t) = auth {
        b.headers_mut().insert("authorization", t.parse().unwrap());
    }
    b
}

async fn body_val(res: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

async fn body_bytes(res: axum::response::Response) -> (axum::response::Response, Vec<u8>) {
    let (parts, body) = res.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (
        axum::response::Response::from_parts(parts, Body::empty()),
        bytes,
    )
}

fn card(conn: &Connection, id: &str, set: &str, lang: &str, image: Option<&str>) {
    conn.execute(
        "INSERT INTO card_cache (id, name, set_id, language, image_url) VALUES (?1,?2,?3,?4,?5)",
        rusqlite::params![id, id, set, lang, image],
    )
    .unwrap();
}

const SESS: Option<&str> = Some("Bearer tok-session");

/// Each URI must answer Node's no-art 404 shape (unknown-but-valid ids and
/// everything `ID_RE` rejects land on the same local 404).
async fn assert_no_art_404s(r: &Router, uris: &[&str]) {
    for uri in uris {
        let res = r.clone().oneshot(get_uri(uri, None)).await.unwrap();
        assert_eq!(
            res.status(),
            StatusCode::NOT_FOUND,
            "{uri} must 404 like isValidId"
        );
        assert_eq!(
            body_val(res).await,
            json!({"error": "No art for this card"}),
            "{uri} must carry the Node no-art body"
        );
    }
}

/// POST and DELETE on a card-art id without a token answer Node's 401 shape
/// locally (the mutating legs are native when the group is on).
async fn assert_anonymous_writes_denied(r: &Router, uri: &str) {
    for (name, builder) in [
        ("POST", Request::post(uri)),
        ("DELETE", Request::delete(uri)),
    ] {
        let res = r
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::UNAUTHORIZED,
            "{name} {uri} without token"
        );
        assert_eq!(
            body_val(res).await["error"],
            "Access denied. No token provided.",
            "{name} {uri} no-token body"
        );
    }
}

/// The request must have ridden the catch-all proxy to the fake node.
async fn assert_proxied(r: &Router, req: Request, what: &str) {
    let res = r.clone().oneshot(req).await.unwrap();
    assert_eq!(
        res.headers().get("x-node").unwrap(),
        "1",
        "{what} must ride the proxy"
    );
}

// ---------------------------------------------------------------------------
// card-art index
// ---------------------------------------------------------------------------

#[tokio::test]
async fn index_folds_layers_sorted_deduped() {
    let dir = tempfile::tempdir().unwrap();
    let shared = write_shared(dir.path());
    let bundled = shared.join("card-art");
    let user = dir.path().join("card-art"); // dirname(db)/card-art
    std::fs::create_dir_all(&user).unwrap();
    write_png(&bundled.join("zz.png"), b"B");
    write_png(&bundled.join("a.png"), b"A");
    write_png(&bundled.join("a!.png"), b"A2");
    write_png(&bundled.join("note.txt"), b"x");
    write_png(&bundled.join("UPPER.PNG"), b"U");
    write_png(&user.join("mm.png"), b"M");
    write_png(&user.join("a.png"), b"A-user"); // dup of bundled a.png

    let conn = seeded_db(dir.path(), "db.sqlite");
    drop(conn);
    let node = spawn_fake_node().await;
    let r = router_for(
        dir.path().join("db.sqlite"),
        &["catalog_art"],
        &format!("http://{node}"),
        Some(shared),
        None,
    );
    let res = r
        .oneshot(get_uri("/api/card-art/index", None))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers()
            .get(header::CACHE_CONTROL)
            .unwrap()
            .to_str()
            .unwrap(),
        "public, max-age=0, must-revalidate"
    );
    // Code-unit readdir order WITHIN each layer; bundled layer first:
    // UPPER.PNG (U=85 < 'a'=97), 'a!.png' before 'a.png' ('!' 33 < '.' 46),
    // then bundled zz; user-layer mm last. Dedup keeps first-seen (bundled a
    // before user a).
    let v = body_val(res).await;
    assert_eq!(
        v["ids"],
        json!(["UPPER", "a!", "a", "zz", "mm"]),
        "ids must be readdirSync-sorted (full names) with first-seen dedup"
    );
}

#[tokio::test]
async fn index_absent_dirs_answer_empty() {
    let dir = tempfile::tempdir().unwrap();
    let shared = write_shared(dir.path());
    std::fs::remove_dir(shared.join("card-art")).unwrap(); // absent bundled layer
    let conn = seeded_db(dir.path(), "db.sqlite");
    drop(conn);
    let node = spawn_fake_node().await;
    let r = router_for(
        dir.path().join("db.sqlite"),
        &["catalog_art"],
        &format!("http://{node}"),
        Some(shared),
        None,
    );
    // No user dir either (db parent has no card-art) => ids [].
    let res = r
        .oneshot(get_uri("/api/card-art/index", None))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(body_val(res).await, json!({"ids": []}));
}

// ---------------------------------------------------------------------------
// card-art png
// ---------------------------------------------------------------------------

#[tokio::test]
async fn png_serves_user_layer_over_bundled() {
    let dir = tempfile::tempdir().unwrap();
    let shared = write_shared(dir.path());
    let bundled = shared.join("card-art");
    let user = dir.path().join("card-art");
    std::fs::create_dir_all(&user).unwrap();
    write_png(&bundled.join("mtg-abc.png"), b"BUNDLED");
    write_png(&user.join("mtg-abc.png"), b"USER");

    let conn = seeded_db(dir.path(), "db.sqlite");
    drop(conn);
    let node = spawn_fake_node().await;
    let r = router_for(
        dir.path().join("db.sqlite"),
        &["catalog_art"],
        &format!("http://{node}"),
        Some(shared),
        None,
    );
    let res = r
        .oneshot(get_uri("/api/card-art/mtg-abc.png", None))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert_eq!(
        res.headers()
            .get(header::CACHE_CONTROL)
            .unwrap()
            .to_str()
            .unwrap(),
        "public, max-age=0, must-revalidate"
    );
    let (res, bytes) = body_bytes(res).await;
    assert_eq!(
        res.headers()
            .get(header::CONTENT_LENGTH)
            .unwrap()
            .to_str()
            .unwrap(),
        bytes.len().to_string()
    );
    assert_eq!(&bytes[8..], b"USER"); // user layer wins, bundled untouched
}

#[tokio::test]
async fn png_404_unknown_invalid_ids_and_proxies_other_paths() {
    let dir = tempfile::tempdir().unwrap();
    let shared = write_shared(dir.path());
    let conn = seeded_db(dir.path(), "db.sqlite");
    drop(conn);
    let node = spawn_fake_node().await;
    let r = router_for(
        dir.path().join("db.sqlite"),
        &["catalog_art"],
        &format!("http://{node}"),
        Some(shared),
        None,
    );
    // Unknown but valid id, and everything ID_RE rejects ('.', '..', '_',
    // leading non-alnum, embedded space) share the local no-art 404 shape.
    assert_no_art_404s(
        &r,
        &[
            "/api/card-art/no-such-card.png",
            "/api/card-art/...png",
            "/api/card-art/a..b.png",
            "/api/card-art/_.png",
            "/api/card-art/%20x.png",
        ],
    )
    .await;
    // Undecodable % escape => Express URIError => 500 shape.
    let res = r
        .clone()
        .oneshot(get_uri("/api/card-art/%ZZ.png", None))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body_val(res).await,
        json!({"error": "Internal server error"})
    );
    // Unit 6d: the mutating legs are NATIVE — no token answers Node's 401
    // shape locally (since #196 regardless of `rust_routes`, see
    // write_routes_native_even_with_empty_rust_routes).
    assert_anonymous_writes_denied(&r, "/api/card-art/mtg-abc").await;
    // #196: the build-control list is native too (catalog_build mounts with
    // the database); no token answers the admin gate's 401 locally.
    let res = r
        .clone()
        .oneshot(get_uri("/api/admin/catalogs", None))
        .await
        .unwrap();
    assert!(
        res.headers().get("x-node").is_none(),
        "catalog list is native"
    );
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

// ---------------------------------------------------------------------------
// GET /api/scan-sets
// ---------------------------------------------------------------------------

async fn scan_sets_router(dir: &std::path::Path, model: std::path::PathBuf) -> Router {
    let shared = write_shared(dir);
    let conn = seeded_db(dir, "db.sqlite");
    card(&conn, "e1", "brc", "English", Some("https://x/e1.jpg"));
    card(&conn, "e2", "BRC", "English", Some("https://x/e2.jpg")); // case-folds
    card(&conn, "e3", "one", "English", None); // no art => excluded
    card(&conn, "j1", "brc", "Japanese", Some("https://x/j1.jpg"));
    card(&conn, "s1", "all", "Spanish", Some("https://x/s1.jpg"));
    drop(conn);
    let node = spawn_fake_node().await;
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        node_upstream: format!("http://{node}"),
        static_dir: None,
        rust_routes: ["catalog_art".to_string()]
            .into_iter()
            .collect::<BTreeSet<_>>(),
        db_path: Some(dir.join("db.sqlite")),
        sidecar_url: None,
    };
    let mut st = AppState::new(cfg);
    st.shared_dir = Some(shared);
    st.model_dir = Some(model);
    app(st)
}

/// The global /api gate answers before any scan-sets logic runs: no token and
/// bad token both 401 with Node's exact bodies; an API key is a GET credential
/// and passes (this is not admin surface).
async fn scan_sets_auth_ladder(r: &Router) {
    let res = r
        .clone()
        .oneshot(get_uri("/api/scan-sets", None))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "no token");
    assert_eq!(
        body_val(res).await,
        json!({"error": "Access denied. No token provided."}),
        "no-token body"
    );
    let res = r
        .clone()
        .oneshot(get_uri("/api/scan-sets", Some("Bearer nope")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "bad token");
    assert_eq!(
        body_val(res).await,
        json!({"error": "Invalid or expired session token."}),
        "bad-token body"
    );
    let res = r
        .clone()
        .oneshot(get_uri("/api/scan-sets", Some("Bearer tok-api")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK, "api key on GET");
}

/// `?lang=<query>` must resolve to `want` through languages.js semantics.
async fn assert_scan_sets_lang(r: &Router, query: &str, want: &str) {
    let res = r
        .clone()
        .oneshot(get_uri(&format!("/api/scan-sets?lang={query}"), SESS))
        .await
        .unwrap();
    assert_eq!(body_val(res).await["lang"], want, "lang query {query:?}");
}

#[tokio::test]
async fn scan_sets_counts_and_gates() {
    let dir = tempfile::tempdir().unwrap();
    let model = dir.path().join("models");
    std::fs::create_dir_all(&model).unwrap();
    let r = scan_sets_router(dir.path(), model.clone()).await;

    scan_sets_auth_ladder(&r).await;

    let res = r
        .clone()
        .oneshot(get_uri("/api/scan-sets", SESS))
        .await
        .unwrap();
    let v = body_val(res).await;
    assert_eq!(
        v,
        json!({
            "game": "mtg", "lang": "English",
            "sets": {"brc": {"cached": 2, "embedded": 0}},
            "local": false, "published": false, "builtLangs": []
        })
    );
    // lang resolves through languages.js semantics (code, name, scryfall, junk).
    let res = r
        .clone()
        .oneshot(get_uri("/api/scan-sets?lang=ja", SESS))
        .await
        .unwrap();
    let v = body_val(res).await;
    assert_eq!(v["lang"], "Japanese", "lang=ja resolves by code");
    assert_eq!(
        v["sets"],
        json!({"brc": {"cached": 1, "embedded": 0}}),
        "lang=ja re-scopes the set counts"
    );
    assert_scan_sets_lang(&r, "Spanish", "Spanish").await;
    assert_scan_sets_lang(&r, "%20JA%20", "Japanese").await;
    assert_scan_sets_lang(&r, "zz", "English").await;

    // A built catalog: meta ids decide `embedded` per set and `local`;
    // builtLangs lists the language that owns its own bin+meta pair.
    std::fs::write(
        model.join("milo-mtg-local.json"),
        serde_json::to_vec(&json!({"ids": ["e1", "ghost"], "dim": 4})).unwrap(),
    )
    .unwrap();
    std::fs::write(model.join("milo-mtg-local.bin"), [0u8; 32]).unwrap();
    std::fs::write(model.join("cornelius.onnx"), b"onnx").unwrap();
    std::fs::write(model.join("milo.onnx"), b"onnx").unwrap();
    std::fs::write(model.join("milo-mtg-japanese-local.json"), b"{\"ids\":[]}").unwrap();
    std::fs::write(model.join("milo-mtg-japanese-local.bin"), b"").unwrap();

    let res = r
        .clone()
        .oneshot(get_uri("/api/scan-sets", SESS))
        .await
        .unwrap();
    let v = body_val(res).await;
    assert_eq!(v["sets"], json!({"brc": {"cached": 2, "embedded": 1}}));
    assert_eq!(v["local"], json!(true));
    assert_eq!(v["published"], json!(false));
    assert_eq!(v["builtLangs"], json!(["English", "Japanese"])); // table order, own bin+meta only
}

#[tokio::test]
async fn scan_sets_published_npz_adds_english_to_built_langs() {
    // cvScan.builtLangs: English also answers from a PUBLISHED .npz — not a
    // local build, so it rides at the front only when no English local pair
    // exists. And isBuilt lets the same .npz carry `published` for any lang.
    let dir = tempfile::tempdir().unwrap();
    let model = dir.path().join("models");
    std::fs::create_dir_all(&model).unwrap();
    std::fs::write(model.join("cornelius.onnx"), b"onnx").unwrap();
    std::fs::write(model.join("milo.onnx"), b"onnx").unwrap();
    std::fs::write(model.join("milo-mtg.npz"), b"npz").unwrap();
    std::fs::write(model.join("milo-mtg-japanese-local.json"), b"{\"ids\":[]}").unwrap();
    std::fs::write(model.join("milo-mtg-japanese-local.bin"), b"").unwrap();
    let r = scan_sets_router(dir.path(), model).await;

    let res = r
        .clone()
        .oneshot(get_uri("/api/scan-sets", SESS))
        .await
        .unwrap();
    let v = body_val(res).await;
    assert_eq!(v["local"], json!(false));
    assert_eq!(v["published"], json!(true)); // English fallback via .npz
    assert_eq!(v["builtLangs"], json!(["English", "Japanese"])); // npz-English front, ja own pair

    // With an English local pair present the npz must not double-list it.
}

#[tokio::test]
async fn scan_sets_missing_langs_or_model_proxies() {
    let dir = tempfile::tempdir().unwrap();
    let model = dir.path().join("models");
    std::fs::create_dir_all(&model).unwrap();
    let shared = write_shared(dir.path());
    let conn = seeded_db(dir.path(), "db.sqlite");
    drop(conn);
    let node = spawn_fake_node().await;
    let up = format!("http://{node}");

    // No languages table => cannot answer like Node => proxy.
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        node_upstream: up.clone(),
        static_dir: None,
        rust_routes: ["catalog_art".to_string()]
            .into_iter()
            .collect::<BTreeSet<_>>(),
        db_path: Some(dir.path().join("db.sqlite")),
        sidecar_url: None,
    };
    let st = AppState::new(cfg);
    let res = app(st)
        .oneshot(get_uri("/api/scan-sets", SESS))
        .await
        .unwrap();
    assert_eq!(res.headers().get("x-node").unwrap(), "1");

    // Languages present, model dir unset => also proxy (no silent empties).
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        node_upstream: up,
        static_dir: None,
        rust_routes: ["catalog_art".to_string()]
            .into_iter()
            .collect::<BTreeSet<_>>(),
        db_path: Some(dir.path().join("db.sqlite")),
        sidecar_url: None,
    };
    let mut st = AppState::new(cfg);
    st.shared_dir = Some(shared);
    st.model_dir = None;
    let res = app(st)
        .oneshot(get_uri("/api/scan-sets", SESS))
        .await
        .unwrap();
    assert_eq!(res.headers().get("x-node").unwrap(), "1");
}

// ---------------------------------------------------------------------------
// GET /api/admin/catalogs/languages
// ---------------------------------------------------------------------------

fn langs_router(dir: &std::path::Path, model: std::path::PathBuf) -> Router {
    let shared = write_shared(dir);
    let conn = seeded_db(dir, "db.sqlite");
    card(&conn, "j1", "brc", "Japanese", Some("https://x/j1.jpg"));
    card(&conn, "j2", "brc", "Japanese", None);
    card(&conn, "d1", "all", "German", Some("https://x/d1.jpg"));
    card(&conn, "e1", "all", "English", Some("https://x/e1.jpg"));
    card(&conn, "n1", "all", NULL_LANG, None);
    drop(conn);
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        node_upstream: "http://127.0.0.1:1".into(),
        static_dir: None,
        rust_routes: ["catalog_art".to_string()]
            .into_iter()
            .collect::<BTreeSet<_>>(),
        db_path: Some(dir.join("db.sqlite")),
        sidecar_url: None,
    };
    let mut st = AppState::new(cfg);
    st.shared_dir = Some(shared);
    st.model_dir = Some(model);
    app(st)
}

const NULL_LANG: &str = "__NULL__"; // placeholder replaced by UPDATE below
const LANGS_URI: &str = "/api/admin/catalogs/languages";

/// Admin gate for the catalog-languages list: 401 no token, 401 bad token,
/// 403 api-key on admin, 403 member — all with Node's exact bodies.
async fn langs_admin_gate(r: &Router) {
    let res = r.clone().oneshot(get_uri(LANGS_URI, None)).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "no token");
    assert_eq!(
        body_val(res).await,
        json!({"error": "Access denied. No token provided."}),
        "no-token body"
    );
    let res = r
        .clone()
        .oneshot(get_uri(LANGS_URI, Some("Bearer nope")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "bad token");
    let res = r
        .clone()
        .oneshot(get_uri(LANGS_URI, Some("Bearer tok-api")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN, "api key on admin");
    assert_eq!(
        body_val(res).await,
        json!({"error": "API keys cannot access admin endpoints. Use a login session."}),
        "api-key body"
    );
    let res = r
        .clone()
        .oneshot(get_uri(LANGS_URI, Some("Bearer tok-member")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN, "member on admin");
    assert_eq!(
        body_val(res).await,
        json!({"error": "Access denied. Administrator privileges required."}),
        "member body"
    );
}

/// GET the admin languages list (admin session) and return the JSON body.
async fn admin_langs(r: &Router, query: &str) -> Value {
    let res = r
        .clone()
        .oneshot(get_uri(&format!("{LANGS_URI}{query}"), SESS))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK, "admin GET {query:?}");
    body_val(res).await
}

#[tokio::test]
async fn catalog_languages_admin_ladder_and_shape() {
    let dir = tempfile::tempdir().unwrap();
    let model = dir.path().join("models");
    std::fs::create_dir_all(&model).unwrap();
    let r = langs_router(dir.path(), model.clone());
    {
        let conn = Connection::open(dir.path().join("db.sqlite")).unwrap();
        conn.execute(
            "UPDATE card_cache SET language = NULL WHERE id = ?1",
            [NULL_LANG],
        )
        .unwrap();
    }

    langs_admin_gate(&r).await;

    let v = admin_langs(&r, "").await;
    let langs = v["languages"].as_array().unwrap();
    // English is excluded; table order preserved; NULL-language row lands on
    // the English bucket so 'es' shows zeros.
    assert_eq!(
        langs
            .iter()
            .map(|l| l["code"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["ja", "de", "es"]
    );
    assert_eq!(
        langs[0],
        json!({"game":"mtg","lang":"Japanese","code":"ja","cached":2,"withArt":1,"built":null})
    );
    assert_eq!(
        langs[2],
        json!({"game":"mtg","lang":"Spanish","code":"es","cached":0,"withArt":0,"built":null})
    );

    // built.rows rides the meta file when one exists.
    std::fs::write(
        model.join("milo-mtg-japanese-local.json"),
        serde_json::to_vec(&json!({"ids": ["j1", "j2"], "dim": 4})).unwrap(),
    )
    .unwrap();
    assert_eq!(
        admin_langs(&r, "").await["languages"][0]["built"],
        json!({"rows": 2})
    );

    // Non-mtg game short-circuits to an empty list (still after the gate).
    assert_eq!(
        admin_langs(&r, "?game=pokemon").await,
        json!({"languages": []})
    );
    // Empty game param is falsy => mtg.
    assert_eq!(
        admin_langs(&r, "?game=").await["languages"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[tokio::test]
async fn catalog_languages_method_mismatch_proxies() {
    let dir = tempfile::tempdir().unwrap();
    let model = dir.path().join("models");
    std::fs::create_dir_all(&model).unwrap();
    let shared = write_shared(dir.path());
    let conn = seeded_db(dir.path(), "db.sqlite");
    drop(conn);
    let node = spawn_fake_node().await;
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        node_upstream: format!("http://{node}"),
        static_dir: None,
        rust_routes: ["catalog_art".to_string()]
            .into_iter()
            .collect::<BTreeSet<_>>(),
        db_path: Some(dir.path().join("db.sqlite")),
        sidecar_url: None,
    };
    let mut st = AppState::new(cfg);
    st.shared_dir = Some(shared);
    st.model_dir = Some(model);
    let res = app(st)
        .oneshot(
            Request::post("/api/admin/catalogs/languages")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.headers().get("x-node").unwrap(), "1");
}

// ---------------------------------------------------------------------------
// Write side (unit 6d): POST upload + DELETE.
// ---------------------------------------------------------------------------

fn png_ihdr(bytes: &[u8]) -> (u32, u32) {
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "stored file is a PNG");
    assert_eq!(&bytes[12..16], b"IHDR", "PNG chunks start with IHDR");
    let be = |r: std::ops::Range<usize>| u32::from_be_bytes(bytes[r].try_into().unwrap());
    (be(16..20), be(20..24))
}

fn post_json(uri: &str, auth: Option<&str>, body: &str) -> Request {
    let mut b = Request::post(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    if let Some(t) = auth {
        b.headers_mut().insert("authorization", t.parse().unwrap());
    }
    b
}

fn upload_body(file: &str) -> String {
    // tiny manual base64 (fixtures only; no dep for one call site).
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let raw = std::fs::read(format!(
        "{}/tests/fixtures/{file}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let mut s = String::new();
    for ch in raw.chunks(3) {
        let n = u32::from(ch[0]) << 16
            | u32::from(ch.get(1).copied().unwrap_or(0)) << 8
            | u32::from(ch.get(2).copied().unwrap_or(0));
        s.push(T[(n >> 18 & 63) as usize] as char);
        s.push(T[(n >> 12 & 63) as usize] as char);
        s.push(if ch.len() > 1 {
            T[(n >> 6 & 63) as usize] as char
        } else {
            '='
        });
        s.push(if ch.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    format!("{{\"image\":\"{s}\"}}")
}

async fn upload_router(dir: &std::path::Path) -> (Router, std::path::PathBuf) {
    let shared = write_shared(dir);
    let conn = seeded_db(dir, "db.sqlite");
    card(&conn, "ca-known", "s1", "en", None);
    drop(conn);
    let node = spawn_fake_node().await;
    let r = router_for(
        dir.join("db.sqlite"),
        &["catalog_art"],
        &format!("http://{node}"),
        Some(shared),
        None,
    );
    (r, dir.join("card-art"))
}

#[tokio::test]
async fn upload_auth_ladder() {
    let dir = tempfile::tempdir().unwrap();
    let (app, _user) = upload_router(dir.path()).await;
    // No token → 401 even with a bad id (auth runs before validation).
    let res = app
        .clone()
        .oneshot(post_json("/api/card-art/a..b", None, "{}"))
        .await
        .unwrap();
    assert_eq!(res.status(), 401);
    assert_eq!(
        body_val(res).await["error"],
        "Access denied. No token provided."
    );
    // Bad token → 401 Invalid or expired.
    let res = app
        .clone()
        .oneshot(post_json(
            "/api/card-art/ca-known",
            Some("Bearer bogus"),
            "{}",
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), 401);
    assert_eq!(
        body_val(res).await["error"],
        "Invalid or expired session token."
    );
    // API key on a write → read-only 403.
    let res = app
        .oneshot(post_json(
            "/api/card-art/ca-known",
            Some("Bearer tok-api"),
            "{}",
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), 403);
    assert_eq!(
        body_val(res).await["error"],
        "API keys are read-only. Use a login session for this request."
    );
}

/// POST the body to the upload route as a logged-in member and pin the local
/// error shape (status code plus the Node-shaped `error` string).
async fn assert_upload_rejected(r: &Router, id: &str, body: &str, status: u16, error: &str) {
    let res = r
        .clone()
        .oneshot(post_json(&format!("/api/card-art/{id}"), SESS, body))
        .await
        .unwrap();
    assert_eq!(res.status(), status, "POST /api/card-art/{id} body {body}");
    assert_eq!(
        body_val(res).await["error"],
        error,
        "POST /api/card-art/{id} body {body} error"
    );
}

/// Upload a fixture as a logged-in member; pins the 200 and returns the body.
async fn upload_ok(r: &Router, id: &str, fixture: &str) -> Value {
    let res = r
        .clone()
        .oneshot(post_json(
            &format!("/api/card-art/{id}"),
            SESS,
            &upload_body(fixture),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "upload {fixture} for {id}");
    body_val(res).await
}

#[tokio::test]
async fn upload_rejects_before_touching_disk() {
    let dir = tempfile::tempdir().unwrap();
    let (app, user) = upload_router(dir.path()).await;
    // Invalid id (post-auth) → 400.
    assert_upload_rejected(&app, "a..b", "{}", 400, "Invalid card id").await;
    // Unknown card → 404 BEFORE any image check.
    assert_upload_rejected(&app, "mtg-nope", r#"{"image":"YWJj"}"#, 404, "Unknown card").await;
    // Known card, no image → 400.
    assert_upload_rejected(&app, "ca-known", "{}", 400, "No image supplied").await;
    // Array body destructures image to undefined (strict:true ACCEPTS arrays,
    // pinned live) — same 400.
    assert_upload_rejected(&app, "ca-known", "[]", 400, "No image supplied").await;
    // Undecodable payload → sharp's pinned message, error+message key order.
    let res = app
        .clone()
        .oneshot(post_json(
            "/api/card-art/ca-known",
            SESS,
            r#"{"image":"notbase64!!@@@"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), 400);
    let v = body_val(res).await;
    assert_eq!(v["error"], "Could not read that image");
    assert_eq!(
        v["message"],
        "Input buffer contains unsupported image format"
    );
    assert_eq!(
        v.as_object().unwrap().keys().collect::<Vec<_>>(),
        vec!["error", "message"]
    );
    // data: prefix with NO comma → whole string is the b64 leg (indexOf -1).
    let res = app
        .oneshot(post_json(
            "/api/card-art/ca-known",
            SESS,
            r#"{"image":"data:image/png"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), 400);
    assert_eq!(
        body_val(res).await["message"],
        "Input buffer contains unsupported image format"
    );
    assert!(
        !user.exists(),
        "no upload may create USER_DIR on a failure arm"
    );
}

#[tokio::test]
async fn upload_body_parser_precedes_auth() {
    let dir = tempfile::tempdir().unwrap();
    let (app, _) = upload_router(dir.path()).await;
    // Oversize (>1 MiB normalJson) WITHOUT a token → 413 from the parser.
    let big = format!("{{\"image\":\"{}\"}}", "A".repeat(1_200_000));
    let res = app
        .clone()
        .oneshot(post_json("/api/card-art/ca-known", None, &big))
        .await
        .unwrap();
    assert_eq!(res.status(), 413);
    assert_eq!(
        body_val(res).await["error"],
        "Upload too large. Try exporting/importing in smaller batches."
    );
    // Malformed JSON + scalar JSON → global handler generic 500 (pre-auth too).
    let res = app
        .clone()
        .oneshot(post_json("/api/card-art/ca-known", None, "{oops"))
        .await
        .unwrap();
    assert_eq!(res.status(), 500);
    assert_eq!(body_val(res).await["error"], "Internal server error");
    let res = app
        .oneshot(post_json("/api/card-art/ca-known", None, "\"str\""))
        .await
        .unwrap();
    assert_eq!(res.status(), 500);
    assert_eq!(body_val(res).await["error"], "Internal server error");
}

#[tokio::test]
async fn upload_roundtrip_resize_and_delete_legs() {
    let dir = tempfile::tempdir().unwrap();
    let (app, user) = upload_router(dir.path()).await;
    // Small upload: no resize, reported width = source width.
    let v = upload_ok(&app, "ca-known", "ca_small.png").await;
    assert_eq!(
        v.as_object().unwrap().keys().collect::<Vec<_>>(),
        vec!["success", "url", "bytes", "width"]
    );
    assert_eq!(v["success"], true);
    assert_eq!(v["url"], "/api/card-art/ca-known.png");
    assert_eq!(v["width"], 100);
    let stored = user.join("ca-known.png");
    let bytes = std::fs::read(&stored).unwrap();
    assert_eq!(
        bytes.len(),
        v["bytes"].as_u64().unwrap() as usize,
        "bytes == stored length"
    );
    assert_eq!(png_ihdr(&bytes), (100, 140));
    // GET index sees it (fresh scan), GET png serves it.
    let res = app
        .clone()
        .oneshot(get_uri("/api/card-art/index", None))
        .await
        .unwrap();
    assert_eq!(body_val(res).await["ids"][0], "ca-known");
    // Big upload: width-capped by the lanczos twin, height rounded.
    let v = upload_ok(&app, "ca-known", "ca_big.png").await;
    assert_eq!(v["width"], 745);
    assert_eq!(png_ihdr(&std::fs::read(&stored).unwrap()), (745, 1076));
    // DELETE → success, no bundled layer.
    let del = |app: Router| async move {
        app.oneshot(
            Request::delete("/api/card-art/ca-known")
                .header("authorization", "Bearer tok-session")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
    };
    let res = del(app.clone()).await;
    assert_eq!(res.status(), 200);
    let v = body_val(res).await;
    assert_eq!(v["success"], true);
    assert_eq!(v["hasBundled"], false);
    assert!(!stored.exists());
    // Second DELETE and invalid-id DELETE → 404 shape; index is empty again.
    let res = del(app.clone()).await;
    assert_eq!(res.status(), 404);
    assert_eq!(
        body_val(res).await["error"],
        "No uploaded art for this card"
    );
    // Bundled layer → hasBundled true after removing the user copy.
    let bundled = dir.path().join("shared/card-art");
    write_png(&bundled.join("ca-known.png"), b"B");
    upload_ok(&app, "ca-known", "ca_small.png").await;
    let res = del(app.clone()).await;
    assert_eq!(body_val(res).await["hasBundled"], true);
    // PUT (other method) rides the proxy — Node's router falls through to 404.
    let put = Request::put("/api/card-art/ca-known")
        .header("authorization", "Bearer tok-session")
        .body(Body::empty())
        .unwrap();
    assert_proxied(&app, put, "PUT upload").await;
}

#[tokio::test]
async fn write_routes_native_even_with_empty_rust_routes() {
    let dir = tempfile::tempdir().unwrap();
    let shared = write_shared(dir.path());
    let conn = seeded_db(dir.path(), "db.sqlite");
    card(&conn, "ca-known", "s1", "en", None);
    drop(conn);
    let node = spawn_fake_node().await;
    // #196 removed the kill switch: with `catalog_art` NOT named, both write
    // legs still answer natively (Node is never consulted).
    let app = router_for(
        dir.path().join("db.sqlite"),
        &[],
        &format!("http://{node}"),
        Some(shared),
        None,
    );
    assert_anonymous_writes_denied(&app, "/api/card-art/ca-known").await;
    let res = app
        .clone()
        .oneshot(post_json("/api/card-art/ca-known", SESS, "{}"))
        .await
        .unwrap();
    assert!(res.headers().get("x-node").is_none(), "POST stays native");
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_val(res).await["error"], "No image supplied");
    let res = app
        .oneshot(
            Request::delete("/api/card-art/ca-known")
                .header("authorization", "Bearer tok-session")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(res.headers().get("x-node").is_none(), "DELETE stays native");
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_val(res).await["error"],
        "No uploaded art for this card"
    );
}
