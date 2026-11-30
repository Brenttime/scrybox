use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::extract::Request;
use axum::http::HeaderMap;
use axum::http::HeaderName;
use axum::http::StatusCode;
use axum::http::header;
use rusqlite::Connection;
use scrybox_server::AppState;
use scrybox_server::Config;
use scrybox_server::app;
use scrybox_server::name_index::NameIndex;
use scrybox_server::name_index::OwnedCache;
use serde_json::Value;
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use tower::ServiceExt;

/// A failed `Result` here means the harness built a broken fixture — the
/// same programmer error `unwrap()` reports. Panicking aborts the running
/// test; no production path ever reaches these helpers.
#[track_caller]
pub(crate) fn fixture<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    // INFALLIBLE: reached only from test-harness code; a panic here is the
    // harness reporting a broken fixture (RUST-STANDARDS tests policy).
    result.expect("search fixture")
}

/// An absent `Option` here means a test asserted against a shape it just
/// asked the server to produce — the same programmer error `unwrap()`.
#[track_caller]
pub(crate) fn given<T>(option: Option<T>) -> T {
    // INFALLIBLE: reached only from test-harness code; a panic here is the
    // harness asserting against a shape it just asked the server to produce.
    option.expect("search expectation")
}

/// Lock one of the in-process stub mutexes. A poisoned mutex here means a
/// previous test panicked while holding it — a red suite either way.
#[track_caller]
pub(crate) fn shared<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // INFALLIBLE: these mutexes guard in-process test state only; nothing
    // user-controlled runs while they are held, so they can never be poisoned.
    mutex.lock().expect("search stub lock")
}

/// `card_cache` columns in fixture table order, plus the appended `owned_qty`.
pub(crate) fn card_keys() -> Vec<&'static str> {
    vec![
        "id", "name", "supertype", "subtypes", "types", "rarity", "set_id", "set_name", "number",
        "image_url", "price_trend", "price_normal", "price_holofoil", "price_currency",
        "price_source", "cmc", "color_identity", "language", "printed_name",
        "tcgplayer_product_id", "last_updated", "tcgplayer_url", "cardmarket_url", "price_etched",
        "oracle_id", "scryfall_search_eligible", "oracle_text", "oracle_faces", "price_estimated",
        "owned_qty",
    ]
}

