//! Scrybox front server (strangler fig).
//!
//! `/api/health` is answered natively (backed by a cached Node health ping,
//! health.rs). Routes
//! listed in `RUST_ROUTES` are served by their ported Rust handlers; every
//! other request is reverse-proxied to the Node backend unchanged, so
//! behaviour (headers, status codes, bodies) stays exactly what Node
//! produces. Static frontend serving from Rust is opt-in
//! (`SCRYBOX_STATIC_DIR`); misses fall through to Node.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use axum::body::HttpBody;
use axum::{
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri},
    middleware,
    response::{IntoResponse, Response},
    routing::MethodRouter,
    routing::{any, get, post},
    Router,
};
use http_body_util::BodyExt;
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::TokioExecutor,
};
use tower_http::services::ServeDir;

pub mod admin_users;
pub mod auth;
pub mod auth_routes;
pub mod auth_support;
pub mod backup;
pub mod card_art;
pub mod card_cache;
pub mod card_norm;
pub mod card_sets;
pub mod cards_meta;
pub mod cards_tags;
pub mod cardscan;
pub mod catalog_build;
pub mod catalog_read;
pub mod collection;
pub mod collection_writes;
pub mod collq;
pub mod cvscan;
pub mod db;
pub mod decks_combos;
pub mod decks_reads;
pub mod decks_writes;
pub mod export;
pub mod flight;
pub mod health;
pub mod ip_limit;
pub mod limited;
pub mod lists_body_writes;
pub mod lists_reads;
pub mod lists_writes;
pub mod lsf;
pub mod lsf_data;
pub mod manabox;
pub mod marketplace;
pub mod mfx_payload;
pub mod migrations;
pub mod model_assets;
pub mod moxfield;
pub mod moxfield_api;
pub mod name_index;
pub mod npz;
pub mod oidc;
pub mod oracle_tags;
pub mod poison;
pub mod precons;
mod route_mounts;
pub mod rules;
pub mod scan_engine;
pub mod scan_ocr;
pub mod scry_jobs;
pub mod scryfall;
pub mod scryq;
pub mod search;
pub mod search_history;
pub mod secheaders;
pub mod secret_lair;
pub mod seed_cards;
pub mod sets;
pub mod settings;
pub mod shared;
pub mod sidecar;
pub mod spa;
pub mod static_assets;
pub mod stats;
mod stats_sql;
pub mod stats_subs;
pub mod tls;
pub mod util;

use route_mounts::{
    mount_catalog_routes, mount_core_routes, mount_decks_routes, mount_lists_routes,
    mount_marketplace_routes, mount_moxfield_manabox_routes, mount_reads_routes, mount_scan_routes,
    mount_settings_routes, mount_static_routes, mount_stats_auth_routes,
};

/// Runtime configuration. Read from env in `main`; built directly in tests.
#[derive(Clone, Debug)]
pub struct Config {
    /// Address the Rust server binds (front door).
    pub bind: SocketAddr,
    /// Base URL of the Node backend, e.g. `http://127.0.0.1:3002` (no trailing slash).
    pub node_upstream: String,
    /// Optional built frontend (`frontend/dist`). None = Node serves static too.
    pub static_dir: Option<PathBuf>,
    /// Routes Rust owns (per-route kill switch, plan section 3). Empty in P0.
    pub rust_routes: BTreeSet<String>,
    /// The SQLite copy shared with Node (`SCRYBOX_DB_PATH`). Ported routes
    /// read through it; without it they stay disabled and everything proxies.
    pub db_path: Option<PathBuf>,
    /// scryfall-local sidecar base URL (`SCRYBOX_SIDECAR_URL`, e.g.
    /// `http://172.29.0.2:8420`). The `search_sidecar` leg pages it directly
    /// (same base the Node container uses via `LOCAL_SCRYFALL_URL`); unset
    /// disables that leg — those requests keep proxying to Node.
    pub sidecar_url: Option<String>,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let bind = std::env::var("SCRYBOX_BIND")
            .unwrap_or_else(|_| "0.0.0.0:3001".into())
            .parse()
            .map_err(|e| format!("SCRYBOX_BIND: {e}"))?;
        let node_upstream = std::env::var("SCRYBOX_NODE_UPSTREAM")
            .unwrap_or_else(|_| "http://127.0.0.1:3002".into())
            .trim_end_matches('/')
            .to_string();
        // Lane B unit 7: an EXPLICITLY EMPTY upstream declares a Node-free
        // deployment (the scrybox-rust image). Unported routes then answer
        // 502 (there is nothing to proxy to), and /api/health is answered
        // locally with Node's own handler shape instead of probing a peer
        // that does not exist. Unset still means the classic test-lane
        // default :3002.
        let standalone = std::env::var("SCRYBOX_NODE_UPSTREAM").is_ok_and(|v| v.trim().is_empty());
        if !standalone && !node_upstream.starts_with("http://") {
            return Err("SCRYBOX_NODE_UPSTREAM must be an http:// URL".into());
        }
        let static_dir = std::env::var_os("SCRYBOX_STATIC_DIR")
            .map(PathBuf::from)
            // An empty-but-set value must not mount ServeDir: its fallback
            // never answers non-GET requests, so every POST to a
            // Rust-unregistered API path would die 405 (allow: GET,HEAD)
            // instead of reaching the proxy.
            .filter(|p| !p.as_os_str().is_empty());
        let rust_routes = std::env::var("RUST_ROUTES")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        Ok(Self {
            bind,
            node_upstream,
            static_dir,
            rust_routes,
            db_path: std::env::var_os("SCRYBOX_DB_PATH").map(PathBuf::from),
            sidecar_url: lsf::resolve_sidecar_url(
                std::env::var("SCRYBOX_SIDECAR_URL")
                    .ok()
                    .map(|s| s.trim_end_matches('/').to_string())
                    .filter(|s| !s.is_empty()),
            ),
        })
    }
}

