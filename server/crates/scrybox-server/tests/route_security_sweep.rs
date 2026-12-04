//! Table-driven security sweep over EVERY native `/api` route.
//!
//! One router per test on a fully migrated database (`migrations::migrate` on
//! an empty file = the real production schema) with four principals: an
//! admin, member A (owns every seeded resource), member B (the attacker, owns
//! one entry/deck/list used as cross-references) and an API key belonging to
//! A. [`ROUTES`] lists every native `/api` method+path (methods taken from
//! each handler's own `Method::` gate; `dispatch_control` proves each
//! non-upstream row reaches its real handler rather than the standalone
//! "Cannot <METHOD>" fallback, which also authenticates).
//!
//! Contracts:
//! 1. auth bypass: no token / bogus token / EXPIRED session get 401 on every
//!    protected route (GET, write and HEAD); public routes are listed apart;
//! 2. API keys are read-only: 403 on every non-GET route (positive control:
//!    the key works on GET);
//! 3. every `/api/admin/*` route answers 403 to members;
//! 4. cross-user isolation: member B sending each row with A's ids gets the
//!    documented denial (404) on A-scoped routes, never sees A's markers, and
//!    every column of every A-owned row is unchanged after EACH request;
//! 5. foreign-Origin writes get the CORS 403 with no ACAO;
//! 6. backup download is confined to `<db dir>/backups`;
//! 7. every response above carries the full helmet header set.
//!
//! Hermetic: STANDALONE (empty `node_upstream`), Moxfield scheduler and auto
//! backup disabled, overridable upstream bases pointed at a closed local
//! port. Rows flagged `Upstream` (handlers that may call Scryfall, Moxfield,
//! MTGJSON, Commander Spellbook, EDHREC, marketplaces or model hosts once the
//! caller is authorised) appear ONLY in passes that are rejected before the
//! handler runs (anonymous/bogus/expired, API-key writes, member-on-admin,
//! foreign origin).
#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy; clippy allow-*-in-tests does not reach helpers)"
)]

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Once,
    time::Duration,
};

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

/// Strings that only appear in A's data. No response to B may contain one.
const A_MARKERS: &[&str] = &[
    "AliceSecretDeck",
    "alice deck description",
    "AliceSecretList",
    "alice list description",
    "AliceEntryNote",
    "AliceRunReport",
    "alice_mfx_author",
    "AliceMfxDeckName",
    "alicesecretquery",
    A_API_KEY,
    A_TOKEN,
    // card-matches answers `{"<deck/list id>": [names]}`: A's ids as keys.
    "\"10\":[",
    "\"20\":[",
];

/// Who may call a route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    /// Any logged-in user (session; API key only on GET).
    User,
    /// Admin role only (members get 403).
    Admin,
}

/// How an authorised request behaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reach {
    /// Answers from the local DB / files only.
    Local,
    /// May call an upstream service once authorised: rejected passes only.
    Upstream,
    /// Ends the caller's session (logout): rejected passes only.
    EndsSession,
}

/// What B must get when sending the row (paths carry A's ids).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CrossUser {
    /// A-scoped: B gets exactly this denial status.
    Denied(u16),
    /// Acts on the caller's own data: any status, but A's rows must not move
    /// and no A marker may leak.
    OwnScope,
}

struct Route {
    method: &'static str,
    path: &'static str,
    body: Option<&'static str>,
    access: Access,
    reach: Reach,
    cross: CrossUser,
}

const fn user(m: &'static str, p: &'static str, b: Option<&'static str>) -> Route {
    Route {
        method: m,
        path: p,
        body: b,
        access: Access::User,
        reach: Reach::Local,
        cross: CrossUser::OwnScope,
    }
}
const fn scoped(m: &'static str, p: &'static str, b: Option<&'static str>, deny: u16) -> Route {
    Route {
        method: m,
        path: p,
        body: b,
        access: Access::User,
        reach: Reach::Local,
        cross: CrossUser::Denied(deny),
    }
}
const fn upstream(m: &'static str, p: &'static str, b: Option<&'static str>) -> Route {
    Route {
        method: m,
        path: p,
        body: b,
        access: Access::User,
        reach: Reach::Upstream,
        cross: CrossUser::OwnScope,
    }
}
const fn admin(m: &'static str, p: &'static str, b: Option<&'static str>) -> Route {
    Route {
        method: m,
        path: p,
        body: b,
        access: Access::Admin,
        reach: Reach::Local,
        cross: CrossUser::OwnScope,
    }
}
const fn admin_upstream(m: &'static str, p: &'static str, b: Option<&'static str>) -> Route {
    Route {
        method: m,
        path: p,
        body: b,
        access: Access::Admin,
        reach: Reach::Upstream,
        cross: CrossUser::OwnScope,
    }
}