pub(crate) fn seeded_db(dir: &std::path::Path) -> PathBuf {
    let path = dir.join("search-test.db");
    let conn = fixture(Connection::open(&path));fixture(
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS collection_snapshot (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE IF NOT EXISTS deck_list_revision (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL DEFAULT 0);
         INSERT OR IGNORE INTO collection_snapshot (id, revision) VALUES (1, 0);
         INSERT OR IGNORE INTO deck_list_revision (id, revision) VALUES (1, 0);",
    )
    );fixture(
    conn.execute_batch(include_str!("../schema_fixture.sql")));fixture(
    // Node's db.js owns this migration; the q leg shares the table, so the
    // fixture mirrors it.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS collection_query_cache (
           query TEXT NOT NULL, lang TEXT NOT NULL DEFAULT '', names TEXT NOT NULL,
           upstream_total INTEGER, fetched_count INTEGER NOT NULL DEFAULT 0,
           complete INTEGER NOT NULL DEFAULT 1, resolved_at INTEGER NOT NULL,
           expires_at INTEGER NOT NULL, PRIMARY KEY (query, lang));",
    )
    );fixture(
    conn.execute_batch(
        "
        INSERT INTO users (id, username, password_hash, role, share_token, api_key)
          VALUES (1, 'u1', 'x', 'admin', 'share1', 'tok-api'),
                 (2, 'u2', 'x', 'member', 'share2', NULL);
        INSERT INTO sessions (token, user_id, expires_at)
          VALUES ('tok-session', 1, '2099-01-01 00:00:00');
        INSERT INTO card_cache (id, name, supertype, subtypes, types, rarity, set_id, set_name, number,
                                image_url, price_trend, price_normal, price_holofoil, price_currency,
                                price_source, cmc, color_identity, language, printed_name,
                                tcgplayer_product_id, last_updated, tcgplayer_url, cardmarket_url,
                                price_etched, oracle_id, scryfall_search_eligible, oracle_text,
                                oracle_faces, price_estimated)
          VALUES
            ('cc1', 'Sol Ring', 'Artifact', '[\"Artifact\"]', '[]', 'Uncommon', 'brc',
             'The Brothers'' War Commander', '160', 'https://x/1.jpg', 4.01, 4.01, NULL, 'USD',
             'tcgplayer', 1, '[]', 'English', 'Sol Ring', 123, '2026-01-01 00:00:00', NULL, NULL,
             NULL, NULL, NULL, '{\"a\":1}', NULL, 0),
            ('cc2', 'Plains', 'Basic Land', '[\"Land\"]', '[\"Land\"]', 'Common', '3ed', 'The Dark',
             '2', NULL, NULL, NULL, NULL, 'USD', NULL, 0, '[]', 'English', NULL, NULL,
             '2026-01-01 00:00:00', NULL, NULL, NULL, NULL, NULL, NULL, NULL, 0),
            ('cc6', 'Sol Ring', 'Artifact', '[\"Artifact\"]', '[]', 'Uncommon', 'lea', 'Alpha', '1',
             NULL, 2.5, NULL, 3.5, 'USD', NULL, 1.0, '[]', 'English', NULL, NULL,
             '2026-01-01 00:00:00', NULL, NULL, NULL, NULL, NULL, NULL, NULL, 0),
            ('cc7', 'SOL RING ', 'Artifact', '', '[]', 'Uncommon', '2ed', 'Unlimited', '1', NULL,
             NULL, NULL, NULL, 'USD', NULL, 1, '[]', 'English', NULL, NULL,
             '2026-01-01 00:00:00', NULL, NULL, NULL, NULL, NULL, NULL, NULL, 0),
            ('cc-ja', 'ソール・リング', 'Artifact', '[\"Artifact\"]', '[]', 'Uncommon', 'jmp',
             'Jumpstart', '1', NULL, 3.0, NULL, NULL, 'USD', NULL, 1, '[]', 'Japanese', 'Sol Ring',
             NULL, '2026-01-01 00:00:00', NULL, NULL, NULL, NULL, NULL, NULL, NULL, 0);
        INSERT INTO collection (id, card_id, quantity, condition, printing, language, purchase_price,
                                added_at, notes, is_trade, user_id, is_proxy)
          VALUES (1, 'cc1', 2, 'Near Mint', 'Normal', 'English', 0.0, '2024-01-05 00:00:00', '', 0, 1, 0),
                 (2, 'cc6', 1, 'Near Mint', 'Normal', 'English', NULL, '2024-01-04 00:00:00', '', 0, 1, 0),
                 (3, 'cc7', 1, 'Near Mint', 'Normal', 'English', NULL, '2024-01-03 00:00:00', '', 0, 1, 0),
                 (4, 'cc1', 5, 'Near Mint', 'Normal', 'English', NULL, '2024-01-06 00:00:00', '', 0, 2, 0);
        INSERT INTO collection_read_revision (id, revision) VALUES (1, 1);
        ",
    )
    );
    path
}

pub(crate) fn router_for(db_path: PathBuf, routes: &[&str], upstream: &str) -> Router {
    let cfg = Config {
        bind: fixture("127.0.0.1:0".parse()),
        node_upstream: upstream.to_string(),
        static_dir: None,
        rust_routes: routes.iter().map(ToString::to_string).collect::<BTreeSet<_>>(),
        db_path: Some(db_path),
        sidecar_url: None,
    };
    // Keep the suite hermetic: the stale background refresh POSTs to
    // st.scry's base (api.scryfall.com by default). The dedicated refresh
    // case re-enables it against a mock Scry.
    let mut st = AppState::new(cfg);
    st.stale_refresh = false;
    app(st)
}