type HttpClient = Client<HttpConnector, Body>;

/// Memoized deck bodies: deck row id -> (deck revision, cached res.json
/// bytes); the revision is compared against the row's `updated_at` on read.
type DeckListCache = Mutex<HashMap<i64, (i64, Vec<u8>)>>;
/// In-process EDHREC synergy map: deck slug -> fetched entry.
type EdhrecMem = Mutex<HashMap<String, decks_combos::EdhrecEntry>>;
/// In-process JSON document cache (rules / keywords).
type MemJson = Mutex<Option<serde_json::Value>>;

#[derive(Clone)]
// Mixed field visibility is intentional: config/caches are public for
// mount helpers and tests, the HTTP client and traffic gate are crate-only.
#[expect(
    clippy::partial_pub_fields,
    reason = "cfg/caches public by design; client + traffic gate crate-internal"
)]
pub struct AppState {
    pub cfg: Config,
    pub(crate) client: HttpClient,
    /// Read pool over the shared DB copy; `None` when `SCRYBOX_DB_PATH` unset.
    pub db: Option<Arc<db::DbPool>>,
    pub collection_cache: Arc<collection::CollectionCache>,
    /// Response cache for the ported search route, keyed by
    /// (params, user, `collection_read_revision`).
    pub search_cache: Arc<search::SearchCache>,
    /// In-memory name index speeding the search route's LIKE filter
    /// (`name_index.rs`). Process-wide so invalidation rebuilds once.
    pub name_index: Arc<name_index::NameIndex>,
    /// Per-user owned-qty snapshots (`name_index::OwnedCache`) replacing the
    /// per-request owned CTE re-materialization in the search route.
    pub owned_index: Arc<name_index::OwnedCache>,
    /// Response cache for the native /stats route (stats.rs mirrors
    /// backend/src/utils/statsCache.js); disabled without a DB, same rule.
    pub stats_cache: Arc<stats::StatsCache>,
    /// In-process half of the shared `collection_query_cache` (match lists
    /// for the collection-scope q leg, collq.rs) + walk single-flight.
    pub collq_cache: Arc<collq::CollQCache>,
    /// Pre-warm cost gate (collection.rs, iter 15): shapes whose last build
    /// was cheaper than this never fan out. `SCRYBOX_PREWARM_MIN_COST_MS`
    /// overrides; tests set the field directly.
    pub prewarm_min_cost_ms: u64,
    /// Kill switch for the search cache-path stale background refresh
    /// (queryLocal's floating bulkFetchByIdentifier, scryfallApi.js). On in
    /// production (Node has no such switch); cargo tests off it in the
    /// harness — the refresh POSTs ride `st.scry`, which defaults to
    /// api.scryfall.com and would make the suite non-hermetic — and flip it
    /// back on with a mock Scry in the dedicated refresh case.
    /// `SCRYBOX_DISABLE_STALE_REFRESH=1|true` mirrors the other job switches.
    pub stale_refresh: bool,
    /// `/api/health` response cache + prober (iter 17). Read from env.
    pub health_cache: Arc<health::HealthCache>,
    /// `TRUST_PROXY` twin for the auth limiter's client-IP decision (iter 20).
    /// Tests set this directly; `new` parses the same env Node's server.js
    /// reads, with the same ladder.
    pub trust_proxy: ip_limit::Trust,
    /// scryfallApi.js `LOCAL_SCRYFALL` — `LOCAL_SCRYFALL_ENABLED` === 'true',
    /// read ONCE at boot like Node's module-load read. Drives the
    /// collection-q mode split: sidecar mode walks the engine for EVERY
    /// query (`card_cache` SQL is outage-fallback only), upstream mode gets
    /// the SQLite answer legs (search.rs / collq.rs local legs).
    pub local_scrayfall: bool,
    /// Shared Scryfall client (Lane B): rate-limited queue + 404 breaker.
    /// One per process so the queue is global, like Node's module state.
    pub scry: Arc<scryfall::Scry>,
    /// Moxfield API client (Lane B unit 3): execs curl/curl-impersonate,
    /// GET only. `from_env` at boot (`MOXFIELD_API_BASE` / `MOXFIELD_CURL_BIN` /
    /// curl-impersonate probe), like Node's require-time constants; tests
    /// point it at a mock by setting the field.
    pub mfx: Arc<moxfield_api::MfxApi>,
    /// cardSets.js `getScryfallSets` memo (tree=1 folds, 6 h TTL).
    pub scryfall_sets: sets::ScryfallSetsMemo,
    /// `ManaPool` order client (`marketplace.rs` `httpGet` twin). Trait-typed so
    /// route tests inject a stub, exactly like the Node unit tests inject
    /// `httpGet` into utils/marketplaceOrders.
    pub mp_http: Arc<dyn marketplace::MpHttp>,
    /// authLimiter twin (middleware/auth.js): one fixed window per client IP
    /// shared by login/register/bootstrap/api-key/settings.
    pub auth_limiter: Arc<ip_limit::FixedWindowLimiter>,
    /// Repo `shared/` directory (`SCRYBOX_SHARED_DIR`): the layers
    /// `cardArt.BUNDLED_DIR` and `utils/languages.js` read. None makes the
    /// `catalog_art` file-dependent handlers proxy instead of guessing.
    pub shared_dir: Option<PathBuf>,
    /// `CV_MODEL_DIR` — catalog meta/model dir catalog.js/cvScan.js stat.
    /// None => catalog-read handlers proxy (no silent empty answers).
    pub model_dir: Option<PathBuf>,
    /// `utils/deckListCache.js` `store` twin (`decks_reads`): `userId` ->
    /// (`deck_list_revision`, built body bytes). Per process like Node's
    /// module-level Map; per `AppState` in tests keeps fixtures isolated.
    pub deck_list_cache: Arc<DeckListCache>,
    /// Spellbook/EDHREC client (`decks_combos` fetch twin). Trait-typed so
    /// route tests inject a stub, exactly like `mp_http` (provider-leg
    /// ruling: URLs are Node module constants, so the real legs are
    /// excluded from parity and stub-proven in unit tests instead).
    pub deck_http: Arc<dyn decks_combos::DecksProviders>,
    /// routes/decks.js `edhrecMem` Map twin: slug -> { t, cards } (bounded
    /// twin, `MEM_CACHE_CAP`). Per process like Node's module-level Map; per
    /// `AppState` in tests keeps fixtures isolated.
    pub edhrec_mem: Arc<EdhrecMem>,
    /// `EDHREC_CACHE_DIR`; default dirname(DB)/edhrec-cache — the same shared
    /// bind-mounted database volume `precons_index_path` uses.
    pub edhrec_cache_dir: Option<PathBuf>,
    /// preconData.js `indexFile` — the shared MTGJSON mirror
    /// (dirname(DB)/precons.json), the SAME file the Node container reads
    /// through its /app/database bind mount. Tests point it at a temp dir.
    pub precons_index_path: PathBuf,
    /// `preconData.MTGJSON_BASE`; `SCRYBOX_MTGJSON_BASE` overrides for tests
    /// only (snapshot at boot, like `SettingsEnv` — an env read per request
    /// would race across parallel integration tests).
    pub mtgjson_base: String,
    /// rules.js CACHE — the shared rules doc (dirname(DB)/mtg-rules.json,
    /// same bind-mounted file the Node container reads). `RULES_CACHE` env
    /// override like the Node twin.
    pub rules_cache_path: PathBuf,
    /// rules.js hard-coded upstream URLs (test hooks; production keeps the
    /// JS constants — same snapshot pattern as `mtgjson_base`).
    pub rules_index_url: String,
    pub rules_commander_url: String,
    pub rules_cr_base: String,
    /// rules.js module-level `mem` + `kwMem` (per-process), + the `inflight`
    /// build-dedup twin. Per `AppState` so fixtures stay isolated.
    pub rules_mem: Arc<MemJson>,
    pub kw_mem: Arc<MemJson>,
    pub rules_build: Arc<tokio::sync::Mutex<()>>,
    /// Memory queue item 6 (MEMORY.md #9): set once by the native-route
    /// traffic layer when the FIRST real (non-health) request arrives.
    /// Shares state across `AppState` clones (Arc), so the layer's write is
    /// visible to boot-time tasks awaiting the gate.
    pub(crate) traffic_seen: Arc<std::sync::atomic::AtomicBool>,
    /// Wakes everyone awaiting `traffic_seen` flipping to true.
    pub(crate) traffic_notify: Arc<tokio::sync::Notify>,
}

