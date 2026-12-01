//! Table-driven security sweep over EVERY native `/api` route.
//!
//! One router on a fully migrated database (`migrations::migrate` on an
//! empty file, i.e. the real production schema) with four principals:
//! an admin, member A (owns every seeded resource), member B (the attacker,
//! owns one collection entry + one deck to use as cross-references) and an
//! API key belonging to A. For each row of [`ROUTES`] the sweep checks:
//!
//! 1. auth bypass: no token, a bogus token and an EXPIRED session all get
//!    401 on every protected route (public routes are listed explicitly);
//! 2. API keys are read-only: A's API key on every non-GET route gets the
//!    403 read-only answer and never reaches the handler;
//! 3. admin-only routes answer 403 to a member;
//! 4. cross-user isolation: B acting on A's resource ids never gets a 2xx
//!    read of A's data, and after every B request A's rows are
//!    byte-identical (fingerprint of every user-owned table);
//! 5. security headers: every response above (401/403/404/2xx alike)
//!    carries the helmet twin set.
//!
//! Hermetic: STANDALONE (empty `node_upstream`), and every request that could
//! reach an upstream fetch is rejected before it (auth/ownership), so the
//! sweep never touches the network. A per-request timeout turns a hang into
//! a test failure naming the route.
#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy; clippy allow-*-in-tests does not reach helpers)"
)]

use std::{net::SocketAddr, time::Duration};

use axum::{
    body::Body,
    extract::Request,
    http::{HeaderMap, StatusCode},
};
use rusqlite::Connection;
use tower::ServiceExt;

use scrybox_server::{
    app,
    auth_support::uuid_v4,
    migrations::{migrate, MigOpts},
    AppState, Config,
};

const ADMIN_TOKEN: &str = "sess-admin";
const A_TOKEN: &str = "sess-a";
const B_TOKEN: &str = "sess-b";
const EXPIRED_TOKEN: &str = "sess-a-expired";
const A_API_KEY: &str = "apikey-a-0123456789";

// A's resource ids (B's attack targets).
const A_DECK: i64 = 10;
const A_LIST: i64 = 20;
const A_ENTRY: i64 = 30;
const A_RUN: i64 = 40;
const A_AUTHOR: i64 = 50;
// B's own resources, used as cross-references in B's requests.
const B_DECK: i64 = 11;
const B_ENTRY: i64 = 31;

/// Who may call a route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    /// Any logged-in user (session; API key only on GET).
    User,
    /// Admin role only (members get 403).
    Admin,
}

/// One route under test. `path` uses A's ids so the same row doubles as a
/// cross-user attack when B sends it.
struct Route {
    method: &'static str,
    path: &'static str,
    body: Option<&'static str>,
    access: Access,
}

const fn r(method: &'static str, path: &'static str, body: Option<&'static str>) -> Route {
    Route {
        method,
        path,
        body,
        access: Access::User,
    }
}

const fn admin(method: &'static str, path: &'static str, body: Option<&'static str>) -> Route {
    Route {
        method,
        path,
        body,
        access: Access::Admin,
    }
}