/// `router_for` pinned to sidecar mode (`LOCAL_SCRYFALL` parity): the collq
/// walk/durable legs answer, and the iter-14 upstream-mode SQLite answer legs
/// (answerLocally / Oracle-Tag-local) stand down — they are Node-parity arms
/// for the mode WITHOUT a sidecar. Collq tests that pin walk behaviour
/// (durable headers, out-of-subset proxy) use this.
pub(crate) fn router_for_sidecar_mode(db_path: PathBuf, routes: &[&str], upstream: &str) -> Router {
    let cfg = Config {
        bind: fixture("127.0.0.1:0".parse()),
        node_upstream: upstream.to_string(),
        static_dir: None,
        rust_routes: routes.iter().map(ToString::to_string).collect::<BTreeSet<_>>(),
        db_path: Some(db_path),
        sidecar_url: None,
    };
    let mut st = AppState::new(cfg);
    st.stale_refresh = false;
    st.local_scrayfall = true;
    app(st)
}

/// Like `router_for`, but pins Scry to a mock — the iter-10 live merge leg
/// talks to st.scry and must never touch api.scryfall.com from the suite.
pub(crate) fn router_for_live(db_path: PathBuf, routes: &[&str], upstream: &str, scry: scrybox_server::scryfall::Scry) -> Router {
    let cfg = Config {
        bind: fixture("127.0.0.1:0".parse()),
        node_upstream: upstream.to_string(),
        static_dir: None,
        rust_routes: routes.iter().map(ToString::to_string).collect::<BTreeSet<_>>(),
        db_path: Some(db_path),
        sidecar_url: None,
    };
    let mut st = AppState::new(cfg);
    st.stale_refresh = false;
    st.scry = Arc::new(scry);
    app(st)
}

pub(crate) async fn get(r: &Router, path: &str, headers: &[(&str, &str)]) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut req = fixture(Request::builder()
        .method("GET")
        .uri(path)
        .extension(ConnectInfo(next_peer()))
        .body(Body::empty())
        );
    for (k, v) in headers {
        req.headers_mut().insert(fixture(
            header::HeaderName::from_bytes(k.as_bytes())),fixture(
            v.parse()),
        );
    }
    let res = fixture(r.clone().oneshot(req).await);
    let (parts, body) = res.into_parts();
    (parts.status, parts.headers,fixture( axum::body::to_bytes(body, usize::MAX).await).to_vec())
}

pub(crate) fn auth() -> Vec<(&'static str, &'static str)> {
    vec![("authorization", "Bearer tok-session")]
}

pub(crate) async fn get_json(r: &Router, path: &str) -> (StatusCode, HeaderMap, Value) {
    let (s, h, b) = get(r, path, &auth()).await;
    (s, h,fixture( serde_json::from_slice(&b)))
}

/// The handlers take `ConnectInfo` (searchLimiter keys by client IP since
/// lane-B iter-5's 6e24334); oneshot requests must carry it explicitly
/// (`scan_match_route.rs` precedent). A fresh address per request also gives
/// every request its own process-global searchLimiter bucket, so tests
/// never race each other's 300/15min window.
pub(crate) fn next_peer() -> SocketAddr {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    SocketAddr::from((
        std::net::Ipv4Addr::new(10, 199, (n / 250) as u8, (n % 250) as u8 + 1),
        41000,
    ))
}

pub(crate) async fn post(
    r: &Router,
    path: &str,
    headers: &[(&str, &str)],
    body: &'static str,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut req = fixture(Request::builder()
        .method("POST")
        .uri(path)
        .extension(ConnectInfo(next_peer()))
        .body(Body::from(body))
        );
    for (k, v) in headers {
        req.headers_mut().insert(fixture(
            header::HeaderName::from_bytes(k.as_bytes())),fixture(
            v.parse()),
        );
    }
    let res = fixture(r.clone().oneshot(req).await);
    let (parts, body) = res.into_parts();
    (parts.status, parts.headers,fixture( axum::body::to_bytes(body, usize::MAX).await).to_vec())
}