/// Opens the app's DB pool (Gate D tuning); `None` disables the Rust routes.
fn open_db_pool(path: &std::path::Path) -> Option<Arc<db::DbPool>> {
    // Gate D DB tuning: pool sized to cores, one GLOBAL page-cache
    // budget split across connections, right-sized mmap window.
    let default_max = std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .clamp(2, 16);
    let pcfg = db::PoolConfig::from_env(default_max);
    match db::DbPool::open_with(path, pcfg) {
        Ok(pool) => {
            // Hit-path checkouts (auth + revision) run inline on
            // runtime workers; pre-fill so they never pay connect().
            pool.warm(pcfg.max);
            Some(Arc::new(pool))
        }
        Err(e) => {
            tracing::error!(error = %e, path = %path.display(), "cannot open DB copy; Rust routes disabled");
            None
        }
    }
}

impl AppState {
    pub fn new(cfg: Config) -> Self {
        let mut conn = HttpConnector::new();
        conn.set_nodelay(true);
        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(30))
            .build(conn);
        let db = cfg.db_path.as_deref().and_then(open_db_pool);
        let precons_index_path = precons::default_index_path(cfg.db_path.as_ref());
        let mtgjson_base = std::env::var("SCRYBOX_MTGJSON_BASE")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| precons::MTGJSON.to_string());
        let rules_cache_path = std::env::var("RULES_CACHE")
            .ok()
            .filter(|s| !s.is_empty())
            .map_or_else(
                || rules::default_cache_path(cfg.db_path.as_ref()),
                PathBuf::from,
            );
        let edhrec_cache_dir = std::env::var_os("EDHREC_CACHE_DIR")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| precons_index_path.parent().map(|d| d.join("edhrec-cache")));
        Self {
            cfg,
            client,
            db,
            collection_cache: Arc::new(collection::CollectionCache::new()),
            search_cache: Arc::new(search::SearchCache::new()),
            name_index: Arc::new(name_index::NameIndex::new()),
            owned_index: Arc::new(name_index::OwnedCache::new()),
            stats_cache: Arc::new(stats::StatsCache::new()),
            collq_cache: Arc::new(collq::CollQCache::new()),
            prewarm_min_cost_ms: std::env::var("SCRYBOX_PREWARM_MIN_COST_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(collection::PREWARM_MIN_COST_MS_DEFAULT),
            stale_refresh: !std::env::var("SCRYBOX_DISABLE_STALE_REFRESH")
                .is_ok_and(|v| v == "true" || v == "1"),
            health_cache: Arc::new(health::HealthCache::new_from_env()),
            trust_proxy: std::env::var("TRUST_PROXY").map_or(ip_limit::Trust::None, |v| {
                ip_limit::Trust::from_env_value(&v)
            }),
            local_scrayfall: std::env::var("LOCAL_SCRYFALL_ENABLED").is_ok_and(|v| v == "true"),
            auth_limiter: Arc::new(ip_limit::FixedWindowLimiter::new(20, 15 * 60 * 1000)),
            scry: Arc::new(scryfall::Scry::new(scryfall::ScryEnv::from_env())),
            mfx: Arc::new(moxfield_api::MfxApi::from_env()),
            scryfall_sets: Arc::new(Mutex::new(None)),
            mp_http: Arc::new(marketplace::RealHttp),
            shared_dir: std::env::var_os("SCRYBOX_SHARED_DIR").map(PathBuf::from),
            model_dir: std::env::var_os("CV_MODEL_DIR").map(PathBuf::from),
            deck_list_cache: Arc::new(Mutex::new(HashMap::new())),
            deck_http: Arc::new(decks_combos::RealDecksProviders),
            edhrec_mem: Arc::new(Mutex::new(HashMap::new())),
            edhrec_cache_dir,
            precons_index_path,
            mtgjson_base,
            rules_cache_path,
            rules_index_url: rules::DEFAULT_INDEX_URL.to_string(),
            rules_commander_url: rules::DEFAULT_COMMANDER_URL.to_string(),
            rules_cr_base: rules::DEFAULT_CR_BASE.to_string(),
            rules_mem: Arc::new(Mutex::new(None)),
            kw_mem: Arc::new(Mutex::new(None)),
            rules_build: Arc::new(tokio::sync::Mutex::new(())),
            traffic_seen: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            traffic_notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Kill-switch decision for a route name (`collection`, `stats`, ...).
    pub fn owns(&self, route: &str) -> bool {
        self.db.is_some()
            && (self.cfg.rust_routes.contains("*") || self.cfg.rust_routes.contains(route))
    }

    /// Memory queue item 6 (MEMORY.md #9): record that the process has seen
    /// its FIRST real request (the traffic layer calls this for every
    /// non-`/api/health` request). One-shot: after the flip the bool stays
    /// true and everyone parked on `traffic_notify::notified()` wakes.
    pub(crate) fn note_traffic(&self) {
        use std::sync::atomic::Ordering;
        if !self.traffic_seen.swap(true, Ordering::SeqCst) {
            self.traffic_notify.notify_waiters();
            // ...plus a stored permit: `notify_waiters` only wakes ALREADY
            // registered waiters, so a waiter that registers between the
            // swap and a racing loop-check (see wait_traffic) would never
            // see the edge. The permit makes the NEXT notified() return
            // immediately; the loop re-reads the bool, so no spurious pass.
            self.traffic_notify.notify_one();
        }
    }

    /// Test/ops hook mirroring what the traffic layer does per real request
    /// (used by `tests/stats_boot_warm_gate.rs` to open the gate directly).
    pub fn open_traffic_gate_for_test(&self) {
        self.note_traffic();
    }
}

/// Resolve once `note_traffic` has fired (immediately if it already has).
/// Takes the two gate Arcs (not `&AppState`) so spawned `'static` tasks and
/// tests can share the exact same code path.
pub(crate) async fn wait_traffic(
    seen: &Arc<std::sync::atomic::AtomicBool>,
    notify: &Arc<tokio::sync::Notify>,
) {
    use std::sync::atomic::Ordering;
    // The bool is the source of truth; the Notify is the wake-up edge
    // (notify_waiters for parked waiters + one stored permit in
    // note_traffic for the register-after-notify window, so no lost
    // wakeup and no spurious early pass: every wake re-reads the bool).
    while !seen.load(Ordering::SeqCst) {
        notify.notified().await;
    }
}

/// Hop-by-hop headers (RFC 9110 section 7.6.1) are connection-scoped and must not be forwarded.
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

fn strip_hop_by_hop(h: &mut HeaderMap) {
    // Headers named in `Connection:` are hop-by-hop too.
    let named: Vec<HeaderName> = h
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|n| HeaderName::from_bytes(n.trim().as_bytes()).ok())
        .collect();
    for n in named {
        h.remove(n);
    }
    for n in HOP_BY_HOP {
        h.remove(*n);
    }
}

