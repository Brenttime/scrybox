//! TOTORO mono scan2 — the cardscan sidecar's five Scrybox-facing endpoints
//! served in-process (`/api/health`, `/api/detect-cards`, `/api/scan-frame`,
//! `/api/scan-scene`, `/api/scene-complete`), ported from cardscan
//! `server.py` on the real `OpenCV` (opencv crate) + the `PP-OCRv6` recogniser
//! already ported in `scan_ocr`.
//!
//! `cardscan.rs` calls [`handle`] instead of the HTTP sidecar unless
//! `CARDSCAN_URL` is explicitly set. Data: `SCRYBOX_CARDSCAN_DATA` holds
//! `oracle_titles.json` (+ `oracle_index.meta.json`) and
//! `printing_index.json` (+ `.meta.json`), the same files the sidecar's
//! `data/` volume carries; the recogniser model comes from
//! `SCRYBOX_OCR_MODEL_DIR`.

pub mod cancel;
pub mod code_digits;
pub mod detect;
pub mod jobs;
pub mod nightly;
pub mod num;
pub mod printings;
pub mod scene;

use crate::scan_ocr;
use crate::scan_ocr::names::Oracle;
use crate::scan_ocr::rec;
use printings::Printings;
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, Instant};

// The three resolver-facing indexes are the engine's public read surface;
// the history/identity locks stay private and are reached only through the
// scene entry points (`Engine::ctx`).
#[expect(
    clippy::partial_pub_fields,
    reason = "oracle/printings/rec are read directly by route handlers; history/scan are lock-guarded internals"
)]
pub struct Engine {
    pub oracle: Oracle,
    pub printings: Printings,
    pub rec: Arc<rec::RecEngine>,
    history: Mutex<scene::History>,
    /// `_SCAN_LOCK` + the per-session identity cache it guards.
    scan: Mutex<scene::IdentityCache>,
}

/// The live engine. TOTORO nightly: a hot-swappable slot instead of a
/// `OnceLock`, so the daily index refresh installs a freshly built engine
/// without a restart (in-flight scans keep their `Arc` to the old one).
static ENGINE: HotSlot<Engine> = HotSlot::new();
/// Serialises the lazy first load (the `OnceLock`'s init exclusivity).
static LOAD: Mutex<()> = Mutex::new(());

/// Explicit `CARDSCAN_URL` keeps the HTTP sidecar path.
/// Longest a status probe waits for the lazy engine load (cardscan.rs sets
/// its in-process status timeout just above this).
pub const STATUS_LOAD_WAIT: Duration = Duration::from_secs(20);

pub fn http_mode() -> bool {
    std::env::var("CARDSCAN_URL").is_ok_and(|s| !s.is_empty())
}

/// A lock was poisoned: a thread panicked while holding it. Both guarded
/// values here (`LOAD`'s unit token and the slot's `Option<Result<Arc,
/// String>>`) are only ever atomically replaced or taken — never mutated
/// in place — so there is no half-updated state to protect: log and keep
/// the scanner alive by reading through the poison (pre-refactor
/// behaviour; turning recovery into an error would take scanning down
/// permanently after any single panic while the lock is held).
fn recover_poisoned<G>(label: &'static str, e: PoisonError<G>) -> G {
    tracing::warn!("cardscan in-process: {label} lock poisoned (recovered): {e}");
    e.into_inner()
}

/// A value that is either unset, failed to load, or live; `install`
/// replaces it atomically (readers holding the old `Arc` are unaffected).
/// A poisoned slot lock is logged and read through (see
/// [`recover_poisoned`]).
pub struct HotSlot<T> {
    inner: RwLock<Option<Result<Arc<T>, String>>>,
}

