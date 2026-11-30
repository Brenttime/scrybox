//! Rust port of the Scryfall HTTP layer in `backend/src/scryfallApi.js`
//! (Lane B unit 1: client, rate-limited queue, 429 cooldown, retry ladder,
//! 404 breaker).
//!
//! One global serialized queue paces every upstream request, exactly like
//! the Node `scryfallQueue` chain: Scryfall publishes HARD per-endpoint
//! limits (`/docs/api/rate-limits`) — 2/second on
//! `/cards/(search|named|random|collection)`, 10/minute on `/cards/manifest`,
//! 10/second on everything else — and per-caller delays that cannot see each
//! other are what earned this app 429s before the shared queue existed.
//! A 429 arms a queue-wide cooldown (`Retry-After` header, else 60 s),
//! because backing off only the offending request keeps the penalty alive.
//!
//! The local sidecar (`LOCAL_SCRYFALL_ENABLED`) is NOT paced: the gaps and
//! the cooldown exist only because Scryfall demands them, and local answers
//! must never queue behind a 60 s upstream freeze. Same rule as
//! `isLocalScryfallTarget` in Node: evaluated on the EFFECTIVE url, and
//! `upstream: true` callers (TCGplayer-priced endpoints) always keep the
//! limiter.
//!
//! `SCRYFALL_BASE_URL` overrides the upstream base. It exists so tests and
//! the DB-diff harness can face a fixture server with the limiter ACTIVE
//! (`LOCAL_SCRYFALL` mode skips pacing and would test nothing); production
//! never sets it.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http_body_util::BodyExt;
use hyper::header::{ACCEPT, CONTENT_TYPE, RETRY_AFTER, USER_AGENT};
use hyper::{Method, Request};
use hyper_util::client::legacy::connect::HttpConnector;
use serde_json::Value;

use crate::poison::LockExt;
use crate::util::now_ms;

pub const UPSTREAM_BASE: &str = "https://api.scryfall.com";
/// axios client timeout in the Node client (scryfallApi.js).
const REQUEST_TIMEOUT: Duration = Duration::from_millis(6000);
/// Node's `SCRYFALL_DEFAULT_COOLDOWN_MS` — what a 429 without Retry-After costs.
pub const DEFAULT_COOLDOWN_MS: i64 = 60_000;
/// Bucket keys mirror Node's (the limiter keys a bucket by the regex source
/// string that owns it).
pub const CARD_ENDPOINTS_KEY: &str = r"^\/cards\/(search|named|random|collection)\b";
pub const MANIFEST_KEY: &str = r"^\/cards\/manifest\b";

/// Env-derived configuration (mirrors the Node constants).
#[derive(Clone, Debug)]
pub struct ScryEnv {
    pub local: bool,
    pub local_url: String,
    pub base_url: String,
    pub gap_scale: f64,
}

impl ScryEnv {
    pub fn from_env() -> Self {
        Self {
            local: std::env::var("LOCAL_SCRYFALL_ENABLED").as_deref() == Ok("true"),
            // TOTORO mono: explicit URL = external engine over HTTP; unset
            // with the in-process engine configured = the in-process sentinel.
            local_url: crate::lsf::local_scryfall_url(),
            base_url: std::env::var("SCRYFALL_BASE_URL")
                .unwrap_or_else(|_| UPSTREAM_BASE.to_string())
                .trim_end_matches('/')
                .to_string(),
            gap_scale: std::env::var("SCRYFALL_GAP_SCALE")
                .ok()
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|v: &f64| v.is_finite())
                .unwrap_or(1.0),
        }
    }

    /// Per-bucket pacing gaps in ms, scaled by `SCRYFALL_GAP_SCALE` — the
    /// same scale Node's e2e suite uses.
    pub fn gaps_ms(&self) -> Gaps {
        let s = self.gap_scale;
        Gaps {
            card_ms: (500.0 * s) as u64,
            manifest_ms: (10_000.0 * s) as u64,
            floor_ms: (100.0 * s) as u64,
        }
    }
}