fn json_error(status: StatusCode, msg: &str) -> Response {
    (status, axum::Json(serde_json::json!({ "error": msg }))).into_response()
}

/// Node-http twin: express answers an early response (e.g. the auth gate's
/// 401) without consuming the request body, and Node's http server then reads
/// the remainder to /dev/null so the client finishes its upload and receives
/// the response. hyper instead drops the unread body and RSTs — a client
/// still mid-upload sees EPIPE instead of the 401. Drain (never parse) with
/// Node-comparable bounds before answering early.
pub(crate) async fn drain_request_body(body: &mut Body) {
    // Node has no request cap at the http layer; the bigJson route parsers
    // top out at 15–40 MB. 100 MB read-and-discard bounds hostile input.
    const CAP: u64 = 100 * 1024 * 1024;
    const WINDOW: Duration = Duration::from_secs(10);
    let started = tokio::time::Instant::now();
    let mut read: u64 = 0;
    loop {
        if read >= CAP || started.elapsed() > WINDOW {
            return;
        }
        let Some(chunk) = next_drain_frame(body, WINDOW).await else {
            return;
        };
        read += chunk.len() as u64;
    }
}

/// One timeout-guarded frame read for the discard loop; None = stop draining
/// (error, EOF, or timeout).
async fn next_drain_frame(body: &mut Body, window: Duration) -> Option<axum::body::Bytes> {
    match tokio::time::timeout(window, BodyExt::frame(body)).await {
        Ok(Some(Ok(f))) => f.into_data().ok(),
        _ => None,
    }
}