impl<T> Default for HotSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> HotSlot<T> {
    pub const fn new() -> Self {
        HotSlot {
            inner: RwLock::new(None),
        }
    }
    /// `None` until a load was attempted; then the live value or its error.
    pub fn get(&self) -> Option<Result<Arc<T>, String>> {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|e| recover_poisoned("engine slot", e));
        guard.clone()
    }
    pub fn live(&self) -> Option<Arc<T>> {
        self.get().and_then(Result::ok)
    }
    /// Swap in a new value; returns the previous live one.
    pub fn install(&self, v: T) -> Option<Arc<T>> {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|e| recover_poisoned("engine slot", e));
        guard.replace(Ok(Arc::new(v))).and_then(Result::ok)
    }
    /// Drop the live value (idle unload); returns it. An error stays.
    pub fn take_live(&self) -> Option<Arc<T>> {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|e| recover_poisoned("engine slot", e));
        if matches!(guard.as_ref(), Some(Ok(_))) {
            guard.take().and_then(Result::ok)
        } else {
            None
        }
    }
    /// Forget a cached load error so the next `init_with` retries; a live
    /// value (or an empty slot) is left untouched. Returns whether an error
    /// was dropped.
    pub fn clear_err(&self) -> bool {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|e| recover_poisoned("engine slot", e));
        if matches!(guard.as_ref(), Some(Err(_))) {
            *guard = None;
            true
        } else {
            false
        }
    }
    /// First-load result (only when nothing was attempted yet).
    pub fn init_with(&self, f: impl FnOnce() -> Result<T, String>) -> Result<Arc<T>, String> {
        if let Some(r) = self.get() {
            return r;
        }
        let r = f().map(Arc::new);
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|e| recover_poisoned("engine slot", e));
        if let Some(existing) = guard.as_ref() {
            return existing.clone();
        }
        *guard = Some(r.clone());
        r
    }
}

/// Run `f` with the load-serialising lock held. The lock guards only `()`,
/// so poisoning is logged and recovered through (see [`recover_poisoned`]).
fn with_load<T>(label: &'static str, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let guard: MutexGuard<'static, ()> = LOAD.lock().unwrap_or_else(|e| recover_poisoned(label, e));
    let out = f();
    drop(guard);
    out
}

impl Engine {
    /// Engine over the given (already loaded) indexes and the shared
    /// recogniser.
    pub fn from_parts(oracle: Oracle, printings: Printings) -> Result<Engine, String> {
        let rec = rec::engine()?;
        Ok(Engine {
            oracle,
            printings,
            rec,
            history: Mutex::new(scene::History::default()),
            scan: Mutex::new(scene::IdentityCache::default()),
        })
    }
}

/// `load_oracle()` + `load_printings()` over one data dir.
pub fn load_indexes(dir: &std::path::Path) -> Result<(Oracle, Printings), String> {
    let mut oracle = Oracle::load(dir)?;
    let printings = Printings::load(dir, &mut oracle)?;
    Ok((oracle, printings))
}

/// The live engine, loading it lazily on first call. A poisoned load lock
/// is logged and recovered through (see [`recover_poisoned`]).
///
/// # Errors
///
/// Whatever index/recogniser loading reports; the failure is cached, so
/// later calls report it without retrying.
pub fn engine() -> Result<Arc<Engine>, String> {
    touch_use();
    if let Some(r) = ENGINE.get() {
        return r;
    }
    let r = with_load("engine load", || ENGINE.init_with(engine_from_disk));
    if r.is_ok() {
        spawn_janitor();
    }
    r
}

/// The one true engine construction: index loads, recogniser warm-up and
/// the load-attribution log.
fn engine_from_disk() -> Result<Engine, String> {
    let t0 = Instant::now();
    let rss0 = rss_mb();
    let dir = scan_ocr::data_dir().ok_or("SCRYBOX_CARDSCAN_DATA unset")?;
    let mut oracle = Oracle::load(&dir)?;
    let rss_oracle = rss_mb();
    let printings = Printings::load(&dir, &mut oracle)?;
    let rss_print = rss_mb();
    let rec = rec::engine()?;
    // `init_ocr` warm-up: pay graph setup before scan one.
    if let Err(e) = rec.recognize(&[scan_ocr::pil::Rgb {
        w: 512,
        h: 64,
        px: vec![255; 512 * 64 * 3],
    }]) {
        tracing::debug!("cardscan warm-up recogniser error: {e}");
    }
    let rss_rec = rss_mb();
    tracing::info!(
        "cardscan in-process: {} oracle titles, {} printings in {:.1}s (rss MB: start {rss0}, +oracle {}, +printings {}, +ocr {})",
        oracle.norm_list.len(),
        printings.len(),
        t0.elapsed().as_secs_f64(),
        rss_oracle - rss0,
        rss_print - rss_oracle,
        rss_rec - rss_print,
    );
    Engine::from_parts(oracle, printings)
}