/// True for /cards/(search|named|random|collection) paths — the 2/second
/// bucket. Node's regex is `^\/cards\/(search|named|random|collection)\b`;
/// \b means the next char is not [A-Za-z0-9_].
pub fn is_card_endpoint_path(path: &str) -> bool {
    const NAMES: [&str; 4] = ["search", "named", "random", "collection"];
    let Some(rest) = path.strip_prefix("/cards/") else { return false };
    NAMES.iter().any(|n| {
        rest.starts_with(n)
            && match rest.as_bytes().get(n.len()) {
                None => true,
                Some(c) => !(c.is_ascii_alphanumeric() || *c == b'_'),
            }
    })
}

/// Path portion of an absolute URL (Node `endpointGap` reads path only).
fn url_path(url: &str) -> &str {
    match url.split_once("://") {
        Some((_, rest)) => match rest.find('/') {
            Some(i) => {
                let p = &rest[i..];
                p.split('?').next().unwrap_or(p)
            }
            None => "",
        },
        None => url.split('?').next().unwrap_or(url),
    }
}

/// The scaled pacing gaps (ms) for the limiter buckets. Field order matches
/// the bucket list in the module docs: the 2/s card bucket, the 10/min
/// manifest bucket, and the global floor any two paced requests share.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(clippy::struct_field_names, reason = "the _ms suffix states each gap's unit; these are pacing constants where the unit is the point")]
pub struct Gaps {
    /// `/cards/(search|named|random|collection)` — 2/second.
    pub card_ms: u64,
    /// `/cards/manifest` — 10/minute.
    pub manifest_ms: u64,
    /// Floor between any two paced requests.
    pub floor_ms: u64,
}

/// The default (non-bucketed) endpoint gap, unscaled — Node's `endpointGap`
/// fallback for everything that is neither a card endpoint nor the manifest.
const DEFAULT_ENDPOINT_GAP_MS: u64 = 100;

/// Which limiter bucket a path falls in. An enum rather than a bare key
/// string so the bucket→key and bucket→gap mappings live with the variants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bucket {
    CardEndpoints,
    Manifest,
    Default,
}

impl Bucket {
    /// Limiter-map key — Node's regex source string that owns the bucket.
    pub fn key(self) -> &'static str {
        match self {
            Bucket::CardEndpoints => CARD_ENDPOINTS_KEY,
            Bucket::Manifest => MANIFEST_KEY,
            Bucket::Default => "default",
        }
    }

    /// The gap this bucket must keep between consecutive requests. The
    /// default bucket is the unscaled Node constant, not the global floor.
    pub fn gap_ms(self, gaps: Gaps) -> u64 {
        match self {
            Bucket::CardEndpoints => gaps.card_ms,
            Bucket::Manifest => gaps.manifest_ms,
            Bucket::Default => DEFAULT_ENDPOINT_GAP_MS,
        }
    }
}

/// Which limiter bucket a path falls in.
pub fn endpoint_bucket(path: &str) -> Bucket {
    if is_card_endpoint_path(path) {
        Bucket::CardEndpoints
    } else if path.starts_with("/cards/manifest") {
        Bucket::Manifest
    } else {
        Bucket::Default
    }
}

/// Everything the pure wait computation needs for one paced request,
/// with the clock injected (the inputs Node's `waitFor` reads from the
/// queue state at call time).
#[derive(Clone, Copy, Debug)]
pub struct PacingSnapshot {
    pub now: i64,
    pub last_all: i64,
    pub last_endpoint: i64,
    pub cooldown_until: i64,
    /// Gap this request's bucket must keep, ms.
    pub gap_ms: u64,
    /// Global floor between any two paced requests, ms.
    pub floor_ms: u64,
}