/// Reverse-proxy one request to Node, streaming both bodies.
pub async fn proxy(State(st): State<AppState>, mut req: Request) -> Response {
    // Lane B unit 7b (e2e-on-Rust): in standalone (Node-free) mode this is
    // ALSO where Node's one authentication gate lives. A request reaching a
    // proxy leg — router fallback, or a native dispatcher handing back a
    // method/plan it does not serve — is, in Node, a request that would have
    // passed `authenticateToken` before its route ran. Unauthenticated
    // traffic must therefore see the gate's 401/403/500 arms, not the
    // dead-upstream 502 (POST /api/search with no token: Node says 401 before
    // any body parsing, and this must not answer 502). Authenticated traffic
    // to an unported path keeps the 502 — the route is simply not ported
    // (readiness manifest). Internal proxy legs from handlers that already
    // authenticated just pay one more µs-cached SELECT.
    if st.cfg.node_upstream.is_empty() {
        // Node-free: the ONE central no-route path (body parser -> admin /
        // global auth gate -> large parsers -> finalhandler 404), shared
        // with every native handler's unowned arm.
        return collection_writes::standalone_unmatched(&st, req).await;
    }
    // statsCache.invalidateOnWrite twin: an authenticated non-GET /api write
    // bumps that user's stats generation so their cached /stats body is
    // dropped (best-effort; never delays or fails the proxied request).
    stats::on_proxied_write(&st, req.method(), req.uri().path(), req.headers());
    let pq = req
        .uri()
        .path_and_query()
        .map_or("/", axum::http::uri::PathAndQuery::as_str);
    let uri: Uri = match format!("{}{}", st.cfg.node_upstream, pq).parse() {
        Ok(u) => u,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "Bad request URI"),
    };
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip());
    *req.uri_mut() = uri;
    *req.version_mut() = hyper::Version::HTTP_11;
    let h = req.headers_mut();
    strip_hop_by_hop(h);
    // Append the real client to X-Forwarded-For so Node (TRUST_PROXY=loopback)
    // keys its rate limiters on the client, not on 127.0.0.1.
    if let Some(ip) = peer {
        let xff = match h.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            Some(prev) => format!("{prev}, {ip}"),
            None => ip.to_string(),
        };
        if let Ok(v) = HeaderValue::from_str(&xff) {
            h.insert("x-forwarded-for", v);
        }
    }
    match st.client.request(req).await {
        Ok(res) => {
            let (mut parts, body) = res.into_parts();
            strip_hop_by_hop(&mut parts.headers);
            Response::from_parts(parts, Body::new(body))
        }
        Err(e) => {
            tracing::warn!(error = %e, "node upstream request failed");
            json_error(StatusCode::BAD_GATEWAY, "Upstream unavailable")
        }
    }
}