/// Resident set in MB (/proc/self/statm), for the load attribution log.
fn rss_mb() -> i64 {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| {
            s.split_whitespace()
                .nth(1)
                .and_then(|v| v.parse::<i64>().ok())
        })
        .map_or(0, |pages| pages * 4096 / (1 << 20))
}

// ---------------------------------------------------------------------------
// Idle unload (TOTORO mem). The loaded engine (oracle titles, printing
// resolver tables, ORT recogniser) is ~230 MB resident for a feature used in
// bursts. After `CARDSCAN_IDLE_SECS` (default 900 = 15 min; 0 = never) with
// no cardscan request, a janitor drops the engine + recogniser and trims the
// heap; the next request reloads the same files (~2 s, the existing lazy
// first-load path, which the status probe already waits out). Mirrors
// cvscan's CV_SCAN_IDLE_SECS janitor for the scan-match catalog.
// ---------------------------------------------------------------------------

static LAST_USE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn touch_use() {
    LAST_USE_MS.store(
        crate::util::now_ms_u64(),
        std::sync::atomic::Ordering::Relaxed,
    );
}

fn idle_ttl_ms() -> u64 {
    match std::env::var("CARDSCAN_IDLE_SECS") {
        Ok(v) if !v.trim().is_empty() => {
            v.trim().parse::<u64>().unwrap_or(900).saturating_mul(1000)
        }
        _ => 900_000,
    }
}

/// Whether the engine is resident — one of the two states the idle decision
/// branches on (enum over bool).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EngineLoaded {
    Yes,
    No,
}

/// Which engines [`unload_if_idle`] may drop.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UnloadPolicy {
    /// Only when the idle TTL has passed.
    IfIdle,
    /// Regardless of activity (manual eviction / tests).
    Force,
}

/// One janitor decision: unload when loaded, enabled and idle past the TTL.
pub fn idle_due(now_ms: u64, last_ms: u64, ttl_ms: u64, loaded: EngineLoaded) -> bool {
    matches!(loaded, EngineLoaded::Yes) && ttl_ms > 0 && now_ms.saturating_sub(last_ms) >= ttl_ms
}

/// Drop the live engine + recogniser per `policy` (or always on
/// [`UnloadPolicy::Force`]). Returns true when something was unloaded.
/// Serialised with loads and nightly installs.
pub fn unload_if_idle(policy: UnloadPolicy) -> bool {
    let guard: MutexGuard<'static, ()> = LOAD
        .lock()
        .unwrap_or_else(|e| recover_poisoned("engine unload", e));
    let now = crate::util::now_ms_u64();
    let last = LAST_USE_MS.load(std::sync::atomic::Ordering::Relaxed);
    let loaded = if ENGINE.live().is_some() {
        EngineLoaded::Yes
    } else {
        EngineLoaded::No
    };
    let forced = matches!(policy, UnloadPolicy::Force);
    let mut dropped = false;
    if forced || idle_due(now, last, idle_ttl_ms(), loaded) {
        dropped = ENGINE.take_live().is_some();
        let rec_dropped = rec::unload();
        if dropped || rec_dropped {
            crate::collection::trim_heap();
            tracing::info!(
                "cardscan in-process: engine unloaded after idle (reloads on next scan)"
            );
        }
        dropped = dropped || rec_dropped;
    }
    drop(guard);
    dropped
}

fn spawn_janitor() {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if idle_ttl_ms() == 0 || STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let tick = Duration::from_millis((idle_ttl_ms() / 15).clamp(1_000, 60_000));
    let spawned = std::thread::Builder::new()
        .name("cardscan-idle".into())
        .spawn(move || loop {
            std::thread::sleep(tick);
            unload_if_idle(UnloadPolicy::IfIdle);
        });
    if let Err(e) = spawned {
        tracing::warn!("cardscan idle janitor did not start: {e}");
    }
}

/// The engine if it is loaded (no lazy load).
pub fn loaded_engine() -> Option<Arc<Engine>> {
    ENGINE.live()
}

/// Hot-swap a new engine in (nightly refresh). Clears an earlier load
/// failure too (auto-recovery once good indexes land).
pub fn install_engine(e: Engine) {
    if let Err(msg) = with_load("engine install", || {
        ENGINE.install(e);
        Ok(())
    }) {
        tracing::error!("cardscan in-process: engine not installed: {msg}");
    }
}