pub(crate) fn json_ct() -> Vec<(&'static str, &'static str)> {
    let mut h = auth();
    h.push(("content-type", "application/json"));
    h
}

/// Add distinctive rows to the seeded DB and bump the revision past every
/// earlier entry so both caches and the name index treat it as a fresh state.
pub(crate) fn seed_extra(path: &std::path::Path) {
    let conn = fixture(Connection::open(path));fixture(
    conn.execute_batch(
        "
        INSERT INTO card_cache (id, name, supertype, subtypes, types, rarity, set_id, set_name,
                                number, language, printed_name, price_estimated)
          VALUES ('cc8',  'Zz Zorv',           'Artifact', '[]', '[]', 'Rare', 'brc', 'Extra', '9',
                  'English', 'Sol Ring', 0),
                 ('cc9',  'Sol Ringg Variant', 'Artifact', '[]', '[]', 'Rare', 'brc', 'Extra', '8',
                  'English', NULL,       0),
                 ('cc10', 'Plainville',        'Land',     '[]', '[]', 'Rare', 'brc', 'Extra', '7',
                  'English', 'the PLAINS of paper', 0),
                 ('cc11', '100_Card',          'Land',     '[]', '[]', 'Rare', 'brc', 'Extra', '6',
                  'English', NULL,       0),
                 ('cc12', '100XCard',          'Land',     '[]', '[]', 'Rare', 'brc', 'Extra', '5',
                  'English', NULL,       0),
                 ('cc13', 'ソールテスト',      'Artifact', '[]', '[]', 'Rare', 'brc', 'Extra', '4',
                  'English', NULL,       0);
        UPDATE collection_read_revision SET revision = 10 WHERE id = 1;
        ",
    )
    );
}

pub(crate) fn router_for_idx(db_path: PathBuf, routes: &[&str], upstream: &str, idx: NameIndex) -> Router {
    router_for_idx_owned(db_path, routes, upstream, idx, OwnedCache::new())
}

/// Pinned name index + owned cache pair for routers that need both.
pub(crate) struct IdxOwned {
    pub(crate) idx: NameIndex,
    pub(crate) owned: OwnedCache,
}

pub(crate) fn router_for_idx_owned(
    db_path: PathBuf,
    routes: &[&str],
    upstream: &str,
    idx: NameIndex,
    owned: OwnedCache,
) -> Router {
    router_for_idx_owned_sidecar(db_path, routes, upstream, IdxOwned { idx, owned }, None)
}

pub(crate) fn router_for_idx_owned_sidecar(
    db_path: PathBuf,
    routes: &[&str],
    upstream: &str,
    pins: IdxOwned,
    sidecar_url: Option<String>,
) -> Router {
    let is_sidecar = sidecar_url.is_some();
    let cfg = Config {
        bind: fixture("127.0.0.1:0".parse()),
        node_upstream: upstream.to_string(),
        static_dir: None,
        rust_routes: routes.iter().map(ToString::to_string).collect::<BTreeSet<_>>(),
        db_path: Some(db_path),
        sidecar_url,
    };
    let mut st = AppState::new(cfg);
    st.stale_refresh = false;
    // Sidecar URL set = the parity harness's sidecar mode (LOCAL_SCRYFALL on
    // both sides): the engine answers EVERY collection-q, card_cache SQL is
    // outage-fallback only. Upstream mode (no sidecar) gets the SQLite answer
    // legs (collq local rows / Oracle-Tag-local).
    st.local_scrayfall = is_sidecar;
    st.name_index = Arc::new(pins.idx);
    st.owned_index = Arc::new(pins.owned);
    app(st)
}