/// REVIEW-errors H2: twin of Node's generic error handler
/// (`server.js:642` — `console.error(err)` then
/// `res.status(500).json({error:'Internal server error'})`), used as the
/// custom response of the `CatchPanicLayer` in `app()`. The body and its
/// Content-Type/Content-Length/ETag stamp order come from the same
/// `express_json` twin the static-asset miss path already live-pins; the
/// COEP/helmet/cors headers arrive on the way back out through the
/// secheaders guard (the catcher sits INNER of that layer). Node's
/// `console.error(err)` twin is the `tracing::error` below — the panic text
/// goes to the log, never to the client.
// CatchPanicLayer invokes this as `fn(Box<dyn Any + Send>) -> Response` and
// tests mount it directly, so the by-value signature is pinned.
#[expect(
    clippy::needless_pass_by_value,
    reason = "CatchPanicLayer custom-handler signature"
)]
pub fn node_panic_500(err: Box<dyn std::any::Any + Send>) -> Response {
    let msg = if let Some(s) = err.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = err.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic (non-string payload)".to_string()
    };
    tracing::error!(panic = %msg, "handler panicked — answering Node's 500");
    static_assets::express_json(
        StatusCode::INTERNAL_SERVER_ERROR,
        "{\"error\":\"Internal server error\"}",
    )
}

/// Original request method, recorded by the standalone HEAD layer before it
/// re-dispatches HEAD as GET (finalhandler's `Cannot HEAD /x` needs it).
#[derive(Clone, Debug)]
pub struct OrigMethod(pub Method);

thread_local! {
    /// Route patterns registered while `app()` builds (see `RRoute`).
    static ROUTE_PATS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// `.route` twin that records the pattern, so the standalone routing layer
/// can resolve Express's case-insensitive / non-strict matches against
/// exactly the routes this process registered.
trait RRoute<S> {
    fn rroute(self, path: &str, m: MethodRouter<S>) -> Self;
}
impl<S: Clone + Send + Sync + 'static> RRoute<S> for Router<S> {
    fn rroute(self, path: &str, m: MethodRouter<S>) -> Self {
        ROUTE_PATS.with(|v| v.borrow_mut().push(path.to_string()));
        self.route(path, m)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Seg<'a> {
    // Ord: matchit priority, static > param > catch-all.
    Catch,
    Param,
    Lit(&'a str),
}

/// axum wildcard-segment prefix (`{*rest}`).
const CATCH_SEGMENT_PREFIX: &str = "{*";
/// axum param-segment opener (`{id}`).
const PARAM_SEGMENT_PREFIX: char = '{';

fn pat_segs(p: &str) -> Vec<Seg<'_>> {
    p.split('/')
        .skip(1)
        .map(|s| {
            if s.starts_with(CATCH_SEGMENT_PREFIX) {
                Seg::Catch
            } else if s.starts_with(PARAM_SEGMENT_PREFIX) {
                Seg::Param
            } else {
                Seg::Lit(s)
            }
        })
        .collect()
}

/// Literal-segment case policy for Express loose matching.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CaseFold {
    Sensitive,
    Insensitive,
}