/// Load the indexes + model in the background at boot (the sidecar loads
/// them before serving), so scan one does not pay ~3 s of JSON parsing.
pub fn spawn_warm() {
    // One warm-up thread at a time; re-armed when it finishes so a status
    // probe after an idle unload can trigger the reload again.
    static WARMING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if http_mode()
        || scan_ocr::data_dir().is_none()
        || WARMING.swap(true, std::sync::atomic::Ordering::SeqCst)
    {
        return;
    }
    std::thread::spawn(|| {
        if let Err(e) = engine() {
            tracing::warn!("cardscan in-process engine unavailable: {e}");
        }
        WARMING.store(false, std::sync::atomic::Ordering::SeqCst);
    });
}

/// Boot hook (main.rs): build missing indexes in the volume, and warm the
/// engine only when `SCRYBOX_CARDSCAN_WARM=1` (owner ruling: heavy assets load
/// lazily; the first scan or status probe triggers the load). Default stays
/// lazy: warm costs ~230 MB idle RSS for a feature used occasionally, and the
/// load is ~2-4 s (≤ 9 s under CPU contention), which the first status probe
/// now absorbs (see `handle`, cutfix BUG-2) — so lazy never shows "offline".
pub fn boot() {
    if http_mode() {
        return;
    }
    let Some(dir) = scan_ocr::data_dir() else {
        return;
    };
    let warm = std::env::var("SCRYBOX_CARDSCAN_WARM").is_ok_and(|v| v == "1");
    tokio::spawn(async move {
        jobs::ensure_indexes(dir).await;
        // #217: a status probe or scan during the first-boot build may have
        // cached "index missing"; drop that error once, now that the build
        // finished, so the next probe reloads. Taken under LOAD so an
        // in-flight load stores its result first. Persistent corruption
        // still caches after this single retry.
        // spawn_blocking: LOAD is a sync mutex an in-flight load holds for
        // seconds; never wait on it from a runtime worker.
        let reset = tokio::task::spawn_blocking(|| {
            with_load("engine error reset", || Ok(ENGINE.clear_err()))
        })
        .await;
        if matches!(reset, Ok(Ok(true))) {
            tracing::info!("cardscan in-process: cleared engine error cached during index build");
        }
        // TOTORO nightly: daily cardscan + client-scan index refresh.
        nightly::spawn_scheduler();
        if warm {
            spawn_warm();
        }
    });
}

impl Engine {
    fn ctx<'a>(
        &'a self,
        rec: scene::Recognize<'a>,
        call: scene::RecCall<'a>,
        cancel: &'a cancel::CancelFlag,
    ) -> scene::Ctx<'a> {
        scene::Ctx {
            cancel,
            oracle: &self.oracle,
            printings: &self.printings,
            rec,
            rec_call: call,
            history: &self.history,
        }
    }
}

fn header<'a>(headers: &'a [(String, String)], k: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(k))
        .map(|(_, v)| v.as_str())
}

/// The requester went away (#178): nobody reads this answer; it only ends
/// the blocking job early. 499 = nginx's "client closed request".
fn cancelled() -> (u16, Value) {
    (499, json!({"ok": false, "error": cancel::CANCELLED}))
}

fn busy() -> (u16, Value) {
    (
        429,
        json!({"ok": false, "retry": true, "error": "scanner busy"}),
    )
}

fn with_request_ms(mut m: Map<String, Value>, t0: Instant) -> Value {
    m.insert(
        "request_ms".into(),
        json!((t0.elapsed().as_secs_f64() * 1000.0) as i64),
    );
    Value::Object(m)
}

fn err_map(prefix: &str, e: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("ok".into(), json!(false));
    m.insert("error".into(), json!(format!("{prefix}: {e}")));
    m
}

/// Sanitise a scan header: alphanumerics plus `keep`, capped at `max`
/// characters; empty (or absent) yields the empty string.
fn clean_header(headers: &[(String, String)], name: &str, keep: &str, max: usize) -> String {
    header(headers, name)
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_alphanumeric() || keep.contains(*c))
        .take(max)
        .collect()
}