/// Pure wait computation (Node `waitFor`): the request's endpoint gap, the
/// global floor, and any active 429 cooldown — whichever is longest.
/// Exposed for tests with an injected clock.
pub fn wait_for(snap: &PacingSnapshot) -> i64 {
    [
        snap.cooldown_until - snap.now,
        snap.gap_ms as i64 - (snap.now - snap.last_endpoint),
        snap.floor_ms as i64 - (snap.now - snap.last_all),
        0,
    ]
    .into_iter()
    .max()
    .unwrap_or(0)
}

/// Positional compatibility shim over [`wait_for`], kept only because
/// `tests/scryfall_jobs.rs::limiter_wait_math` (outside this lane) calls
/// it positionally as a pure pacing fixture. New callers pass a
/// [`PacingSnapshot`]; once that test moves, delete this shim (the
/// review-round-2 follow-up).
#[expect(clippy::too_many_arguments, reason = "tests/scryfall_jobs.rs (outside this lane) calls this positionally as a pure pacing fixture; the params-struct form is wait_for(&PacingSnapshot)")]
pub fn wait_ms(
    now: i64,
    last_all: i64,
    last_endpoint: i64,
    cooldown_until: i64,
    gap: u64,
    floor: u64,
) -> i64 {
    wait_for(&PacingSnapshot {
        now,
        last_all,
        last_endpoint,
        cooldown_until,
        gap_ms: gap,
        floor_ms: floor,
    })
}

#[derive(Debug, Clone)]
pub struct ScryError {
    pub status: Option<u16>,
    pub message: String,
    /// Retry-After seconds carried out of a 429 response for the cooldown.
    pub retry_after_secs: Option<i64>,
}

impl ScryError {
    pub fn is_status(&self, code: u16) -> bool {
        self.status == Some(code)
    }
    fn transport(message: impl Into<String>) -> Self {
        Self { status: None, message: message.into(), retry_after_secs: None }
    }

    /// The `err.message` an axios client error carries in Node — what a
    /// route catch interpolates into `... failed: ${err.message}`. Used by
    /// the Node-free legs that used to replay the request to Node so its
    /// own message rode verbatim:
    ///   * HTTP status            → `Request failed with status code N`
    ///   * 6000 ms client timeout → `timeout of 6000ms exceeded`
    ///   * DNS failure            → `getaddrinfo ENOTFOUND <host>`
    ///   * any other connect fail → `connect ECONNREFUSED <host>:<port>`
    pub fn axios_message(&self) -> String {
        if let Some(s) = self.status {
            return format!("Request failed with status code {s}");
        }
        let m = self.message.as_str();
        if m.ends_with(": timeout") {
            return format!("timeout of {}ms exceeded", REQUEST_TIMEOUT.as_millis());
        }
        let Some((url, err)) = m.split_once(": ") else { return m.to_string() };
        let Ok(uri) = url.parse::<hyper::Uri>() else { return m.to_string() };
        let host = uri.host().unwrap_or("").to_string();
        let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("https") { 443 } else { 80 });
        let low = err.to_ascii_lowercase();
        if low.contains("dns") || low.contains("lookup") || low.contains("resolve") {
            return format!("getaddrinfo ENOTFOUND {host}");
        }
        if low.contains("reset") {
            return "read ECONNRESET".to_string();
        }
        format!("connect ECONNREFUSED {host}:{port}")
    }
}

impl std::fmt::Display for ScryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(s) => write!(f, "{s}: {}", self.message),
            None => write!(f, "{}", self.message),
        }
    }
}

/// Per-request options — the port of the Node `config` bits that steer the
/// limiter path.
#[derive(Clone, Debug, Default)]
pub struct ScryOpts {
    /// Pin to `api.scryfall.com` even with the sidecar on (`TCGplayer` prices).
    pub upstream: bool,
    /// Apply the 404 breaker to this call (404 is an answer: cache it
    /// negatively so repeats don't re-pay upstream).
    pub breaker: bool,
}