/// Every protected native route (route_mounts.rs + lib.rs), with the methods
/// its handler serves. Paths carry A's resource ids.
const ROUTES: &[Route] = &[
    // collection
    r("GET", "/api/collection", None),
    r("POST", "/api/collection", Some(r#"{"card_id":"card-a","quantity":1}"#)),
    r("GET", "/api/collection/cardlist", None),
    r("POST", "/api/collection/bulk", Some(r#"{"entry_ids":[30],"action":"delete"}"#)),
    r("POST", "/api/collection/bulk-add", Some(r#"{"cards":[{"card_id":"card-a","quantity":1}]}"#)),
    r("PUT", "/api/collection/30", Some(r#"{"quantity":9,"notes":"pwned"}"#)),
    r("DELETE", "/api/collection/30", None),
    // search / stats
    r("GET", "/api/search?q=x", None),
    r("GET", "/api/stats", None),
    r("GET", "/api/stats/history", None),
    r("GET", "/api/stats/networth", None),
    r("GET", "/api/stats/top-mover", None),
    r("GET", "/api/stats/commander-of-the-day", None),
    r("GET", "/api/search-history", None),
    r("PUT", "/api/search-history", Some(r#"{"history":[]}"#)),
    // cards meta / tags
    r("GET", "/api/cards/card-a/oracle", None),
    r("GET", "/api/cards/card-a/oracle-tags", None),
    r("GET", "/api/cards/role-tags", None),
    r("GET", "/api/cards/tag-stats", None),
    r("POST", "/api/cards/highlight", Some(r#"{"card_ids":["card-a"]}"#)),
    r("GET", "/api/cards/card-a/decks", None),
    r("GET", "/api/cards/card-a/price-history", None),
    r("GET", "/api/suggest?q=x", None),
    // settings
    r("GET", "/api/settings", None),
    r("PUT", "/api/settings", Some(r#"{"share_enabled":true}"#)),
    // decks
    r("GET", "/api/decks", None),
    r("POST", "/api/decks", Some(r#"{"name":"new deck"}"#)),
    r("GET", "/api/decks/card-matches?card_ids=card-a", None),
    r("GET", "/api/decks/10", None),
    r("PUT", "/api/decks/10", Some(r#"{"name":"pwned"}"#)),
    r("DELETE", "/api/decks/10", None),
    r("GET", "/api/decks/10/locations", None),
    r("GET", "/api/decks/10/combos", None),
    r("GET", "/api/decks/10/synergy", None),
    r("POST", "/api/decks/10/cards", Some(r#"{"card_id":"card-b","quantity":4}"#)),
    r("PUT", "/api/decks/10/cards/card-a", Some(r#"{"quantity":7}"#)),
    r("DELETE", "/api/decks/10/cards/card-a", None),
    r("POST", "/api/decks/10/register-collection", Some("{}")),
    r("POST", "/api/decks/10/checkout", Some("{}")),
    r("POST", "/api/decks/10/return", Some("{}")),
    // lists
    r("GET", "/api/lists", None),
    r("POST", "/api/lists", Some(r#"{"name":"new list"}"#)),
    r("PUT", "/api/lists/order", Some(r#"{"order":[20,21]}"#)),
    r("GET", "/api/lists/card-matches?card_ids=card-a", None),
    r("GET", "/api/lists/20", None),
    r("PUT", "/api/lists/20", Some(r#"{"name":"pwned"}"#)),
    r("DELETE", "/api/lists/20", None),
    r("GET", "/api/lists/20/cardlist", None),
    r("POST", "/api/lists/20/cards", Some(r#"{"card_id":"card-b","quantity":3}"#)),
    r("POST", "/api/lists/20/cards/bulk", Some(r#"{"cards":[{"card_id":"card-b","quantity":1}]}"#)),
    r("POST", "/api/lists/20/cards/bulk-remove", Some(r#"{"cards":["card-a"]}"#)),
    r("POST", "/api/lists/20/remove-from-collection", Some("{}")),
    r("GET", "/api/lists/20/cheapest-printings", None),
    r("PUT", "/api/lists/20/cards/card-a/printing", Some(r#"{"card_id":"card-b"}"#)),
    r("DELETE", "/api/lists/20/cards/card-a", None),
    // import / export / limited / secret lair / precons
    r("GET", "/api/export", None),
    r("POST", "/api/import", Some(r#"{"cards":[]}"#)),
    r("POST", "/api/limited/analyze", Some(r#"{"decklist":""}"#)),
    r("GET", "/api/secret-lair", None),
    r("POST", "/api/secret-lair/preview", Some("{}")),
    r("POST", "/api/secret-lair/add", Some("{}")),
    r("GET", "/api/precons", None),
    r("POST", "/api/precons/import", Some("{}")),
    // marketplace
    r("GET", "/api/marketplace/accounts", None),
    r("GET", "/api/marketplace/recent/manapool", None),
    r("POST", "/api/marketplace/preview", Some("{}")),
    r("POST", "/api/marketplace/add", Some("{}")),
    // moxfield
    r("GET", "/api/moxfield", None),
    r("POST", "/api/moxfield/authors", Some(r#"{"username":"someone"}"#)),
    r("DELETE", "/api/moxfield/authors/50", None),
    r("POST", "/api/moxfield/authors/50/sync-decklist", Some("{}")),
    r("POST", "/api/moxfield/authors/50/sync-contents", Some("{}")),
    r("POST", "/api/moxfield/decks/pubA/sync", Some("{}")),
    r("PUT", "/api/moxfield/decks/pubA", Some("{}")),
    // manabox sync
    r("POST", "/api/manabox-sync/preview", Some("{}")),
    r("POST", "/api/manabox-sync/apply", Some("{}")),
    r("GET", "/api/manabox-sync/runs", None),
    r("GET", "/api/manabox-sync/runs/40/report", None),
    // card art / scan
    r("GET", "/api/card-art/index", None),
    r("GET", "/api/scan-sets", None),
    r("POST", "/api/scan-match", Some("{}")),
    r("GET", "/api/cardscan/status", None),
    r("POST", "/api/cardscan/scan", Some("{}")),
    // admin
    admin("GET", "/api/admin/users", None),
    admin("POST", "/api/admin/users", Some(r#"{"username":"evil","password":"evilpass123"}"#)),
    admin("PUT", "/api/admin/users/2", Some(r#"{"role":"admin"}"#)),
    admin("DELETE", "/api/admin/users/2", None),
    admin("GET", "/api/admin/backups", None),
    admin("POST", "/api/admin/backups", Some("{}")),
    admin("GET", "/api/admin/backups/x.db/download", None),
    admin("GET", "/api/admin/catalogs", None),
    admin("GET", "/api/admin/catalogs/languages", None),
    admin("GET", "/api/admin/catalogs/progress", None),
    admin("POST", "/api/admin/catalogs/build", Some("{}")),
    admin("POST", "/api/admin/catalogs/stop", Some("{}")),
    admin("GET", "/api/admin/models", None),
    admin("POST", "/api/admin/models/download", Some("{}")),
    admin("GET", "/api/admin/models/scan-index", None),
    admin("POST", "/api/admin/models/scan-index/refresh", Some("{}")),
    admin("POST", "/api/admin/seed-cards", Some("{}")),
];

/// Routes that B, acting on A's ids, must answer with a non-2xx: reads of a
/// single A-owned resource (writes are judged by the DB fingerprint, since
/// some write handlers answer 200 with zero rows affected by design).
const A_SCOPED_READS: &[&str] = &[
    "/api/decks/10",
    "/api/decks/10/locations",
    "/api/decks/10/combos",
    "/api/decks/10/synergy",
    "/api/lists/20",
    "/api/lists/20/cardlist",
    "/api/lists/20/cheapest-printings",
    "/api/manabox-sync/runs/40/report",
];

/// The helmet twin every native response must carry (secheaders.rs).
const SEC_HEADERS: &[(&str, &str)] = &[
    ("x-content-type-options", "nosniff"),
    ("x-frame-options", "SAMEORIGIN"),
    ("referrer-policy", "no-referrer"),
    ("cross-origin-opener-policy", "same-origin"),
    ("cross-origin-resource-policy", "same-origin"),
    ("x-permitted-cross-domain-policies", "none"),
];

fn seed_db() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("scrybox-sweep-{}", uuid_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bindarr.db");
    std::fs::write(&path, []).unwrap();
    let conn = Connection::open(&path).unwrap();
    migrate(&conn, &path, &MigOpts::default()).unwrap();
    conn.execute_batch(&format!(
        "INSERT INTO users (id, username, password_hash, role, share_token, share_enabled, api_key)
           VALUES (1,'root','x','admin','tok-root',0,NULL),
                  (2,'alice','x','member','tok-alice',1,'{A_API_KEY}'),
                  (3,'bob','x','member','tok-bob',0,NULL);
         INSERT INTO sessions (token, user_id, expires_at) VALUES
           ('{ADMIN_TOKEN}',1,'2099-01-01 00:00:00'),
           ('{A_TOKEN}',2,'2099-01-01 00:00:00'),
           ('{B_TOKEN}',3,'2099-01-01 00:00:00'),
           ('{EXPIRED_TOKEN}',2,'2000-01-01 00:00:00');
         INSERT INTO card_cache (id, oracle_id, name, set_id, set_name, number, rarity, price_normal)
           VALUES ('card-a','orc-a','Alpha Card','tst','Test Set','1','rare',1.5),
                  ('card-b','orc-b','Beta Card','tst','Test Set','2','common',0.25);
         INSERT INTO decks (id, user_id, name, description, moxfield_public_id)
           VALUES ({A_DECK},2,'A deck','secret A deck','pubA'),({B_DECK},3,'B deck','',NULL);
         INSERT INTO deck_cards (deck_id, card_id, quantity) VALUES ({A_DECK},'card-a',2),({B_DECK},'card-b',1);
         INSERT INTO card_lists (id, user_id, name, description, sort_order)
           VALUES ({A_LIST},2,'A list','secret A list',0),(21,3,'B list','',0);
         INSERT INTO list_cards (list_id, card_id, quantity) VALUES ({A_LIST},'card-a',1);
         INSERT INTO collection (id, card_id, quantity, user_id, notes)
           VALUES ({A_ENTRY},'card-a',1,2,'A note'),({B_ENTRY},'card-b',1,3,'');
         INSERT INTO manabox_sync_runs (id, user_id, summary, report)
           VALUES ({A_RUN},2,'{{}}','{{\"secret\":\"A report\"}}');
         INSERT INTO moxfield_authors (id, user_id, moxfield_user) VALUES ({A_AUTHOR},2,'alice_mfx');
         INSERT INTO search_history (user_id, data) VALUES (2, X'5B5D');"
    ))
    .unwrap();
    path
}

/// Snapshot of every user-owned row of A (and the users table): any change
/// made by another principal shows up as a diff.
fn fingerprint(path: &std::path::Path) -> Vec<String> {
    let conn = Connection::open(path).unwrap();
    let queries = [
        "SELECT 'users', id, username, role, share_enabled, api_key, password_hash FROM users ORDER BY id",
        "SELECT 'decks', id, name, description, checked_out FROM decks WHERE user_id = 2 ORDER BY id",
        "SELECT 'deck_cards', deck_id, card_id, quantity, checked_out FROM deck_cards WHERE deck_id = 10 ORDER BY card_id",
        "SELECT 'lists', id, name, description, sort_order FROM card_lists WHERE user_id = 2 ORDER BY id",
        "SELECT 'list_cards', list_id, card_id, quantity FROM list_cards WHERE list_id = 20 ORDER BY card_id",
        "SELECT 'collection', id, card_id, quantity, notes, is_trade FROM collection WHERE user_id = 2 ORDER BY id",
        "SELECT 'runs', id, report FROM manabox_sync_runs WHERE user_id = 2 ORDER BY id",
        "SELECT 'authors', id, moxfield_user FROM moxfield_authors WHERE user_id = 2 ORDER BY id",
        "SELECT 'history', user_id, hex(data) FROM search_history WHERE user_id = 2",
    ];
    let mut out = Vec::new();
    for q in queries {
        let mut stmt = conn.prepare(q).unwrap();
        let cols = stmt.column_count();
        let rows = stmt
            .query_map([], |row| {
                let mut cells = Vec::with_capacity(cols);
                for i in 0..cols {
                    let v: rusqlite::types::Value = row.get(i)?;
                    cells.push(format!("{v:?}"));
                }
                Ok(cells.join("|"))
            })
            .unwrap();
        for row in rows {
            out.push(row.unwrap());
        }
    }
    out
}

fn router(db: &std::path::Path) -> axum::Router {
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        // Standalone: nothing is ever proxied to a Node upstream.
        node_upstream: String::new(),
        static_dir: db.parent().map(std::path::Path::to_path_buf),
        rust_routes: std::collections::BTreeSet::new(),
        db_path: Some(db.to_path_buf()),
        sidecar_url: None,
    };
    let st = AppState::new(cfg);
    st.open_traffic_gate_for_test();
    app(st)
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

async fn send(router: &axum::Router, route: &Route, token: Option<&str>) -> Reply {
    let mut rb = Request::builder().method(route.method).uri(route.path);
    if let Some(t) = token {
        rb = rb.header("authorization", format!("Bearer {t}"));
    }
    let body = match route.body {
        Some(b) => {
            rb = rb.header("content-type", "application/json");
            Body::from(b)
        }
        None => Body::empty(),
    };
    let mut req = rb.body(body).unwrap();
    let peer: SocketAddr = "203.0.113.50:4000".parse().unwrap();
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(peer));
    let fut = router.clone().oneshot(req);
    let res = match tokio::time::timeout(Duration::from_secs(20), fut).await {
        Ok(r) => r.unwrap(),
        Err(_) => panic!("{} {} hung (>20s)", route.method, route.path),
    };
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    Reply {
        status,
        headers,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

fn missing_sec_headers(h: &HeaderMap) -> Vec<&'static str> {
    SEC_HEADERS
        .iter()
        .filter(|(k, v)| h.get(*k).and_then(|x| x.to_str().ok()) != Some(*v))
        .map(|(k, _)| *k)
        .collect()
}

fn label(route: &Route) -> String {
    format!("{} {}", route.method, route.path)
}

/// Records every violation instead of stopping at the first, so one run
/// reports the whole table.
#[derive(Default)]
struct Findings(Vec<String>);

impl Findings {
    fn check(&mut self, ok: bool, msg: impl FnOnce() -> String) {
        if !ok {
            self.0.push(msg());
        }
    }
    fn assert_empty(self, what: &str) {
        assert!(
            self.0.is_empty(),
            "{what}: {} violation(s):\n  {}",
            self.0.len(),
            self.0.join("\n  ")
        );
    }
}

fn check_headers(f: &mut Findings, route: &Route, who: &str, rep: &Reply) {
    let missing = missing_sec_headers(&rep.headers);
    f.check(missing.is_empty(), || {
        format!("{} as {who} ({}): missing security headers {missing:?}", label(route), rep.status)
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_protected_route_rejects_missing_bogus_and_expired_credentials() {
    let db = seed_db();
    let app = router(&db);
    let before = fingerprint(&db);
    let mut f = Findings::default();
    for route in ROUTES {
        for (who, tok) in [
            ("anonymous", None),
            ("bogus token", Some("not-a-real-token")),
            ("expired session", Some(EXPIRED_TOKEN)),
        ] {
            let rep = send(&app, route, tok).await;
            f.check(rep.status == StatusCode::UNAUTHORIZED, || {
                format!("{} as {who}: want 401, got {} {}", label(route), rep.status, rep.body)
            });
            check_headers(&mut f, route, who, &rep);
        }
    }
    f.check(fingerprint(&db) == before, || {
        "unauthenticated requests changed the database".to_string()
    });
    f.assert_empty("auth bypass sweep");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_keys_are_read_only_on_every_write_route() {
    let db = seed_db();
    let app = router(&db);
    let before = fingerprint(&db);
    let mut f = Findings::default();
    for route in ROUTES.iter().filter(|r| r.method != "GET") {
        let rep = send(&app, route, Some(A_API_KEY)).await;
        f.check(rep.status == StatusCode::FORBIDDEN, || {
            format!("{} via API key: want 403, got {} {}", label(route), rep.status, rep.body)
        });
        f.check(rep.body.contains("API keys are read-only"), || {
            format!("{} via API key: want read-only error, got {}", label(route), rep.body)
        });
        check_headers(&mut f, route, "api key", &rep);
    }
    f.check(fingerprint(&db) == before, || {
        "API-key write requests changed the database".to_string()
    });
    f.assert_empty("api-key read-only sweep");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_key_still_authenticates_get_routes() {
    // Positive control for the read-only sweep: the same key is accepted on
    // GET, so the 403s above are the write policy, not a dead key.
    let db = seed_db();
    let app = router(&db);
    let mut f = Findings::default();
    for path in ["/api/decks", "/api/lists", "/api/settings", "/api/collection"] {
        let route = r("GET", path, None);
        let rep = send(&app, &route, Some(A_API_KEY)).await;
        f.check(rep.status == StatusCode::OK, || {
            format!("{} via API key: want 200, got {} {}", label(&route), rep.status, rep.body)
        });
    }
    f.assert_empty("api-key GET control");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_routes_forbid_members() {
    let db = seed_db();
    let app = router(&db);
    let before = fingerprint(&db);
    let mut f = Findings::default();
    let admin_routes: Vec<&Route> = ROUTES.iter().filter(|r| r.access == Access::Admin).collect();
    assert!(admin_routes.len() >= 10, "admin table shrank");
    for route in admin_routes {
        for (who, tok) in [("member A", A_TOKEN), ("member B", B_TOKEN)] {
            let rep = send(&app, route, Some(tok)).await;
            f.check(rep.status == StatusCode::FORBIDDEN, || {
                format!("{} as {who}: want 403, got {} {}", label(route), rep.status, rep.body)
            });
            check_headers(&mut f, route, who, &rep);
        }
    }
    f.check(fingerprint(&db) == before, || {
        "member requests to admin routes changed the database".to_string()
    });
    f.assert_empty("admin gate sweep");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_users_cannot_read_or_modify_owned_resources() {
    let db = seed_db();
    let app = router(&db);
    let before = fingerprint(&db);
    let mut f = Findings::default();
    for route in ROUTES.iter().filter(|r| r.access == Access::User) {
        let rep = send(&app, route, Some(B_TOKEN)).await;
        check_headers(&mut f, route, "member B", &rep);
        if A_SCOPED_READS.contains(&route.path) && route.method == "GET" {
            f.check(!rep.status.is_success(), || {
                format!("{} as B: read A's resource ({}) {}", label(route), rep.status, rep.body)
            });
        }
        // No response to B may echo A's private strings.
        for secret in ["secret A deck", "secret A list", "A report", "A note", "alice_mfx", A_API_KEY] {
            f.check(!rep.body.contains(secret), || {
                format!("{} as B: response leaks {secret:?}: {}", label(route), rep.body)
            });
        }
        let now = fingerprint(&db);
        f.check(now == before, || {
            let diff: Vec<_> = now.iter().filter(|r| !before.contains(r)).collect();
            format!("{} as B changed A's rows: {diff:?}", label(route))
        });
    }
    f.assert_empty("cross-user isolation sweep");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bulk_actions_cannot_target_another_users_rows() {
    // B passes its OWN entry plus A's entry / A's deck as the target: only
    // B's row may move, A's deck must not gain cards.
    let db = seed_db();
    let app = router(&db);
    let before = fingerprint(&db);
    let mut f = Findings::default();
    let attacks = [
        r("POST", "/api/collection/bulk", Some(r#"{"entry_ids":[30,31],"action":"trade"}"#)),
        r("POST", "/api/collection/bulk", Some(r#"{"entry_ids":[31],"action":"add_to_deck","value":10}"#)),
        r("POST", "/api/collection/bulk", Some(r#"{"entry_ids":[30],"action":"condition","value":"Damaged"}"#)),
        r("PUT", "/api/lists/order", Some(r#"{"order":[21,20]}"#)),
        r("PUT", "/api/lists/order", Some(r#"{"ids":[21,20]}"#)),
    ];
    for route in &attacks {
        let rep = send(&app, route, Some(B_TOKEN)).await;
        check_headers(&mut f, route, "member B", &rep);
        let now = fingerprint(&db);
        f.check(now == before, || {
            let diff: Vec<_> = now.iter().filter(|r| !before.contains(r)).collect();
            format!("{} {:?} as B changed A's rows ({}): {diff:?}", label(route), route.body, rep.status)
        });
    }
    f.assert_empty("bulk cross-user sweep");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_can_read_own_resources_positive_control() {
    // Without this control a broken seed (e.g. resources missing) would make
    // the isolation sweep pass vacuously.
    let db = seed_db();
    let app = router(&db);
    let mut f = Findings::default();
    for (path, needle) in [
        ("/api/decks/10", "secret A deck"),
        ("/api/lists/20", "secret A list"),
        ("/api/manabox-sync/runs/40/report", "A report"),
    ] {
        let route = r("GET", path, None);
        let rep = send(&app, &route, Some(A_TOKEN)).await;
        f.check(rep.status == StatusCode::OK && rep.body.contains(needle), || {
            format!("{path} as owner: want 200 containing {needle:?}, got {} {}", rep.status, rep.body)
        });
        check_headers(&mut f, &route, "owner", &rep);
    }
    f.assert_empty("owner positive control");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_and_fallback_responses_carry_security_headers() {
    let db = seed_db();
    let app = router(&db);
    let mut f = Findings::default();
    for route in [
        r("GET", "/api/health", None),
        r("GET", "/api/auth/config", None),
        r("GET", "/api/auth/status", None),
        r("POST", "/api/auth/login", Some(r#"{"username":"x","password":"y"}"#)),
        r("GET", "/api/settings/version", None),
        r("GET", "/api/shared/tok-alice", None),
        r("GET", "/api/shared/no-such-token", None),
        r("GET", "/api/no-such-route", None),
        r("GET", "/", None),
        r("GET", "/some/spa/path", None),
    ] {
        let rep = send(&app, &route, None).await;
        check_headers(&mut f, &route, "anonymous", &rep);
    }
    f.assert_empty("public route headers");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreign_origin_writes_are_rejected_before_the_handler() {
    // Browser CSRF guard: a public foreign Origin is refused with the cors
    // 403 on every write route even with A's valid session, and nothing in
    // the DB moves. (CORS_ORIGIN / PUBLIC_BASE_URL are unset in the test
    // process, so only private/capacitor origins are allowed.)
    let db = seed_db();
    let app = router(&db);
    let before = fingerprint(&db);
    let mut f = Findings::default();
    for route in ROUTES.iter().filter(|r| r.method != "GET") {
        let mut rb = Request::builder()
            .method(route.method)
            .uri(route.path)
            .header("authorization", format!("Bearer {A_TOKEN}"))
            .header("origin", "https://evil.example")
            .header("content-type", "application/json");
        rb = rb.header("user-agent", "sweep");
        let mut req = rb.body(Body::from(route.body.unwrap_or("{}"))).unwrap();
        let peer: SocketAddr = "203.0.113.50:4000".parse().unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(peer));
        let res = tokio::time::timeout(Duration::from_secs(20), app.clone().oneshot(req))
            .await
            .unwrap_or_else(|_| panic!("{} hung", label(route)))
            .unwrap();
        let status = res.status();
        let acao = res.headers().get("access-control-allow-origin").cloned();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8_lossy(&body).into_owned();
        f.check(
            status == StatusCode::FORBIDDEN && body.contains("Origin not allowed"),
            || format!("{} from evil origin: want 403 Origin not allowed, got {status} {body}", label(route)),
        );
        f.check(acao.is_none(), || {
            format!("{} from evil origin: ACAO echoed {acao:?}", label(route))
        });
    }
    f.check(fingerprint(&db) == before, || {
        "foreign-origin writes changed the database".to_string()
    });
    f.assert_empty("foreign origin sweep");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backup_download_cannot_escape_the_backup_dir() {
    // A `.bak` file sitting NEXT TO the database (outside <db dir>/backups)
    // must not be reachable through encoded traversal in the :file segment.
    let db = seed_db();
    let dir = db.parent().unwrap();
    std::fs::write(dir.join("outside.bak"), b"top secret").unwrap();
    std::fs::create_dir_all(dir.join("backups")).unwrap();
    let app = router(&db);
    let mut f = Findings::default();
    for path in [
        "/api/admin/backups/..%2Foutside.bak/download",
        "/api/admin/backups/..%2F..%2Foutside.bak/download",
        "/api/admin/backups/%2E%2E%2Foutside.bak/download",
        "/api/admin/backups/..%5Coutside.bak/download",
        "/api/admin/backups/bindarr.db/download",
        "/api/admin/backups/..%2Fbindarr.db/download",
    ] {
        let route = r("GET", path, None);
        let rep = send(&app, &route, Some(ADMIN_TOKEN)).await;
        f.check(rep.status == StatusCode::NOT_FOUND, || {
            format!("{path} as admin: want 404, got {} {}", rep.status, rep.body)
        });
        f.check(!rep.body.contains("top secret") && !rep.body.contains("SQLite format"), || {
            format!("{path} as admin: leaked file content")
        });
        check_headers(&mut f, &route, "admin", &rep);
    }
    f.assert_empty("backup traversal");
}