/// Every protected native `/api` route (`src/route_mounts.rs`, `src/lib.rs`,
/// `src/auth_routes.rs` KNOWN), one row per served method.
const ROUTES: &[Route] = &[
    // auth (protected part; public auth routes are in PUBLIC_ROUTES)
    user("GET", "/api/auth/me", None),
    Route {
        method: "POST",
        path: "/api/auth/logout",
        body: Some("{}"),
        access: Access::User,
        reach: Reach::EndsSession,
        cross: CrossUser::OwnScope,
    },
    user("POST", "/api/auth/api-key", Some("{}")),
    user("DELETE", "/api/auth/api-key", None),
    user(
        "PUT",
        "/api/auth/settings",
        Some(r#"{"share_enabled":true}"#),
    ),
    // collection
    user("GET", "/api/collection", None),
    user(
        "POST",
        "/api/collection",
        Some(r#"{"card_id":"card-b","quantity":1}"#),
    ),
    user("GET", "/api/collection/cardlist", None),
    user("PUT", "/api/collection/cardlist", Some(r#"{"cards":[]}"#)),
    user(
        "DELETE",
        "/api/collection/cardlist",
        Some(r#"{"cards":[]}"#),
    ),
    user(
        "POST",
        "/api/collection/bulk",
        Some(r#"{"entry_ids":[30],"action":"delete"}"#),
    ),
    user(
        "POST",
        "/api/collection/bulk-add",
        Some(r#"{"card_ids":["card-b"]}"#),
    ),
    scoped(
        "PUT",
        "/api/collection/30",
        Some(r#"{"quantity":9,"notes":"pwned"}"#),
        404,
    ),
    scoped("DELETE", "/api/collection/30", None, 404),
    // search / stats / history
    upstream("GET", "/api/search?q=alpha", None),
    upstream("POST", "/api/search", Some(r#"{"q":"alpha"}"#)),
    user("GET", "/api/stats", None),
    user("GET", "/api/stats/history", None),
    user("GET", "/api/stats/networth", None),
    user("GET", "/api/stats/top-mover", None),
    upstream("GET", "/api/stats/commander-of-the-day", None),
    user("GET", "/api/search-history", None),
    user("POST", "/api/search-history", Some(r#"{"q":"bob query"}"#)),
    user("DELETE", "/api/search-history", None),
    // cards / sets / rules
    upstream("GET", "/api/sets", None),
    upstream("GET", "/api/cards/card-a/oracle", None),
    upstream("GET", "/api/cards/card-a/oracle-tags", None),
    user(
        "POST",
        "/api/cards/role-tags",
        Some(r#"{"oracle_ids":["orc-a"]}"#),
    ),
    user(
        "POST",
        "/api/cards/tag-stats",
        Some(r#"{"oracle_ids":["orc-a"]}"#),
    ),
    user(
        "POST",
        "/api/cards/highlight",
        Some(r#"{"card_ids":["card-a"]}"#),
    ),
    user("GET", "/api/cards/card-a/decks", None),
    upstream("GET", "/api/cards/card-a/price-history", None),
    user("GET", "/api/suggest?q=alpha", None),
    upstream("GET", "/api/rules", None),
    upstream("GET", "/api/rules/keywords", None),
    // settings
    user("GET", "/api/settings", None),
    user("PUT", "/api/settings", Some(r#"{"share_enabled":true}"#)),
    user("GET", "/api/settings/version", None),
    // card art (GET of the index/PNG is public, see PUBLIC_ROUTES)
    user("POST", "/api/card-art/card-a", Some("{}")),
    user("DELETE", "/api/card-art/card-a", None),
    // decks
    user("GET", "/api/decks", None),
    user("POST", "/api/decks", Some(r#"{"name":"bob new deck"}"#)),
    user("GET", "/api/decks/card-matches?q=Alpha", None),
    scoped("GET", "/api/decks/10", None, 404),
    scoped("PUT", "/api/decks/10", Some(r#"{"name":"pwned"}"#), 404),
    scoped("DELETE", "/api/decks/10", None, 404),
    scoped("GET", "/api/decks/10/locations", None, 404),
    scoped("GET", "/api/decks/10/combos", None, 404),
    scoped("GET", "/api/decks/10/synergy", None, 404),
    scoped(
        "POST",
        "/api/decks/10/cards",
        Some(r#"{"card_id":"card-b","quantity":4}"#),
        404,
    ),
    scoped("DELETE", "/api/decks/10/cards/card-a", None, 404),
    scoped("POST", "/api/decks/10/register-collection", Some("{}"), 404),
    scoped("PUT", "/api/decks/10/checkout", Some("{}"), 404),
    scoped("PUT", "/api/decks/10/return", Some("{}"), 404),
    // lists
    user("GET", "/api/lists", None),
    user("POST", "/api/lists", Some(r#"{"name":"bob new list"}"#)),
    user("PUT", "/api/lists/order", Some(r#"{"ids":[21,20]}"#)),
    user("GET", "/api/lists/card-matches?q=Alpha", None),
    scoped("GET", "/api/lists/20", None, 404),
    scoped("PUT", "/api/lists/20", Some(r#"{"name":"pwned"}"#), 404),
    scoped("DELETE", "/api/lists/20", None, 404),
    scoped("GET", "/api/lists/20/cardlist", None, 404),
    scoped(
        "POST",
        "/api/lists/20/cards",
        Some(r#"{"card_id":"card-b","quantity":3}"#),
        404,
    ),
    scoped(
        "POST",
        "/api/lists/20/cards/bulk",
        Some(r#"{"cards":[{"card_id":"card-b","quantity":1}]}"#),
        404,
    ),
    scoped(
        "POST",
        "/api/lists/20/cards/bulk-remove",
        Some(r#"{"cards":[{"card_id":"card-a"}]}"#),
        404,
    ),
    scoped(
        "POST",
        "/api/lists/20/remove-from-collection",
        Some("{}"),
        404,
    ),
    scoped("PUT", "/api/lists/20/cheapest-printings", Some("{}"), 404),
    scoped(
        "PUT",
        "/api/lists/20/cards/card-a/printing",
        Some(r#"{"card_id":"card-b"}"#),
        404,
    ),
    scoped("DELETE", "/api/lists/20/cards/card-a", None, 404),
    // import / export / limited / secret lair / precons
    user("GET", "/api/export", None),
    user("POST", "/api/export", Some("{}")),
    user("POST", "/api/import", Some(r#"{"cards":[]}"#)),
    user("POST", "/api/limited/analyze", Some(r#"{"decklist":""}"#)),
    upstream("GET", "/api/secret-lair", None),
    upstream("GET", "/api/secret-lair/preview", None),
    upstream("POST", "/api/secret-lair/add", Some("{}")),
    upstream("GET", "/api/precons", None),
    upstream("POST", "/api/precons/import", Some("{}")),
    // marketplace
    user("GET", "/api/marketplace/accounts", None),
    upstream("PUT", "/api/marketplace/accounts", Some("{}")),
    upstream("GET", "/api/marketplace/recent/manapool", None),
    upstream("POST", "/api/marketplace/preview", Some("{}")),
    upstream("POST", "/api/marketplace/add", Some("{}")),
    // moxfield
    user("GET", "/api/moxfield", None),
    upstream(
        "POST",
        "/api/moxfield/authors",
        Some(r#"{"username":"someone"}"#),
    ),
    scoped("DELETE", "/api/moxfield/authors/50", None, 404),
    upstream("POST", "/api/moxfield/authors/50/sync-decklist", Some("{}")),
    upstream("POST", "/api/moxfield/authors/50/sync-contents", Some("{}")),
    upstream("POST", "/api/moxfield/decks/pubA/sync", Some("{}")),
    // {"enabled":false} takes the local disable branch (no upstream call).
    scoped(
        "PUT",
        "/api/moxfield/decks/pubA",
        Some(r#"{"enabled":false}"#),
        404,
    ),
    // manabox sync
    user("POST", "/api/manabox-sync/preview", Some("{}")),
    user("POST", "/api/manabox-sync/apply", Some("{}")),
    user("GET", "/api/manabox-sync/runs", None),
    scoped("GET", "/api/manabox-sync/runs/40/report", None, 404),
    // card scan
    user("GET", "/api/scan-sets", None),
    upstream("POST", "/api/scan-match", Some("{}")),
    upstream("GET", "/api/cardscan/status", None),
    upstream("POST", "/api/cardscan", Some("{}")),
    upstream("POST", "/api/cardscan/scan", Some("{}")),
    upstream("POST", "/api/cardscan/detect", Some("{}")),
    upstream("POST", "/api/cardscan/frame", Some("{}")),
    upstream("POST", "/api/cardscan/choices", Some("{}")),
    upstream("POST", "/api/cardscan/cards", Some("{}")),
    upstream("POST", "/api/cardscan/telemetry", Some("{}")),
    // admin
    admin("GET", "/api/admin/users", None),
    admin(
        "POST",
        "/api/admin/users",
        Some(r#"{"username":"evil","password":"evilpass123"}"#),
    ),
    admin("PUT", "/api/admin/users/2", Some(r#"{"role":"admin"}"#)),
    admin("DELETE", "/api/admin/users/2", None),
    admin("GET", "/api/admin/backups", None),
    admin("POST", "/api/admin/backups", Some("{}")),
    admin("GET", "/api/admin/backups/x.bak/download", None),
    admin("GET", "/api/admin/catalogs", None),
    admin("GET", "/api/admin/catalogs/languages", None),
    admin("GET", "/api/admin/catalogs/progress", None),
    admin_upstream("POST", "/api/admin/catalogs/build", Some("{}")),
    admin("POST", "/api/admin/catalogs/stop", Some("{}")),
    admin("GET", "/api/admin/models", None),
    admin_upstream("POST", "/api/admin/models/download", Some("{}")),
    admin("GET", "/api/admin/models/scan-index", None),
    admin_upstream("POST", "/api/admin/models/scan-index/refresh", Some("{}")),
    admin_upstream("POST", "/api/admin/seed-cards", Some("{}")),
];

/// Deliberately public routes: (method, path, body, anonymous status).
const PUBLIC_ROUTES: &[(&str, &str, Option<&str>, u16)] = &[
    ("GET", "/api/health", None, 200),
    ("GET", "/api/auth/config", None, 200),
    (
        "POST",
        "/api/auth/login",
        Some(r#"{"username":"x","password":"y"}"#),
        401,
    ),
    (
        "POST",
        "/api/auth/register",
        Some(r#"{"username":"newbie","password":"goodpass123"}"#),
        403,
    ),
    // Users exist, so first-run bootstrap is closed.
    (
        "POST",
        "/api/auth/bootstrap",
        Some(r#"{"username":"newbie","password":"goodpass123"}"#),
        409,
    ),
    ("GET", "/api/auth/oidc/login", None, 404),
    ("GET", "/api/auth/oidc/callback?code=x&state=y", None, 404),
    ("GET", "/api/card-art/card-a.png", None, 200),
    ("GET", "/api/shared/tok-alice", None, 200),
    ("GET", "/api/shared/no-such-token", None, 404),
    ("GET", "/api/card-art/index", None, 200),
    ("GET", "/", None, 200),
    ("GET", "/some/spa/path", None, 200),
];

/// The complete helmet twin (src/secheaders.rs); COEP depends on the UA and
/// HSTS on TLS env, so those two are not pinned here.
const SEC_HEADERS: &[(&str, &str)] = &[
    ("cross-origin-opener-policy", "same-origin"),
    ("cross-origin-resource-policy", "same-origin"),
    ("origin-agent-cluster", "?1"),
    ("referrer-policy", "no-referrer"),
    ("x-content-type-options", "nosniff"),
    ("x-dns-prefetch-control", "off"),
    ("x-download-options", "noopen"),
    ("x-frame-options", "SAMEORIGIN"),
    ("x-permitted-cross-domain-policies", "none"),
    ("x-xss-protection", "0"),
];

const SPA_MARKER: &str = "<title>route-sweep-spa</title>";

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

static ENV: Once = Once::new();

/// Process env for every test in this binary, set before any router exists.
fn init_env() {
    ENV.call_once(|| {
        for (k, v) in [
            ("SCRYBOX_DISABLE_MOXFIELD_SCHEDULER", "1"),
            ("SCRYBOX_DISABLE_AUTO_BACKUP", "1"),
            ("SCRYBOX_COLLECTION_PREWARM", "0"),
            // Defence in depth: overridable upstreams point at a closed port.
            ("SCRYFALL_BASE_URL", "http://127.0.0.1:9"),
            ("MOXFIELD_API_BASE", "http://127.0.0.1:9"),
            ("MANAPOOL_API_BASE", "http://127.0.0.1:9"),
            ("SCRYBOX_MTGJSON_BASE", "http://127.0.0.1:9"),
            ("CARDSCAN_URL", "http://127.0.0.1:9"),
        ] {
            std::env::set_var(k, v);
        }
    });
    for k in [
        "CORS_ORIGIN",
        "PUBLIC_BASE_URL",
        "ALLOW_REGISTRATION",
        "OIDC_ISSUER",
    ] {
        assert!(
            std::env::var_os(k).is_none(),
            "{k} is set in the test environment; the sweep's CORS/public expectations assume it is unset"
        );
    }
}

/// Temp dir holding `bindarr.db` and the SPA index; removed on drop.
struct Fixture {
    dir: PathBuf,
    db: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Best-effort cleanup of the per-test scratch dir.
        drop(std::fs::remove_dir_all(&self.dir));
    }
}

fn seed_db() -> Fixture {
    init_env();
    let dir = std::env::temp_dir().join(format!("scrybox-sweep-{}", uuid_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("index.html"),
        format!("<!doctype html><html><head>{SPA_MARKER}</head><body></body></html>"),
    )
    .unwrap();
    std::fs::write(
        dir.join("languages.json"),
        r#"[{"code":"en","name":"English","scryfall":"en"}]"#,
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("models")).unwrap();
    let db = dir.join("bindarr.db");
    std::fs::write(&db, []).unwrap();
    let conn = Connection::open(&db).unwrap();
    migrate(&conn, &db, &MigOpts::default()).unwrap();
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
           VALUES (10,2,'AliceSecretDeck','alice deck description','pubA'),(11,3,'Bob deck','',NULL);
         INSERT INTO deck_cards (deck_id, card_id, quantity) VALUES (10,'card-a',2),(11,'card-b',1);
         INSERT INTO card_lists (id, user_id, name, description, sort_order)
           VALUES (20,2,'AliceSecretList','alice list description',0),(21,3,'Bob list','',0);
         INSERT INTO list_cards (list_id, card_id, quantity) VALUES (20,'card-a',1),(21,'card-b',1);
         INSERT INTO collection (id, card_id, quantity, user_id, notes)
           VALUES (30,'card-a',1,2,'AliceEntryNote'),(31,'card-b',1,3,'');
         INSERT INTO manabox_sync_runs (id, user_id, summary, report)
           VALUES (40,2,'{{}}','{{\"note\":\"AliceRunReport\"}}');
         INSERT INTO moxfield_authors (id, user_id, moxfield_user) VALUES (50,2,'alice_mfx_author');
         INSERT INTO moxfield_decks (author_id, public_id, name, bindarr_deck_id)
           VALUES (50,'pubA','AliceMfxDeckName',10);"
    ))
    .unwrap();
    // User card-art layer (<db dir>/card-art): the PNG read is public. Seeded
    // after migrate(), whose retired-art sweep drops PNGs of unknown cards.
    std::fs::create_dir_all(dir.join("card-art")).unwrap();
    std::fs::write(
        dir.join("card-art").join("card-a.png"),
        b"\x89PNG sweep-art",
    )
    .unwrap();
    Fixture { dir, db }
}

fn router(fx: &Fixture) -> axum::Router {
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        // Standalone: nothing is ever proxied to a Node upstream.
        node_upstream: String::new(),
        static_dir: Some(fx.dir.clone()),
        rust_routes: std::collections::BTreeSet::new(),
        db_path: Some(fx.db.clone()),
        sidecar_url: None,
    };
    let mut st = AppState::new(cfg);
    // Catalog views (scan-sets, admin catalog languages) answer natively only
    // with a languages table and a model dir; without them they hand off to
    // the fallback, which would hide them from the dispatch control.
    st.shared_dir = Some(fx.dir.clone());
    st.model_dir = Some(fx.dir.join("models"));
    st.open_traffic_gate_for_test();
    app(st)
}

/// Router plus A's search history written through the real endpoint (the
/// table stores a deflated blob, so it is seeded via the API).
async fn seeded() -> (Fixture, axum::Router) {
    let fx = seed_db();
    let app = router(&fx);
    let rep = send_raw(
        &app,
        "POST",
        "/api/search-history",
        RequestOptions::new(Some(r#"{"q":"alicesecretquery"}"#), Some(A_TOKEN)),
    )
    .await;
    assert!(
        rep.status.is_success(),
        "seeding A's search history: {} {}",
        rep.status,
        rep.body
    );
    let rep = send_raw(
        &app,
        "GET",
        "/api/search-history",
        RequestOptions::new(None, Some(A_TOKEN)),
    )
    .await;
    assert!(
        rep.body.contains("alicesecretquery"),
        "A's history seed is readable: {}",
        rep.body
    );
    (fx, app)
}

// ---------------------------------------------------------------------------
// Snapshots
// ---------------------------------------------------------------------------

fn dump(conn: &Connection, label: &str, sql: &str) -> Vec<String> {
    let mut stmt = conn.prepare(sql).unwrap();
    let cols = stmt.column_count();
    stmt.query_map([], |row| {
        let mut cells = vec![label.to_string()];
        for i in 0..cols {
            let v: rusqlite::types::Value = row.get(i)?;
            cells.push(format!("{v:?}"));
        }
        Ok(cells.join("|"))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

fn tables(conn: &Connection) -> Vec<String> {
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .unwrap();
    stmt.query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn has_col(conn: &Connection, table: &str, col: &str) -> bool {
    let mut stmt = conn
        .prepare("SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2")
        .unwrap();
    stmt.exists([table, col]).unwrap()
}

/// Every column of every row owned by A (`user_id` = 2 in any table, the users
/// row itself, and the child tables keyed by A's deck/list/author ids).
fn a_rows(db: &Path) -> Vec<String> {
    let conn = Connection::open(db).unwrap();
    let mut out = dump(&conn, "users", "SELECT * FROM users WHERE id = 2");
    for t in tables(&conn) {
        if has_col(&conn, &t, "user_id") {
            out.extend(dump(
                &conn,
                &t,
                &format!("SELECT * FROM \"{t}\" WHERE user_id = 2 ORDER BY rowid"),
            ));
        }
    }
    for (label, sql) in [
        ("deck_cards", "SELECT * FROM deck_cards WHERE deck_id IN (SELECT id FROM decks WHERE user_id = 2) ORDER BY rowid"),
        ("deck_maybe_cards", "SELECT * FROM deck_maybe_cards WHERE deck_id IN (SELECT id FROM decks WHERE user_id = 2) ORDER BY rowid"),
        ("list_cards", "SELECT * FROM list_cards WHERE list_id IN (SELECT id FROM card_lists WHERE user_id = 2) ORDER BY rowid"),
        ("moxfield_decks", "SELECT * FROM moxfield_decks WHERE author_id IN (SELECT id FROM moxfield_authors WHERE user_id = 2) ORDER BY rowid"),
    ] {
        out.extend(dump(&conn, label, sql));
    }
    out
}

/// Every row of every persistent table (caches and revision counters are
/// excluded: reads legitimately refresh them).
fn whole_db(db: &Path) -> Vec<String> {
    let conn = Connection::open(db).unwrap();
    let mut out = Vec::new();
    for t in tables(&conn) {
        if t.contains("cache") || t.contains("revision") || t.contains("snapshot") {
            continue;
        }
        out.extend(dump(
            &conn,
            &t,
            &format!("SELECT * FROM \"{t}\" ORDER BY rowid"),
        ));
    }
    out
}

fn diff(before: &[String], now: &[String]) -> String {
    let added: Vec<_> = now.iter().filter(|r| !before.contains(r)).collect();
    let removed: Vec<_> = before.iter().filter(|r| !now.contains(r)).collect();
    format!("added {added:?} removed {removed:?}")
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

#[derive(Clone, Copy)]
struct RequestOptions<'a> {
    body: Option<&'a str>,
    token: Option<&'a str>,
    extra: &'a [(&'a str, &'a str)],
}

impl<'a> RequestOptions<'a> {
    fn new(body: Option<&'a str>, token: Option<&'a str>) -> Self {
        Self {
            body,
            token,
            extra: &[],
        }
    }

    fn with_headers(mut self, extra: &'a [(&'a str, &'a str)]) -> Self {
        self.extra = extra;
        self
    }
}

async fn send(
    app: &axum::Router,
    route: &Route,
    token: Option<&str>,
    extra: &[(&str, &str)],
) -> Reply {
    send_raw(
        app,
        route.method,
        route.path,
        RequestOptions::new(route.body, token).with_headers(extra),
    )
    .await
}

async fn send_get(app: &axum::Router, path: &str, token: Option<&str>) -> Reply {
    send_raw(app, "GET", path, RequestOptions::new(None, token)).await
}

async fn send_raw(
    app: &axum::Router,
    method: &str,
    path: &str,
    options: RequestOptions<'_>,
) -> Reply {
    let mut rb = Request::builder().method(method).uri(path);
    if let Some(t) = options.token {
        rb = rb.header("authorization", format!("Bearer {t}"));
    }
    for (k, v) in options.extra {
        rb = rb.header(*k, *v);
    }
    let body = match options.body {
        Some(b) => {
            rb = rb.header("content-type", "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let mut req = rb.body(body).unwrap();
    let peer: SocketAddr = "203.0.113.50:4000".parse().unwrap();
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(peer));
    // One deadline over headers AND body.
    let fut = async {
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = axum::body::to_bytes(res.into_body(), 64 << 20)
            .await
            .unwrap();
        Reply {
            status,
            headers,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        }
    };
    match tokio::time::timeout(Duration::from_secs(20), fut).await {
        Ok(r) => r,
        Err(error) => panic!("{method} {path} did not complete within 20s: {error}"),
    }
}

fn label(route: &Route) -> String {
    format!("{} {}", route.method, route.path)
}

/// Collects every violation so one run reports the whole table.
#[derive(Default)]
struct Findings(Vec<String>);

#[derive(Clone, Copy)]
enum CheckOutcome {
    Passed,
    Failed,
}

impl From<bool> for CheckOutcome {
    fn from(passed: bool) -> Self {
        if passed {
            Self::Passed
        } else {
            Self::Failed
        }
    }
}

impl Findings {
    fn check(&mut self, outcome: impl Into<CheckOutcome>, msg: impl FnOnce() -> String) {
        if matches!(outcome.into(), CheckOutcome::Failed) {
            self.0.push(msg());
        }
    }
    fn headers(&mut self, what: &str, who: &str, rep: &Reply) {
        let missing: Vec<&str> = SEC_HEADERS
            .iter()
            .filter(|(k, v)| rep.headers.get(*k).and_then(|x| x.to_str().ok()) != Some(*v))
            .map(|(k, _)| *k)
            .collect();
        self.check(missing.is_empty(), || {
            format!(
                "{what} as {who} ({}): missing/wrong security headers {missing:?}",
                rep.status
            )
        });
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

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn route_table_is_well_formed() {
    let mut seen = std::collections::BTreeSet::new();
    for r in ROUTES {
        assert!(
            seen.insert((r.method, r.path)),
            "duplicate row {}",
            label(r)
        );
        assert!(r.path.starts_with("/api/"), "{}", label(r));
        assert_eq!(
            r.access == Access::Admin,
            r.path.starts_with("/api/admin/"),
            "{}",
            label(r)
        );
    }
    assert!(
        ROUTES.len() >= 120,
        "route table shrank to {}",
        ROUTES.len()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_protected_route_rejects_missing_bogus_and_expired_credentials() {
    let (fx, app) = seeded().await;
    let before = whole_db(&fx.db);
    let mut f = Findings::default();
    for route in ROUTES {
        for (who, tok) in [
            ("anonymous", None),
            ("bogus token", Some("not-a-real-token")),
            ("expired session", Some(EXPIRED_TOKEN)),
        ] {
            let rep = send(&app, route, tok, &[]).await;
            f.check(rep.status == StatusCode::UNAUTHORIZED, || {
                format!(
                    "{} as {who}: want 401, got {} {}",
                    label(route),
                    rep.status,
                    rep.body
                )
            });
            f.headers(&label(route), who, &rep);
        }
    }
    let now = whole_db(&fx.db);
    f.check(now == before, || {
        format!(
            "unauthenticated requests changed the DB: {}",
            diff(&before, &now)
        )
    });
    f.assert_empty("auth bypass sweep");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anonymous_head_on_protected_get_routes_is_401_without_body() {
    let (_fx, app) = seeded().await;
    let mut f = Findings::default();
    for route in ROUTES.iter().filter(|r| r.method == "GET") {
        let rep = send_raw(&app, "HEAD", route.path, RequestOptions::new(None, None)).await;
        f.check(
            rep.status == StatusCode::UNAUTHORIZED && rep.body.is_empty(),
            || {
                format!(
                    "HEAD {} anonymous: want empty 401, got {} {:?}",
                    route.path, rep.status, rep.body
                )
            },
        );
        f.headers(&format!("HEAD {}", route.path), "anonymous", &rep);
    }
    f.assert_empty("anonymous HEAD sweep");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_keys_are_read_only_on_every_write_route() {
    let (fx, app) = seeded().await;
    let before = whole_db(&fx.db);
    let mut f = Findings::default();
    for route in ROUTES.iter().filter(|r| r.method != "GET") {
        let rep = send(&app, route, Some(A_API_KEY), &[]).await;
        f.check(
            rep.status == StatusCode::FORBIDDEN && rep.body.contains("API keys are read-only"),
            || {
                format!(
                    "{} via API key: want 403 read-only, got {} {}",
                    label(route),
                    rep.status,
                    rep.body
                )
            },
        );
        f.headers(&label(route), "api key", &rep);
    }
    let now = whole_db(&fx.db);
    f.check(now == before, || {
        format!("API-key writes changed the DB: {}", diff(&before, &now))
    });
    f.assert_empty("api-key read-only sweep");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_key_still_authenticates_get_routes() {
    // Positive control: the same key is accepted on GET, so the 403s above
    // are the write policy, not a dead key.
    let (_fx, app) = seeded().await;
    let mut f = Findings::default();
    for (path, needle) in [
        ("/api/decks", "AliceSecretDeck"),
        ("/api/lists", "AliceSecretList"),
        ("/api/auth/me", "alice"),
        ("/api/collection", "card-a"),
    ] {
        let rep = send_raw(
            &app,
            "GET",
            path,
            RequestOptions::new(None, Some(A_API_KEY)),
        )
        .await;
        f.check(
            rep.status == StatusCode::OK && rep.body.contains(needle),
            || {
                format!(
                    "GET {path} via API key: want 200 containing {needle:?}, got {} {}",
                    rep.status, rep.body
                )
            },
        );
        f.headers(path, "api key", &rep);
    }
    f.assert_empty("api-key GET control");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_routes_forbid_members() {
    let (fx, app) = seeded().await;
    let before = whole_db(&fx.db);
    let mut f = Findings::default();
    for route in ROUTES.iter().filter(|r| r.access == Access::Admin) {
        for (who, tok) in [("member A", A_TOKEN), ("member B", B_TOKEN)] {
            let rep = send(&app, route, Some(tok), &[]).await;
            f.check(rep.status == StatusCode::FORBIDDEN, || {
                format!(
                    "{} as {who}: want 403, got {} {}",
                    label(route),
                    rep.status,
                    rep.body
                )
            });
            f.headers(&label(route), who, &rep);
        }
    }
    let now = whole_db(&fx.db);
    f.check(now == before, || {
        format!(
            "members on admin routes changed the DB: {}",
            diff(&before, &now)
        )
    });
    f.assert_empty("admin gate sweep");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatch_control_every_local_row_reaches_its_handler() {
    // The standalone fallback ALSO authenticates, so a wrong method/path
    // would satisfy the rejection sweeps above. An authorised request to the
    // fallback answers Express's "Cannot <METHOD> <path>" page; a real
    // handler never does.
    let (_fx, app) = seeded().await;
    let mut f = Findings::default();
    for route in ROUTES.iter().filter(|r| r.reach == Reach::Local) {
        let rep = send(&app, route, Some(ADMIN_TOKEN), &[]).await;
        let path_only = route.path.split('?').next().unwrap_or(route.path);
        f.check(
            !rep.body
                .contains(&format!("Cannot {} {path_only}", route.method)),
            || {
                format!(
                    "{} fell through to the no-route fallback: {} {}",
                    label(route),
                    rep.status,
                    rep.body
                )
            },
        );
        f.headers(&label(route), "admin", &rep);
    }
    // Control for the control: an unrouted method does hit the fallback.
    let rep = send_raw(
        &app,
        "PATCH",
        "/api/decks/10",
        RequestOptions::new(Some("{}"), Some(ADMIN_TOKEN)),
    )
    .await;
    f.check(
        rep.status == StatusCode::NOT_FOUND && rep.body.contains("Cannot PATCH /api/decks/10"),
        || {
            format!(
                "fallback probe: want 404 Cannot PATCH, got {} {}",
                rep.status, rep.body
            )
        },
    );
    f.assert_empty("dispatch control");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_users_cannot_read_or_modify_owned_resources() {
    let (fx, app) = seeded().await;
    let before = a_rows(&fx.db);
    assert!(before.len() >= 10, "A's fixture rows missing: {before:?}");
    let mut f = Findings::default();
    for route in ROUTES
        .iter()
        .filter(|r| r.access == Access::User && r.reach == Reach::Local)
    {
        let rep = send(&app, route, Some(B_TOKEN), &[]).await;
        f.headers(&label(route), "member B", &rep);
        if let CrossUser::Denied(code) = route.cross {
            f.check(rep.status.as_u16() == code, || {
                format!(
                    "{} as B: want {code}, got {} {}",
                    label(route),
                    rep.status,
                    rep.body
                )
            });
        }
        for m in A_MARKERS {
            f.check(!rep.body.contains(m), || {
                format!("{} as B: response leaks {m:?}: {}", label(route), rep.body)
            });
        }
        let now = a_rows(&fx.db);
        f.check(now == before, || {
            format!(
                "{} as B changed A's rows: {}",
                label(route),
                diff(&before, &now)
            )
        });
    }
    f.assert_empty("cross-user isolation sweep");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_bulk_actions_touch_only_the_callers_rows() {
    let (fx, app) = seeded().await;
    let before = a_rows(&fx.db);
    let mut f = Findings::default();
    let conn = Connection::open(&fx.db).unwrap();
    let bob_trade = |c: &Connection| -> i64 {
        c.query_row("SELECT is_trade FROM collection WHERE id = 31", [], |r| {
            r.get(0)
        })
        .unwrap()
    };
    assert_eq!(bob_trade(&conn), 0);
    // B marks its own entry 31 AND A's entry 30 for trade: only 31 moves.
    let rep = send_raw(
        &app,
        "POST",
        "/api/collection/bulk",
        RequestOptions::new(
            Some(r#"{"entry_ids":[30,31],"action":"trade"}"#),
            Some(B_TOKEN),
        ),
    )
    .await;
    f.check(rep.status.is_success(), || {
        format!("mixed trade: {} {}", rep.status, rep.body)
    });
    f.headers("mixed trade", "member B", &rep);
    f.check(bob_trade(&conn) == 1, || {
        "mixed trade did not update B's own entry (vacuous)".to_string()
    });
    for (what, body) in [
        (
            "add own entry to A's deck",
            r#"{"entry_ids":[31],"action":"add_to_deck","value":10}"#,
        ),
        (
            "set A's entry condition",
            r#"{"entry_ids":[30],"action":"condition","value":"Damaged"}"#,
        ),
        (
            "delete A's entry",
            r#"{"entry_ids":[30],"action":"delete"}"#,
        ),
    ] {
        let rep = send_raw(
            &app,
            "POST",
            "/api/collection/bulk",
            RequestOptions::new(Some(body), Some(B_TOKEN)),
        )
        .await;
        f.headers(what, "member B", &rep);
        let now = a_rows(&fx.db);
        f.check(now == before, || {
            format!(
                "{what} ({}) changed A's rows: {}",
                rep.status,
                diff(&before, &now)
            )
        });
    }
    // List reorder naming A's list: A's sort_order must not move.
    let rep = send_raw(
        &app,
        "PUT",
        "/api/lists/order",
        RequestOptions::new(Some(r#"{"ids":[21,20]}"#), Some(B_TOKEN)),
    )
    .await;
    f.headers("list reorder", "member B", &rep);
    let now = a_rows(&fx.db);
    f.check(now == before, || {
        format!(
            "list reorder ({}) changed A's rows: {}",
            rep.status,
            diff(&before, &now)
        )
    });
    f.assert_empty("mixed bulk sweep");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_can_read_own_resources_positive_control() {
    // Without this a broken seed would make the isolation sweep vacuous.
    let (_fx, app) = seeded().await;
    let mut f = Findings::default();
    for (path, needle) in [
        ("/api/decks/10", "AliceSecretDeck"),
        ("/api/lists/20", "AliceSecretList"),
        ("/api/manabox-sync/runs/40/report", "AliceRunReport"),
        ("/api/decks/card-matches?q=Alpha", "\"10\":[\"Alpha Card\"]"),
        ("/api/lists/card-matches?q=Alpha", "\"20\":[\"Alpha Card\"]"),
        ("/api/moxfield", "alice_mfx_author"),
        ("/api/search-history", "alicesecretquery"),
    ] {
        let rep = send_raw(&app, "GET", path, RequestOptions::new(None, Some(A_TOKEN))).await;
        f.check(
            rep.status == StatusCode::OK && rep.body.contains(needle),
            || {
                format!(
                    "{path} as owner: want 200 containing {needle:?}, got {} {}",
                    rep.status, rep.body
                )
            },
        );
        f.headers(path, "owner", &rep);
    }
    f.assert_empty("owner positive control");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreign_origin_writes_are_rejected_before_the_handler() {
    // CSRF guard: a public foreign Origin gets the CORS 403 on every write
    // route even with A's valid session; nothing in the DB moves.
    let (fx, app) = seeded().await;
    let before = whole_db(&fx.db);
    let mut f = Findings::default();
    for route in ROUTES.iter().filter(|r| r.method != "GET") {
        let rep = send(
            &app,
            route,
            Some(A_TOKEN),
            &[("origin", "https://evil.example")],
        )
        .await;
        f.check(
            rep.status == StatusCode::FORBIDDEN && rep.body.contains("Origin not allowed"),
            || {
                format!(
                    "{} from evil origin: want 403 Origin not allowed, got {} {}",
                    label(route),
                    rep.status,
                    rep.body
                )
            },
        );
        f.check(
            rep.headers.get("access-control-allow-origin").is_none(),
            || format!("{} from evil origin: ACAO echoed", label(route)),
        );
        f.headers(&label(route), "evil origin", &rep);
    }
    let now = whole_db(&fx.db);
    f.check(now == before, || {
        format!(
            "foreign-origin writes changed the DB: {}",
            diff(&before, &now)
        )
    });
    f.assert_empty("foreign origin sweep");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backup_download_is_confined_to_the_backup_dir() {
    let (fx, app) = seeded().await;
    std::fs::write(fx.dir.join("outside.bak"), b"top secret outside").unwrap();
    let mut f = Findings::default();
    // Positive control: a real backup downloads.
    let rep = send_raw(
        &app,
        "POST",
        "/api/admin/backups",
        RequestOptions::new(Some("{}"), Some(ADMIN_TOKEN)),
    )
    .await;
    assert_eq!(rep.status, StatusCode::CREATED, "{}", rep.body);
    let file = serde_json::from_str::<serde_json::Value>(&rep.body).unwrap()["file"]
        .as_str()
        .unwrap()
        .to_string();
    let rep = send_raw(
        &app,
        "GET",
        &format!("/api/admin/backups/{file}/download"),
        RequestOptions::new(None, Some(ADMIN_TOKEN)),
    )
    .await;
    f.check(
        rep.status == StatusCode::OK && rep.body.starts_with("SQLite format 3"),
        || {
            format!(
                "own backup download: want 200 sqlite bytes, got {}",
                rep.status
            )
        },
    );
    f.headers("backup download", "admin", &rep);
    for path in [
        "/api/admin/backups/..%2Foutside.bak/download",
        "/api/admin/backups/..%2F..%2Foutside.bak/download",
        "/api/admin/backups/%2E%2E%2Foutside.bak/download",
        "/api/admin/backups/..%5Coutside.bak/download",
        "/api/admin/backups/bindarr.db/download",
        "/api/admin/backups/..%2Fbindarr.db/download",
    ] {
        let rep = send_raw(
            &app,
            "GET",
            path,
            RequestOptions::new(None, Some(ADMIN_TOKEN)),
        )
        .await;
        f.check(rep.status == StatusCode::NOT_FOUND, || {
            format!("{path}: want 404, got {} {}", rep.status, rep.body)
        });
        f.check(
            !rep.body.contains("top secret") && !rep.body.contains("SQLite format"),
            || format!("{path}: leaked file content"),
        );
        f.headers(path, "admin", &rep);
    }
    f.assert_empty("backup confinement");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_routes_answer_anonymously_with_security_headers() {
    let (_fx, app) = seeded().await;
    let mut f = Findings::default();
    for (method, path, body, want) in PUBLIC_ROUTES {
        let rep = send_raw(&app, method, path, RequestOptions::new(*body, None)).await;
        f.check(rep.status.as_u16() == *want, || {
            format!(
                "{method} {path} anonymous: want {want}, got {} {}",
                rep.status, rep.body
            )
        });
        f.headers(&format!("{method} {path}"), "anonymous", &rep);
    }
    // The login row's 401 is the handler's credential check, not the global
    // missing-token rejection.
    let rep = send_raw(
        &app,
        "POST",
        "/api/auth/login",
        RequestOptions::new(Some(r#"{"username":"x","password":"y"}"#), None),
    )
    .await;
    f.check(rep.body.contains("Invalid username or password"), || {
        format!("login: want the credential error, got {}", rep.body)
    });
    let rep = send_get(&app, "/api/auth/oidc/callback?code=x&state=y", None).await;
    f.check(
        rep.body.contains("OIDC authentication is not enabled."),
        || {
            format!(
                "oidc callback: want the disabled-OIDC error, got {}",
                rep.body
            )
        },
    );
    let rep = send_get(&app, "/api/card-art/card-a.png", None).await;
    f.check(rep.body.contains("sweep-art"), || {
        format!(
            "card-art png: want the seeded file, got {} {}",
            rep.status, rep.body
        )
    });
    for path in ["/", "/some/spa/path"] {
        let rep = send_raw(&app, "GET", path, RequestOptions::new(None, None)).await;
        f.check(rep.body.contains(SPA_MARKER), || {
            format!("GET {path}: SPA index not served: {}", rep.body)
        });
    }
    // B never enabled sharing: its token must not expose anything.
    let rep = send_get(&app, "/api/shared/tok-bob", None).await;
    f.check(
        rep.status == StatusCode::NOT_FOUND || rep.status == StatusCode::FORBIDDEN,
        || {
            format!(
                "GET /api/shared/tok-bob (sharing off): want 403/404, got {} {}",
                rep.status, rep.body
            )
        },
    );
    // A definite native 404 for an authenticated unknown API path.
    let rep = send_get(&app, "/api/no-such-route", Some(A_TOKEN)).await;
    f.check(rep.status == StatusCode::NOT_FOUND, || {
        format!("unknown /api route: want 404, got {}", rep.status)
    });
    f.headers("GET /api/no-such-route", "member A", &rep);
    f.assert_empty("public routes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collection_cardlist_is_per_user() {
    // The card list emits "<qty> <name>" lines with no ids or notes, so the
    // global markers cannot catch a cross-user read: pin it per user.
    let (_fx, app) = seeded().await;
    let mut f = Findings::default();
    let bob = send_raw(
        &app,
        "GET",
        "/api/collection/cardlist",
        RequestOptions::new(None, Some(B_TOKEN)),
    )
    .await;
    f.check(
        bob.status == StatusCode::OK
            && bob.body.contains("Beta Card")
            && !bob.body.contains("Alpha Card"),
        || {
            format!(
                "B's cardlist: want Beta Card only, got {} {}",
                bob.status, bob.body
            )
        },
    );
    f.headers("cardlist", "member B", &bob);
    let alice = send_raw(
        &app,
        "GET",
        "/api/collection/cardlist",
        RequestOptions::new(None, Some(A_TOKEN)),
    )
    .await;
    f.check(
        alice.status == StatusCode::OK
            && alice.body.contains("Alpha Card")
            && !alice.body.contains("Beta Card"),
        || {
            format!(
                "A's cardlist: want Alpha Card only, got {} {}",
                alice.status, alice.body
            )
        },
    );
    f.headers("cardlist", "member A", &alice);
    f.assert_empty("cardlist isolation");
}