/// GET `/api/health`: trigger the lazy load and probe it. `Ok(())` = the
/// engine settled, continue routing; `Err(answer)` = respond with this
/// (`Some`) or the proxy's 503 arm (`None`).
///
/// cutfix BUG-2: the sidecar loaded its models before it listened, so
/// its health probe never saw a half-loaded engine, and `FastScanner`
/// then read one status probe on mount (since #216 it re-probes with
/// backoff and only pauses server fallback). With the
/// lazy load (default: ~230 MB stays unallocated until someone scans)
/// the probe itself triggers the load and waits for it (~2-4 s
/// measured; bounded by `STATUS_LOAD_WAIT`) instead of answering a 503
/// placeholder that rendered "Fast scan service is offline".
fn health_probe() -> Result<(), Option<(u16, Value)>> {
    if ENGINE.get().is_none() {
        spawn_warm();
        let deadline = Instant::now() + STATUS_LOAD_WAIT;
        while ENGINE.get().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    match ENGINE.get() {
        None => Err(Some((
            503,
            json!({"ok": false, "ocr_backend": "loading", "physical_printings": 0}),
        ))),
        Some(Err(_)) => Err(None),
        Some(Ok(_)) => Ok(()),
    }
}

fn route_get(path: &str, eng: &Engine) -> (u16, Value) {
    match path {
        "/api/health" => (
            200,
            json!({"ok": true, "ocr_backend": scene::OCR_BACKEND, "physical_printings": eng.printings.len()}),
        ),
        _ => (404, json!({"error": "not found"})),
    }
}

fn route_detect(
    eng: &Engine,
    body: &[u8],
    t0: Instant,
    cancel: &cancel::CancelFlag,
) -> (u16, Value) {
    if cancel.is_cancelled() {
        return cancelled();
    }
    let Ok(_g) = eng.scan.try_lock() else {
        return busy();
    };
    let m = if body.is_empty() {
        let mut m = Map::new();
        m.insert("ok".into(), json!(false));
        m.insert("error".into(), json!("empty scene upload"));
        m
    } else {
        match scene::detect_uploaded_scene(body, false) {
            Ok(d) => scene::detection_json(&d),
            Err(e) => err_map("invalid scene image", &e),
        }
    };
    (200, with_request_ms(m, t0))
}

/// One POST's inputs for the scan routes (params struct for SB010).
#[derive(Clone, Copy)]
struct ScanReq<'a> {
    headers: &'a [(String, String)],
    body: &'a [u8],
    t0: Instant,
    cancel: &'a cancel::CancelFlag,
}

fn route_scan_frame(eng: &Engine, ctx: &scene::Ctx<'_>, req: &ScanReq<'_>) -> (u16, Value) {
    let ScanReq {
        headers,
        body,
        t0,
        cancel,
    } = *req;
    let mut guard = match cancel::lock_until(&eng.scan, Duration::from_secs(3), cancel) {
        Ok(g) => g,
        Err(cancel::LockWait::Busy) => return busy(),
        Err(cancel::LockWait::Cancelled) => return cancelled(),
    };
    let session: String = clean_header(headers, "x-scan-session", "_-", 60);
    let session = (!session.is_empty()).then_some(session);
    let m = match scene::scan_frame(ctx, &mut guard, body, session) {
        Ok(m) => m,
        Err(e) if e == cancel::CANCELLED => return cancelled(),
        Err(e) => err_map("invalid frame", &e),
    };
    drop(guard);
    let mut v = with_request_ms(m, t0);
    let client = clean_header(headers, "x-scan-client", "_ .:=,/-", 120);
    if !client.is_empty() {
        v["client"] = json!(client);
    }
    (200, v)
}

fn route_scan_scene(eng: &Engine, ctx: &scene::Ctx<'_>, req: &ScanReq<'_>) -> (u16, Value) {
    let ScanReq {
        headers,
        body,
        t0,
        cancel,
    } = *req;
    if header(headers, "x-scene-protocol") != Some("3") {
        return (
            409,
            json!({"ok": false, "error": "outdated scanner tab; reload this page"}),
        );
    }
    if cancel.is_cancelled() {
        return cancelled();
    }
    let Ok(_g) = eng.scan.try_lock() else {
        return busy();
    };
    let text = String::from_utf8_lossy(body);
    let payload: Result<Value, String> = if text.is_empty() {
        Ok(json!({}))
    } else {
        serde_json::from_str(&text).map_err(|e| e.to_string())
    };
    let m = match payload.and_then(|p| scene::scan_scene_batch(ctx, &p)) {
        Ok(m) => m,
        Err(e) if e == cancel::CANCELLED => return cancelled(),
        Err(e) => err_map("invalid scene batch", &e),
    };
    (200, with_request_ms(m, t0))
}