pub(crate) fn sidecar_router(path: PathBuf, upstream: &str, sidecar: &str) -> Router {
    router_for_idx_owned_sidecar(
        path,
        &["search", "search_sidecar"],
        upstream,
        IdxOwned { idx: NameIndex::new(), owned: OwnedCache::new() },
        Some(sidecar.to_string()),
    )
}

pub(crate) fn sidecar_state(path: PathBuf, upstream: &str, sidecar: &str) -> AppState {
    let cfg = Config {
        bind: fixture("127.0.0.1:0".parse()),
        node_upstream: upstream.to_string(),
        static_dir: None,
        rust_routes: ["search".to_string(), "search_sidecar".to_string()]
            .into_iter()
            .collect::<BTreeSet<_>>(),
        db_path: Some(path),
        sidecar_url: Some(sidecar.to_string()),
    };
    let mut st = AppState::new(cfg);
    st.stale_refresh = false;
    // A wired sidecar IS sidecar mode (LOCAL_SCRYFALL parity): the walk legs
    // answer; the iter-14 upstream-mode SQLite answer legs must stand down.
    st.local_scrayfall = true;
    st
}

pub(crate) async fn burst(r: &Router, url: &str) -> Vec<(StatusCode, HeaderMap, Vec<u8>)> {
    let mut handles = Vec::new();
    for _ in 0..8 {
        let r = r.clone();
        let u = url.to_string();
        handles.push(tokio::spawn(async move {
            let req = fixture(Request::builder()
                .method("GET")
                .uri(u)
                .extension(ConnectInfo(fixture(
                    "127.0.0.1:55555".parse::<SocketAddr>()),
                ))
                .header("authorization", "Bearer tok-session")
                .extension(ConnectInfo(next_peer()))
                .body(Body::empty())
                );
            let res = fixture(r.oneshot(req).await);
            let (parts, body) = res.into_parts();
            (
                parts.status,
                parts.headers,fixture(
                axum::body::to_bytes(body, usize::MAX).await).to_vec(),
            )
        }));
    }
    let mut hits = Vec::new();
    for h in handles {
        hits.push(fixture(h.await));
    }
    hits
}

/// One durable `collection_query_cache` row to seed (see `seed_cqc`).
pub(crate) struct CqcSeed<'a> {
    pub(crate) query: &'a str,
    pub(crate) lang: &'a str,
    pub(crate) names: &'a str,
    pub(crate) total: i64,
    pub(crate) complete: i64,
    pub(crate) resolved_at: i64,
}

/// Seed one durable `collection_query_cache` row (Node's own upsert shape).
pub(crate) fn seed_cqc(path: &std::path::Path, seed: &CqcSeed<'_>) {
    let CqcSeed { query, lang, names, total, complete, resolved_at } = *seed;
    let conn = fixture(Connection::open(path));fixture(
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS collection_query_cache (
           query TEXT NOT NULL, lang TEXT NOT NULL DEFAULT '', names TEXT NOT NULL,
           upstream_total INTEGER, fetched_count INTEGER NOT NULL DEFAULT 0,
           complete INTEGER NOT NULL DEFAULT 1, resolved_at INTEGER NOT NULL,
           expires_at INTEGER NOT NULL, PRIMARY KEY (query, lang));",
    )
    );fixture(
    conn.execute(
        "INSERT OR REPLACE INTO collection_query_cache (query, lang, names, upstream_total, fetched_count, complete, resolved_at, expires_at)
         VALUES (?, ?, ?, ?, 3, ?, ?, ?)",
        rusqlite::params![query, lang, names, total, complete, resolved_at, resolved_at + 7 * 24 * 3600 * 1000],
    )
    );
}

pub(crate) fn now_ms() -> i64 {fixture(
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        )
        .as_millis() as i64
}