/// Match `segs` against `pat`; `fold` = literal case policy. Returns the
/// per-segment priority key (higher = more specific) on a match.
fn seg_match(pat: &[Seg<'_>], segs: &[&str], fold: CaseFold) -> Option<Vec<u8>> {
    let mut key = Vec::new();
    for (i, ps) in pat.iter().enumerate() {
        match ps {
            Seg::Catch => {
                let rest = &segs[i.min(segs.len())..];
                if rest.is_empty() || rest.join("/").is_empty() {
                    return None;
                }
                key.push(0);
                return Some(key);
            }
            _ if i >= segs.len() => return None,
            Seg::Param => {
                if segs[i].is_empty() {
                    return None;
                }
                key.push(1);
            }
            Seg::Lit(l) => {
                let ok = if fold == CaseFold::Insensitive {
                    l.eq_ignore_ascii_case(segs[i])
                } else {
                    *l == segs[i]
                };
                if !ok {
                    return None;
                }
                key.push(2);
            }
        }
    }
    (pat.len() == segs.len()).then_some(key)
}

/// Express default routing (no `case sensitive routing` / `strict routing`
/// set in server.js): `/API/Stats` and `/api/stats/` reach the `/api/stats`
/// route. Returns the registered spelling of `path` when it differs and
/// only a case/trailing-slash relaxation makes it match; `None` when the
/// path already matches as typed (or matches nothing). Params and
/// catch-all tails keep their original bytes. Scoped to `/api` — static
/// and SPA lookups are filesystem-cased on Node too.
pub(crate) fn express_canonical_path(path: &str, pats: &[String]) -> Option<String> {
    let first = path.split('/').nth(1)?;
    if !first.eq_ignore_ascii_case("api") {
        return None;
    }
    let exact: Vec<&str> = path.split('/').skip(1).collect();
    let parsed: Vec<Vec<Seg<'_>>> = pats
        .iter()
        .filter(|p| p.starts_with("/api"))
        .map(|p| pat_segs(p))
        .collect();
    if parsed
        .iter()
        .any(|p| seg_match(p, &exact, CaseFold::Sensitive).is_some())
    {
        return None;
    }
    let trimmed = if path.len() > 1 && path.ends_with('/') {
        &path[..path.len() - 1]
    } else {
        path
    };
    let segs: Vec<&str> = trimmed.split('/').skip(1).collect();
    let best = parsed
        .iter()
        .filter_map(|p| seg_match(p, &segs, CaseFold::Insensitive).map(|k| (k, p)))
        .max_by(|a, b| a.0.cmp(&b.0))?
        .1;
    let mut out = String::new();
    for (i, s) in segs.iter().enumerate() {
        out.push('/');
        match best.get(i) {
            Some(Seg::Lit(l)) => out.push_str(l),
            _ => out.push_str(s),
        }
    }
    (out != path).then_some(out)
}

/// Standalone-only outer layer giving the Rust router Express's routing
/// semantics for EVERY route: (1) HEAD runs the GET handler and answers its
/// headers with no body (Express routes HEAD to GET handlers when no HEAD
/// route exists); (2) case-insensitive, trailing-slash-optional path
/// matching (`express_canonical_path`). The original method rides in
/// `OrigMethod` and the original URI in axum's `OriginalUri`, so
/// finalhandler 404s and the API-key GET-only rule still see what the
/// client sent.
async fn express_routing(
    State(pats): State<Arc<Vec<String>>>,
    mut req: Request,
    next: middleware::Next,
) -> Response {
    if let Some(canon) = express_canonical_path(req.uri().path(), &pats) {
        let pq = match req.uri().query() {
            Some(q) => format!("{canon}?{q}"),
            None => canon,
        };
        if let Ok(pq) = pq.parse::<axum::http::uri::PathAndQuery>() {
            let mut parts = req.uri().clone().into_parts();
            parts.path_and_query = Some(pq);
            if let Ok(u) = Uri::from_parts(parts) {
                *req.uri_mut() = u;
            }
        }
    }
    let orig = req.method().clone();
    req.extensions_mut().insert(OrigMethod(orig.clone()));
    if orig != Method::HEAD {
        return next.run(req).await;
    }
    *req.method_mut() = Method::GET;
    let res = auth::HEAD_AS_GET.scope(true, next.run(req)).await;
    let (mut parts, body) = res.into_parts();
    if !parts.headers.contains_key(header::CONTENT_LENGTH) {
        if let Some(n) = HttpBody::size_hint(&body).exact() {
            parts
                .headers
                .insert(header::CONTENT_LENGTH, HeaderValue::from(n));
        }
    }
    Response::from_parts(parts, Body::empty())
}

/// Base router: spawns the background housekeeping tasks the router relies
/// on and returns the router seeded with /api/health (spawning lives with
/// the router build; order matches the historical inline sequence).
fn base_router_with_housekeeping(state: &AppState) -> Router<AppState> {
    // Health cache prober (iter 17): keeps the last healthy Node response
    // warm so the handler answers from memory while fresh. SCRYBOX_HEALTH_CACHE=0
    // disables both the prober and the cache lookup (iter-16 live proxy).
    ROUTE_PATS.with(|v| v.borrow_mut().clear());
    health::spawn_prober(state);
    // Heap hygiene (memory queue item 2, MEMORY.md #4): in-code glibc
    // tuning (mmap threshold, arena cap) plus malloc_trim on an idle timer,
    // independent of route-group ownership so the kill switches can't
    // disable it. Idempotent with the collection/search paths.
    collection::spawn_idle_trim_timer(state);
    Router::new().rroute("/api/health", get(health::handle))
}

/// Node/static fallback. The native-route layers (traffic gate, panic->500,
/// secheaders) are applied separately in `apply_native_layers`, BEFORE this
/// fallback is registered: axum applies `.layer()` only to routes registered
/// above it, so this ordering is load-bearing.
fn mount_layers_and_fallback(router: Router<AppState>, state: &AppState) -> Router<AppState> {
    match state.cfg.static_dir.clone() {
        Some(dir) => {
            // Static hits are served by Rust; misses (API, SPA deep links,
            // /scan-assets, portal) go to Node unchanged.
            let fallback = any(proxy).with_state(state.clone());
            if state.cfg.node_upstream.is_empty() {
                // Node-free: no Node stamps helmet/COEP/cors on the
                // fallback's replies (unknown /api 401/404, static misses),
                // so the secheaders twin must cover the fallback too.
                let fallback = fallback.layer(middleware::from_fn(secheaders::guard));
                router.fallback_service(ServeDir::new(dir).fallback(fallback))
            } else {
                router.fallback_service(ServeDir::new(dir).fallback(fallback))
            }
        }
        None if state.cfg.node_upstream.is_empty() => router.fallback_service(
            any(proxy)
                .with_state(state.clone())
                .layer(middleware::from_fn(secheaders::guard)),
        ),
        None => router.fallback(proxy),
    }
}

/// Panic-route test hook, first-traffic gate, panic->500 catcher, and the
/// secheaders twin: the layers that wrap ONLY the native routes (layers
/// added later are outer in axum; the fallback registered afterwards stays
/// outside them, exactly like Node's middleware split).
fn apply_native_layers(router: Router<AppState>, state: AppState) -> Router<AppState> {
    // Lane B unit 5a: security-header stack (COEP/helmet-8/cors twins) over
    // the NATIVE routes only. Attached before the fallback is registered so
    // proxied traffic keeps Node's own header output untouched — axum
    // applies .layer() only to the routes added above it.
    //
    // REVIEW-errors H2 red-before-fix hook (tests/panic_500.rs): a route
    // that ALWAYS panics, registered only under the same full production
    // layer stack (CatchPanic inside secheaders::guard). Gated on an env
    // var nothing in production sets; when unset the route does not exist,
    // not even as a 404 (falls through to proxy like every unowned path).
    let router = if std::env::var("SCRYBOX_TEST_PANIC_ROUTE").is_ok() {
        // Diverging handler as a named async fn with an explicit return
        // type: an inline `|| async { panic!(..) }` closure leaves the
        // future's Output = ! and trips the (deny-by-default)
        // never-type-fallback rust_2024_compat lint.
        #[expect(
            clippy::panic,
            reason = "deliberate red-before-fix panic; route exists only under SCRYBOX_TEST_PANIC_ROUTE for tests/panic_500.rs"
        )]
        async fn boom() -> StatusCode {
            // INFALLIBLE: deliberate panic; route mounted only when SCRYBOX_TEST_PANIC_ROUTE is set for the panic->500 test
            panic!("SCRYBOX_TEST_PANIC_ROUTE: intentional handler panic (REVIEW-errors H2 test)")
        }
        router.rroute("/api/__test_panic", any(boom))
    } else {
        router
    };
    // Memory queue item 6 (MEMORY.md #9, Gate D): first-traffic trigger.
    // The boot-time eager warmers (stats boot warm today; the pattern is
    // reusable) park on `wait_traffic()` until the FIRST real request
    // arrives, so an idle process never pays their HWM. /api/health is
    // excluded on purpose: uptime probes (docker/orchestrator) poll it
    // forever, and a health-only process is by definition still idle.
    // Mounted with the routes above the fallback (like secheaders), so
    // proxied/static traffic never touches it.
    let router = router.layer(middleware::from_fn_with_state(
        state,
        |State(st): State<AppState>, req: Request, next: middleware::Next| async move {
            if req.uri().path() != "/api/health" {
                st.note_traffic();
            }
            next.run(req).await
        },
    ));
    // REVIEW-errors H2 (fix queue): tower-http CatchPanicLayer answering
    // Node's generic error handler (server.js:642 `res.status(500).json(
    // {error:'Internal server error'})`) byte-for-byte on a handler panic
    // instead of hyper resetting the connection. Placed INNER of the
    // secheaders guard (layers added later are outer in axum): the panic
    // unwinds out of the handler into the catcher, the resulting 500 then
    // travels back OUT through the guard, which stamps the same COEP/
    // helmet/cors twin headers Node's stack had already set before the
    // route threw. Only covers routes registered above (the native ones);
    // the Node-proxy fallback carries Node's own error output by design.
    // Requires panic = "unwind" (workspace Cargo.toml profile — do not set
    // panic = "abort").
    let router = router.layer(tower_http::catch_panic::CatchPanicLayer::custom(
        node_panic_500,
    ));
    router.layer(middleware::from_fn(secheaders::guard))
}