/// One sidecar request → (status, JSON). `None` = engine unavailable (the
/// proxy maps it to its 503 "Scanner service is not running" arm).
pub fn handle(
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> Option<(u16, Value)> {
    handle_cancellable(method, path, headers, body, &cancel::CancelFlag::never())
}

/// [`handle`] that gives up once `cancel` is raised (#178): while queued
/// for the scan lock and before every OCR call. The scan-lock guard is
/// RAII, so a cancelled request never keeps the lock.
pub fn handle_cancellable(
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: &[u8],
    cancel: &cancel::CancelFlag,
) -> Option<(u16, Value)> {
    if http_mode() {
        return None;
    }
    touch_use();
    if method == "GET" && path == "/api/health" {
        if let Err(answer) = health_probe() {
            return answer;
        }
    }
    let eng = engine().ok()?;
    let gate = || cancel.checkpoint();
    let rec_fn = |s: &[scan_ocr::pil::Rgb]| eng.rec.recognize_checked(s, &gate);
    let call_fn = |s: &scan_ocr::pil::Rgb| eng.rec.recognize_call_checked(s, &gate);
    let ctx = eng.ctx(&rec_fn, &call_fn, cancel);
    if method == "GET" {
        return Some(route_get(path, &eng));
    }
    if body.len() > 25 * 1024 * 1024 {
        return Some((413, json!({"ok": false, "error": "image exceeds 25 MB"})));
    }
    let t0 = Instant::now();
    let req = ScanReq {
        headers,
        body,
        t0,
        cancel,
    };
    Some(match path {
        "/api/scene-complete" => (200, json!({"ok": true})),
        "/api/detect-cards" => route_detect(&eng, body, t0, cancel),
        "/api/scan-frame" => route_scan_frame(&eng, &ctx, &req),
        "/api/scan-scene" => route_scan_scene(&eng, &ctx, &req),
        _ => (404, json!({"error": "not found"})),
    })
}

#[cfg(test)]
mod idle_tests {
    use super::{idle_due, EngineLoaded};

    #[test]
    fn idle_unload_decision() {
        let ttl = 900_000;
        let (yes, no) = (EngineLoaded::Yes, EngineLoaded::No);
        assert!(
            !idle_due(1_000_000, 500_000, ttl, yes),
            "used 500 s ago: keep"
        );
        assert!(
            idle_due(1_400_000, 500_000, ttl, yes),
            "idle exactly the TTL: unload"
        );
        assert!(
            !idle_due(9_000_000, 0, ttl, no),
            "nothing loaded: nothing to do"
        );
        assert!(
            !idle_due(9_000_000, 0, 0, yes),
            "CARDSCAN_IDLE_SECS=0 disables"
        );
        assert!(!idle_due(0, 5, ttl, yes), "clock skew never underflows");
    }
}

#[cfg(test)]
mod slot_tests {
    use super::HotSlot;

    #[test]
    fn cached_load_error_clears_and_next_load_retries() {
        // #217: a load before the boot index build caches Err; after the
        // build the error is cleared once and the next load succeeds.
        let slot: HotSlot<String> = HotSlot::new();
        assert!(slot
            .init_with(|| Err("oracle_titles.json missing".into()))
            .is_err());
        assert!(
            slot.init_with(|| Ok("v1".into())).is_err(),
            "error is cached"
        );
        assert!(slot.clear_err());
        assert!(slot.get().is_none());
        let live = slot.init_with(|| Ok("v1".into()));
        assert_eq!(live.as_deref().map(String::as_str), Ok("v1"));
        // A live engine (or an empty slot) is never dropped.
        assert!(!slot.clear_err());
        assert_eq!(slot.live().as_deref().map(String::as_str), Some("v1"));
        assert!(!HotSlot::<String>::new().clear_err());
    }
}