/// 404 breaker TTL (ms). Node caches negative answers per-caller (runWalk's
/// 404 cache, priceEstimates' askedOracle); this is the shared-client form
/// of the same protection.
const BREAKER_TTL_MS: i64 = 10 * 60 * 1000;

struct LimiterState {
    last_all: i64,
    last_by_endpoint: HashMap<String, i64>,
    cooldown_until: i64,
}

/// Outcome of `Scry::resolve`: the effective absolute URL for the wire.
struct Resolved {
    url: String,
    /// False when a sidecar swap put the request on a local host (unpaced).
    paced: bool,
}

/// Node `noteRateLimit`: a 429 pauses EVERY request for Retry-After
/// (seconds, else 60 s), extending the window, never shortening it.
fn note_rate_limit(state: &mut LimiterState, retry_after_secs: Option<i64>) {
    let wait = retry_after_secs.map_or(DEFAULT_COOLDOWN_MS, |s| s.max(0) * 1000);
    let until = now_ms() + wait;
    if until > state.cooldown_until {
        state.cooldown_until = until;
        tracing::warn!("Scryfall rate-limited us — pausing all Scryfall traffic for {}s", wait / 1000);
    }
}

/// Shared HTTPS connector, built once. `with_native_roots` returns Err on
/// hosts with no usable native root certificates (slim images, broken
/// ca-certificates), so the `OnceLock` caches the whole `Result` and the
/// request path folds the error into a transport `ScryError` instead of
/// panicking — same handling as `marketplace::client::mp_connector`.
fn https_connector() -> Result<&'static hyper_rustls::HttpsConnector<HttpConnector>, String> {
    static CONNECTOR: std::sync::OnceLock<
        Result<hyper_rustls::HttpsConnector<HttpConnector>, String>,
    > = std::sync::OnceLock::new();
    CONNECTOR
        .get_or_init(|| {
            hyper_rustls::HttpsConnectorBuilder::new()
                .with_native_roots()
                .map(|b| b.https_or_http().enable_http1().build())
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(String::clone)
}

/// The shared client. Cheap to clone (Arc interior); one per process so the
/// queue is global, exactly like the module-level `scryfallQueue`.
#[derive(Clone)]
pub struct Scry {
    env: ScryEnv,
    inner: Arc<Inner>,
}

struct Inner {
    /// Lazy so a broken native trust store becomes a transport `ScryError`
    /// on the request path (see `https_connector`), never a boot panic. If
    /// the connector fails to build, `send` returns before touching it.
    client: std::sync::OnceLock<
        hyper_util::client::legacy::Client<hyper_rustls::HttpsConnector<HttpConnector>, String>,
    >,
    /// One global queue: the mutex serializes paced requests (wait + fetch
    /// under the lock), matching the Node promise-chain.
    queue: tokio::sync::Mutex<LimiterState>,
    breaker: Mutex<HashMap<String, i64>>,
}

impl Scry {
    /// The configured upstream base (`SCRYFALL_BASE_URL`).
    pub fn base_url(&self) -> &str {
        &self.env.base_url
    }

    pub fn new(env: ScryEnv) -> Self {
        Self {
            env,
            inner: Arc::new(Inner {
                client: std::sync::OnceLock::new(),
                queue: tokio::sync::Mutex::new(LimiterState {
                    last_all: 0,
                    last_by_endpoint: HashMap::new(),
                    cooldown_until: 0,
                }),
                breaker: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn env(&self) -> &ScryEnv {
        &self.env
    }

    /// Node `scryUrl`: rewrite an absolute api.scryfall.com URL onto the
    /// sidecar when `LOCAL_SCRYFALL` is on.
    pub fn scry_url(&self, u: &str) -> String {
        if self.env.local {
            u.replacen(UPSTREAM_BASE, &self.env.local_url, 1)
        } else {
            u.to_string()
        }
    }

    /// Resolve a caller URL + opts to the effective absolute URL that hits
    /// the wire and whether the limiter applies (Node `scryRequest` +
    /// `isLocalScryfallTarget`, evaluated on the EFFECTIVE url).
    fn resolve(&self, url: &str, opts: &ScryOpts) -> Resolved {
        if opts.upstream {
            // Node pins baseURL to api.scryfall.com for upstream calls; the
            // base override (tests/harness only) moves that pin too.
            let abs = if url.starts_with("http://") || url.starts_with("https://") {
                url.replacen(UPSTREAM_BASE, &self.env.base_url, 1)
            } else {
                format!("{}{}", self.env.base_url, url)
            };
            return Resolved { url: abs, paced: true };
        }
        let abs = if url.starts_with("http://") || url.starts_with("https://") {
            self.scry_url(url)
        } else {
            let base = if self.env.local { &self.env.local_url } else { &self.env.base_url };
            format!("{base}{url}")
        };
        // Pacing only applies to what still faces upstream: a sidecar swap
        // onto a local host skips it (the queue would freeze local searches
        // behind 60 s upstream cooldowns); anything not swapped keeps it.
        let paced = if self.env.local { !host_is_local(&abs) } else { true };
        Resolved { url: abs, paced }
    }

    /// GET / POST through the shared queue, returning the parsed JSON body
    /// (None when the body is not JSON — Node callers guard `resp.data`).
    pub async fn get(&self, url: &str, opts: &ScryOpts) -> Result<Option<Value>, ScryError> {
        self.request(Method::GET, url, None, opts).await
    }
    pub async fn post(
        &self,
        url: &str,
        body: Value,
        opts: &ScryOpts,
    ) -> Result<Option<Value>, ScryError> {
        self.request(Method::POST, url, Some(body), opts).await
    }

    /// GET that treats 404 as an empty answer (getOracleText/getCardById
    /// semantics): Ok(None), no retry, and — with `breaker` — repeats of the
    /// same URL inside the TTL never touch the wire again.
    pub async fn get_opt(&self, url: &str, opts: &ScryOpts) -> Result<Option<Value>, ScryError> {
        let abs = self.resolve(url, opts).url;
        if opts.breaker {
            let hit = self
                .inner
                .breaker
                .guard()
                .get(&abs)
                .is_some_and(|&expiry| expiry > now_ms());
            if hit {
                return Ok(None);
            }
        }
        match self.request(Method::GET, url, None, opts).await {
            Ok(v) => {
                if opts.breaker {
                    self.inner.breaker.guard().remove(&abs);
                }
                Ok(v)
            }
            Err(e) if e.is_status(404) => {
                if opts.breaker {
                    self.inner.breaker.guard().insert(abs, now_ms() + BREAKER_TTL_MS);
                }
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Node `scryGetRetried` / `scryPostRetried`: re-queue on 429 up to
    /// `retries` attempts. The wait itself is the shared cooldown; a retry
    /// just lines up behind it again. `attempt` is one try (GET or POST);
    /// the ladder itself is the shared part.
    async fn retry_on_429<F, Fut>(
        &self,
        retries: u32,
        mut attempt: F,
    ) -> Result<Option<Value>, ScryError>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<Option<Value>, ScryError>>,
    {
        let mut last: Option<ScryError> = None;
        for i in 0..retries {
            match attempt().await {
                Ok(v) => return Ok(v),
                Err(e) => {
                    if e.is_status(429) && i + 1 < retries {
                        last = Some(e);
                        continue;
                    }
                    return Err(e);
                }
            }
        }
        Err(last.unwrap_or_else(|| ScryError::transport("retry loop exited")))
    }

    pub async fn get_retried(
        &self,
        url: &str,
        opts: &ScryOpts,
        retries: u32,
    ) -> Result<Option<Value>, ScryError> {
        self.retry_on_429(retries, || self.get(url, opts)).await
    }

    pub async fn post_retried(
        &self,
        url: &str,
        body: Value,
        opts: &ScryOpts,
        retries: u32,
    ) -> Result<Option<Value>, ScryError> {
        self.retry_on_429(retries, || self.post(url, body.clone(), opts))
            .await
    }

    async fn request(
        &self,
        method: Method,
        url: &str,
        body: Option<Value>,
        opts: &ScryOpts,
    ) -> Result<Option<Value>, ScryError> {
        let resolved = self.resolve(url, opts);
        if !resolved.paced {
            return self.send(method, &resolved.url, body).await;
        }
        // Serialize through the global queue, waiting out the endpoint gap /
        // floor / cooldown before stamping the clocks. The loop rechecks
        // after every sleep: a 429 can arm the cooldown while this request
        // sits queued (Node's `for (let w = waitFor(url); ...)` recheck).
        let mut state = self.inner.queue.lock().await;
        loop {
            let gaps = self.env.gaps_ms();
            let bucket = endpoint_bucket(url_path(&resolved.url));
            let now = now_ms();
            let wait = wait_for(&PacingSnapshot {
                now,
                last_all: state.last_all,
                last_endpoint: *state.last_by_endpoint.get(bucket.key()).unwrap_or(&0),
                cooldown_until: state.cooldown_until,
                gap_ms: bucket.gap_ms(gaps),
                floor_ms: gaps.floor_ms,
            });
            if wait <= 0 {
                break;
            }
            drop(state);
            tokio::time::sleep(Duration::from_millis(wait.min(5_000) as u64)).await;
            state = self.inner.queue.lock().await;
        }
        let now = now_ms();
        let key = endpoint_bucket(url_path(&resolved.url)).key();
        state.last_all = now;
        state.last_by_endpoint.insert(key.to_string(), now);
        let r = self.send(method.clone(), &resolved.url, body.clone()).await;
        if let Err(e) = &r {
            if e.is_status(429) {
                note_rate_limit(&mut state, e.retry_after_secs);
            }
        }
        r
    }

    /// Build the outbound request (headers mirror the Node axios defaults).
    fn build_request(
        method: Method,
        abs: &str,
        body: Option<Value>,
    ) -> Result<Request<String>, ScryError> {
        let uri = abs.parse::<hyper::Uri>().map_err(|e| ScryError::transport(format!("bad url {abs}: {e}")))?;
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(USER_AGENT, "Scrybox/1.0")
            .header(ACCEPT, "application/json");
        match body {
            Some(b) => {
                builder = builder.header(CONTENT_TYPE, "application/json");
                builder.body(b.to_string())
            }
            None => builder.body(String::new()),
        }
        .map_err(|e| ScryError::transport(format!("request build: {e}")))
    }

    async fn send(
        &self,
        method: Method,
        abs: &str,
        body: Option<Value>,
    ) -> Result<Option<Value>, ScryError> {
        let req = Self::build_request(method, abs, body)?;

        // TOTORO mono: the in-process engine sentinel never touches a socket —
        // same request, same handler bytes, via the ScryfallEngine seam.
        let res: hyper::Response<axum::body::Body> = if crate::lsf::is_inproc_url(abs) {
            let (parts, body) = req.into_parts();
            let req = Request::from_parts(parts, axum::body::Body::from(body));
            let eng = crate::lsf::inproc().ok_or_else(|| ScryError::transport(format!("{abs}: local scryfall engine not ready")))?;
            tokio::time::timeout(REQUEST_TIMEOUT, crate::lsf::ScryfallEngine::call(eng.as_ref(), req))
                .await
                .map_err(|_elapsed| ScryError::transport(format!("{abs}: timeout")))?
                .map_err(|e| ScryError::transport(format!("{abs}: {e}")))?
        } else {
            // A broken native trust store surfaces here as a transport
            // error (never a panic); the in-process sentinel path above
            // never needs the connector at all.
            let connector = https_connector()
                .map_err(|e| ScryError::transport(format!("native root certificates: {e}")))?;
            let client = self.inner.client.get_or_init(|| {
                hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                    .pool_idle_timeout(Duration::from_secs(30))
                    .build(connector.clone())
            });
            tokio::time::timeout(REQUEST_TIMEOUT, client.request(req))
                .await
                .map_err(|_elapsed| ScryError::transport(format!("{abs}: timeout")))?
                .map_err(|e| ScryError::transport(format!("{abs}: {e}")))?
                .map(axum::body::Body::new)
        };

        let status = res.status().as_u16();
        let retry_after_secs = if status == 429 {
            res.headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<i64>().ok())
        } else {
            None
        };
        let bytes = res
            .into_body()
            .collect()
            .await
            .map_err(|e| ScryError { status: Some(status), message: format!("body: {e}"), retry_after_secs })?
            .to_bytes();
        if status >= 400 {
            return Err(ScryError {
                status: Some(status),
                message: format!("{abs} -> {status}"),
                retry_after_secs,
            });
        }
        let text = String::from_utf8_lossy(&bytes[..]);
        Ok(serde_json::from_str::<Value>(&text).ok())
    }

    /// 429 cooldown state for tests/health: `Some(until_ms)` while cooling.
    pub async fn cooldown_until(&self) -> Option<i64> {
        let s = self.inner.queue.lock().await;
        (s.cooldown_until > now_ms()).then_some(s.cooldown_until)
    }

    /// True when the breaker currently holds a negative entry for a URL
    /// (effective form). Test hook.
    #[expect(clippy::unused_async, reason = "tests/scryfall_jobs.rs:711 (outside this lane) awaits this; dropping async would change that test's call")]
    // Review round 2 asked to drop the trait-impl expect on the theory that
    // only `unused_async` exists; lane_check.sh (build-server clippy) still
    // emits `clippy::unused_async_trait_impl` for this fn, so the expect is
    // fulfilled on this toolchain — removing it leaves a gate warning.
    #[expect(clippy::unused_async_trait_impl, reason = "build-server clippy flags this async trait impl without .await; async kept only for the out-of-lane test caller (see unused_async expect above)")]
    pub async fn breaker_hit(&self, url: &str, opts: &ScryOpts) -> bool {
        let abs = self.resolve(url, opts).url;
        self.inner
            .breaker
            .guard()
            .get(&abs)
            .is_some_and(|&expiry| expiry > now_ms())
    }

    /// priceEstimates.js `askedOracle` (module-scope `const askedOracle =
    /// new Set()`): floorless oracle ids already asked THIS PROCESS, so a
    /// never-priced card is not re-asked every sweep. Deliberately a process
    /// static, not per-`Scry`: the sweep timers build a fresh `Scry` each
    /// tick (`sweep_once`), and a per-client set would reset between ticks.
    /// Associated functions (no `self`): the state is process-wide, not
    /// client-owned.
    pub fn asked_oracle_taken(oid: &str) -> bool {
        asked_oracle_set().guard().contains(oid)
    }
    pub fn mark_asked_oracle(oid: &str) {
        asked_oracle_set().guard().insert(oid.to_string());
    }
}

fn asked_oracle_set() -> &'static Mutex<HashSet<String>> {
    static ASKED_ORACLE: std::sync::OnceLock<Mutex<HashSet<String>>> = std::sync::OnceLock::new();
    ASKED_ORACLE.get_or_init(|| Mutex::new(HashSet::new()))
}

fn host_is_local(abs: &str) -> bool {
    let Some((_, rest)) = abs.split_once("://") else { return false };
    let authority = rest.split('/').next().unwrap_or("");
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = host.split(':').next().unwrap_or("").to_ascii_lowercase();
    host != "api.scryfall.com"
}