/// Build the router. Ported routes are mounted explicitly; everything else
/// falls back to Node (optionally after a static-file lookup).
pub fn app(state: AppState) -> Router {
    let router = base_router_with_housekeeping(&state);
    let router = mount_core_routes(router, &state);
    let router = mount_stats_auth_routes(router, &state);
    let router = mount_catalog_routes(router, &state);
    let router = mount_decks_routes(router, &state);
    let router = mount_settings_routes(router, &state);
    let router = mount_reads_routes(router, &state);
    // Registration order is load-bearing for ROUTE_PATS (see
    // mount_marketplace_routes): marketplace → lists → moxfield → manabox.
    let router = mount_marketplace_routes(router, &state);
    let router = mount_lists_routes(router, &state);
    let router = mount_moxfield_manabox_routes(router, &state);
    let router = mount_static_routes(router, &state);
    let router = mount_scan_routes(router, &state);
    let router = apply_native_layers(router, state.clone());
    let router = mount_layers_and_fallback(router, &state);
    let pats = Arc::new(ROUTE_PATS.with(|v| std::mem::take(&mut *v.borrow_mut())));
    let standalone = state.cfg.node_upstream.is_empty();
    let router = router
        .layer(tower_http::trace::TraceLayer::new_for_http())
        // REVIEW-auth H1 backstop: DefaultBodyLimit at the largest route
        // parser ceiling (manabox-sync 40mb, server.js:464). Raw to_bytes
        // reads already cap themselves per-route (collection_writes::
        // read_parts / cards_tags::read_body); this guards any future
        // extractor-based (Json/Form/Bytes) route against unbounded
        // buffering. Note axum's extractor-only semantics: it does NOT
        // touch the raw proxy path — correct, Node streams those.
        .layer(tower_http::limit::RequestBodyLimitLayer::new(
            40 * 1024 * 1024,
        ))
        .with_state(state);
    if !standalone {
        // Hybrid: Node still authors every relaxed match / HEAD through the
        // proxy, exactly as before.
        return router;
    }
    // URI rewrite must happen BEFORE routing, so the layer wraps the whole
    // inner Router as a service under an empty outer Router.
    let svc = tower::Layer::layer(
        &middleware::from_fn_with_state(pats, express_routing),
        router,
    );
    Router::new().fallback_service(svc)
}