pub(crate) fn cqc_row(path: &std::path::Path, query: &str, lang: &str) -> Option<(String, Option<i64>, i64)> {
    let conn = fixture(Connection::open(path));fixture(
    conn.execute(
        "CREATE TABLE IF NOT EXISTS collection_query_cache (
           query TEXT NOT NULL, lang TEXT NOT NULL DEFAULT '', names TEXT NOT NULL,
           upstream_total INTEGER, fetched_count INTEGER NOT NULL DEFAULT 0,
           complete INTEGER NOT NULL DEFAULT 1, resolved_at INTEGER NOT NULL,
           expires_at INTEGER NOT NULL, PRIMARY KEY (query, lang));",
        [],
    )
    );
    let mut stmt = fixture(conn
        .prepare("SELECT names, upstream_total, complete FROM collection_query_cache WHERE query = ? AND lang = ?")
        );
    let mut rows = fixture(stmt.query(rusqlite::params![query, lang]));
    fixture(rows.next()).map(|r| {
        (fixture(
            r.get::<_, String>(0)),
            fixture(r.get::<_, Option<i64>>(1)),fixture(
            r.get::<_, i64>(2)),
        )
    })
}

/// The exact response key order of the q leg (ownedByNames projection +
/// `base_rarity`). `oracle_id/price_etched` distinguish it from /api/collection.
pub(crate) fn q_row_keys() -> Vec<&'static str> {
    vec![
        "entry_id", "card_id", "quantity", "condition", "printing", "language", "purchase_price",
        "added_at", "is_trade", "notes", "is_proxy", "oracle_id", "name", "printed_name",
        "supertype", "subtypes", "types", "cmc", "color_identity", "rarity", "set_id", "set_name",
        "number", "image_url", "price_trend", "price_normal", "price_holofoil", "price_etched",
        "price_currency", "price_source", "price_estimated", "tcgplayer_url", "cardmarket_url",
        "tcgplayer_product_id", "base_rarity",
    ]
}

/// Extra rows the collection leg exercises: a Japanese printing that matches
/// ONLY via `printed_name` (the leg must ignore `lang` — owners see every
/// language they own), a promo pair whose collector numbers both CAST to 0
/// (the numberClause guard from the #regression), and a zero-quantity row.
pub(crate) fn owned_extra_db(dir: &std::path::Path) -> PathBuf {
    let path = seeded_db(dir);
    let conn = fixture(Connection::open(&path));fixture(
    conn.execute_batch(
        "
        INSERT INTO collection (id, card_id, quantity, user_id) VALUES (10, 'cc-ja', 2, 1);
        INSERT INTO collection (id, card_id, quantity, user_id) VALUES (11, 'cc2', 3, 1);
        INSERT INTO card_cache (id, name, supertype, subtypes, types, rarity, set_id, set_name, number,
                                language, price_estimated)
          VALUES ('cc-promo1', 'Promo X', 'Land', '[]', '[]', 'Common', 'p1', 'Promo One', 'TG12', 'English', 0),
                 ('cc-promo2', 'Promo X', 'Land', '[]', '[]', 'Common', 'p2', 'Promo Two', 'SV49', 'English', 0);
        INSERT INTO collection (id, card_id, quantity, user_id) VALUES (12, 'cc-promo1', 1, 1), (13, 'cc-promo2', 1, 1);
        INSERT INTO card_cache (id, name, supertype, subtypes, types, rarity, set_id, set_name, number,
                                language, price_estimated)
          VALUES ('cc-dead', 'Zerocard', 'Land', '[]', '[]', 'Common', 'p3', 'Zero Set', '1', 'English', 0);
        INSERT INTO collection (id, card_id, quantity, user_id) VALUES (14, 'cc-dead', 0, 1);
        INSERT INTO sessions (token, user_id, expires_at) VALUES ('tok-u2', 2, '2099-01-01 00:00:00');
        ",
    )
    );
    path
}

pub(crate) fn card_ids(body: &Value) -> Vec<String> {given(
    body.as_array()
        )
        .iter()
        .map(|c|given( c["id"].as_str()).to_string())
        .collect()
}
