use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
};
use tokio::sync::{OnceCell, Semaphore};

use axum::{
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::Response,
};
use bytes::Bytes;
use rusqlite::{Connection, Row};
use serde_json::{json, Map, Value};

use crate::poison::LockExt;
use crate::{
    auth, collq,
    collection::{
        body_etag, etag_matches, gzip_bytes, parse_array_col, sqlite_value, truthy,
        wants_encoding,
    },
    db::DbPool,
    ip_limit,
    name_index::{self, NameIndex, OwnedCache, Txn},
    sidecar, AppState,
};
use crate::util::{json_error, now_ms};

use super::lang::*;
use super::plan::*;
use super::sql::*;
use super::live::*;
use super::prices::*;
use super::handler::*;
use super::*;
// ---------------------------------------------------------------------------
// Cache
// ---------------------------------------------------------------------------

/// The q-leg's X-Catalog-* surface (route lines 142–165 of
/// backend/src/routes/collection.js), frozen at build time.
pub(crate) struct CatalogMeta {
    /// X-Total-Count when include_total; None omits the header.
    pub(super) total: Option<String>,
    pub(super) complete: bool,
    pub(super) upstream_total: Option<String>,
    pub(super) status: &'static str,
    pub(super) snapshot: String,
}

pub struct SearchEntry {
    pub(super) rev: i64,
    pub(super) raw: Bytes,
    pub(super) gz: Bytes,
    pub(super) etag: String,
    /// Walked entries carry the broad query's total (X-Total-Count) and the
    /// Node source label; cache-path entries are (None, "cache").
    pub(super) total: Option<u64>,
    pub(super) source: &'static str,
    /// False on the collection field-filter leg: Node's route sets NEITHER
    /// X-Source NOR Access-Control-Expose-Headers there (runSearch leaves
    /// meta.source unset and meta.total null), so the response carries only
    /// the Express-default ETag + Content-Type.
    pub(super) x_source: bool,
    /// Set only on the collection-scope q leg (collq.rs): switches the
    /// response to the resolveCollectionQuery header contract.
    pub(super) catalog: Option<CatalogMeta>,
    /// Cache-path entries built while some rows were >3 days old carry their
    /// identifier rows so EVERY request served from the entry (hit or miss)
    /// re-fires the background refresh, matching Node's per-request stale
    /// filter while the fetch has not yet landed (queryLocal, scryfallApi.js).
    pub(super) stale: Arc<Vec<Value>>,
}

/// Single-flight slot, same shape as the collection/stats caches: every
/// concurrent miss on one key shares a single build (and sidecar walk).
/// Without it, the every-2s write-mix invalidation stampede re-runs the
/// query — and re-pages the ~30 ms/page sidecar — once per in-flight request
/// on the same key (iter-7 realistic p99 sat at ~1 s because of this).
/// `Ok(Some(entry))` = serve; `Ok(None)` = Node owns this leg, every waiter
/// proxies; `Err` = 500.
pub(super) type ComputeSlot = OnceCell<Result<Option<Arc<SearchEntry>>, String>>;

#[derive(Default)]
pub(super) struct Inner {
    pub(super) entries: HashMap<String, Arc<SearchEntry>>,
    pub(super) inflight: HashMap<String, Arc<ComputeSlot>>,
    /// LRU clock per key + the per-key stored-bytes estimate; eviction
    /// (byte budget, Gate D iter-22) picks victims from these.
    pub(super) seen: HashMap<String, u64>,
    pub(super) bytes: HashMap<String, u64>,
    pub(super) total_bytes: u64,
    /// Highest revision any entry was stored at — entries from older
    /// generations are dead weight (`get` filters by exact rev) and get
    /// pruned on the next insert, mirroring the collection cache.
    pub(super) max_rev: i64,
}

/// Default byte budget for the serialized search bodies. The count cap
/// alone (>64 → clear) never bounded BYTES: an entry is raw+gz body plus
/// stale identifier rows, and the realistic bench (64 varied queries)
/// ratcheted the process VmHWM +694 MB through this one cache
/// (lane-B iter-22 per-leg attribution). Default 128 MiB at iter-22;
/// memory queue item 7 (MEMORY.md #10) lowers it to 32 MiB — 32 MiB holds
/// the realistic 64-query varied working set gz-dominant shapes with
/// room, while capping the worst case at a quarter of the old budget.
/// Env-tunable like the DB pools.
pub(super) const SEARCH_STORE_MAX_BYTES_DEFAULT: u64 = 32 << 20; // 32 MiB
/// Heap estimate per stale identifier row (small objects; errs generous).
pub(super) const STALE_ROW_BYTES: u64 = 1024;

pub(super) fn search_store_max_bytes() -> u64 {
    std::env::var("SCRYBOX_SEARCH_CACHE_MAX_MB").ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .map(|mb| mb << 20)
        .unwrap_or(SEARCH_STORE_MAX_BYTES_DEFAULT)
}

/// Serialized native search responses keyed by (params, revision). Bounded
/// by BOTH the 64-entry count cap and a global byte budget (LRU eviction,
/// same shape as the collection cache — the old "bounded the same way"
/// comment promised more than the code delivered).
pub struct SearchCache {
    pub(super) inner: Mutex<Inner>,
    /// Number of full bodies actually computed (single-flight test + ops).
    pub(super) computes: AtomicU64,
    pub(super) clock: AtomicU64,
    pub(super) max_bytes: AtomicU64,
    /// Freed bytes (pruned/evicted) in one `insert` before the trim timer is
    /// asked to return heap to the OS — same shape as the collection cache's
    /// `trim_dirty` (Gate D iter-24: the search legs were the only big
    /// churning caches without a trim path; iter-22 held RSS ~312 MB above
    /// the retained store after the search_db leg).
    pub(super) trim_dirty_bytes: AtomicU64,
    pub(super) trim_dirty: AtomicBool,
    /// Gate D iter-25: cold-recompute budget, twin of the collection
    /// cache's `builds` (iter 15). Single-flight coalesces ONE compute per
    /// key, but N distinct cold keys (boot warm, rev-bump fan-out, varied
    /// realistic mix) each spawned an unbounded blocking build. The permit
    /// is acquired INSIDE the OnceCell init, around the heavy leg only —
    /// same-key waiters never consume one, and the sidecar-walk leg
    /// (network-bound) stays ungated so walks never queue behind CPU.
    pub(super) builds: Arc<Semaphore>,
}

/// Concurrent cold search computes allowed across all search legs
/// (database build, collection-owned, collq). Matches the collection
/// cache's build budget.
pub(super) const BUILD_BUDGET: usize = 2;

impl Default for SearchCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SearchCache {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            computes: AtomicU64::new(0),
            clock: AtomicU64::new(0),
            max_bytes: AtomicU64::new(search_store_max_bytes()),
            trim_dirty_bytes: AtomicU64::new(crate::collection::TRIM_DIRTY_BYTES),
            trim_dirty: AtomicBool::new(false),
            builds: Arc::new(Semaphore::new(BUILD_BUDGET)),
        }
    }
    pub(super) fn get(&self, key: &str, rev: i64) -> Option<Arc<SearchEntry>> {
        let mut e = self.inner.guard();
        let hit = e.entries.get(key).filter(|x| x.rev == rev).cloned();
        if hit.is_some() {
            // Serve = most-recently-used; byte-budget eviction picks its
            // victim from this clock.
            let seen = self.clock.fetch_add(1, Ordering::Relaxed);
            e.seen.insert(key.to_string(), seen);
        }
        hit
    }
    pub(super) fn insert(&self, key: String, entry: SearchEntry) -> Arc<SearchEntry> {
        let entry = Arc::new(entry);
        let bytes = entry.raw.len() as u64
            + entry.gz.len() as u64
            + entry.stale.len() as u64 * STALE_ROW_BYTES;
        let seen = self.clock.fetch_add(1, Ordering::Relaxed);
        let mut freed: u64 = 0;
        {
            let mut e = self.inner.guard();
            if e.entries.len() > 64 {
                freed += e.total_bytes;
                e.entries.clear();
                e.seen.clear();
                e.bytes.clear();
                e.total_bytes = 0;
            }
            // Superseded-generation entries are never served (get filters by
            // exact rev) — drop their bodies instead of counting them.
            if entry.rev > e.max_rev {
                e.max_rev = entry.rev;
            }
            e.total_bytes += bytes;
            e.bytes.insert(key.clone(), bytes);
            e.seen.insert(key.clone(), seen);
            e.entries.insert(key.clone(), entry.clone());
            if e.entries.len() > 1 {
                let live = e.max_rev;
                let dead: Vec<String> = e.entries.iter()
                    .filter(|(_, v)| v.rev != live)
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in dead {
                    e.entries.remove(&k);
                    if let Some(b) = e.bytes.remove(&k) {
                        freed += b;
                        e.total_bytes = e.total_bytes.saturating_sub(b);
                    }
                    e.seen.remove(&k);
                }
            }
            // Byte budget: evict least-recently-served until under budget,
            // always keeping the entry just inserted.
            let max = self.max_bytes.load(Ordering::Relaxed);
            while e.total_bytes > max && e.entries.len() > 1 {
                let victim = e.seen.iter()
                    .filter(|(k, _)| e.entries.contains_key(*k) && **k != key)
                    .min_by_key(|(_, s)| **s)
                    .map(|(k, _)| k.clone());
                match victim {
                    Some(k) => {
                        e.entries.remove(&k);
                        if let Some(b) = e.bytes.remove(&k) {
                            freed += b;
                            e.total_bytes = e.total_bytes.saturating_sub(b);
                        }
                        e.seen.remove(&k);
                    }
                    None => break,
                }
            }
        }
        // Big drops (generation prune, budget eviction, count-cap clear)
        // leave multi-MB blocks free in glibc's arenas; arm the deferred
        // malloc_trim so the timer — never a serving thread — hands them
        // back. Small churn is left for the allocator to reuse.
        if freed >= self.trim_dirty_bytes.load(Ordering::Relaxed) {
            self.trim_dirty.store(true, Ordering::Relaxed);
        }
        self.computes.fetch_add(1, Ordering::Relaxed);
        entry
    }
    /// The coalescing slot for a key (created on first miss).
    pub(super) fn slot(&self, key: &str) -> Arc<ComputeSlot> {
        self.inner.guard().inflight.entry(key.to_string()).or_default().clone()
    }
    /// Drop a finished slot so the NEXT miss starts a fresh computation.
    pub(super) fn finish(&self, key: &str) {
        self.inner.guard().inflight.remove(key);
    }
    /// Observability for the single-flight test and ops dashboards.
    pub fn computes(&self) -> u64 {
        self.computes.load(Ordering::Relaxed)
    }
    /// Swap off the "big heap drop happened" flag (trim timer → malloc_trim).
    pub(super) fn take_trim(&self) -> bool {
        self.trim_dirty.swap(false, Ordering::Relaxed)
    }
    /// One compute slot (Gate D iter-25). Held INSIDE the OnceCell init,
    /// around the heavy leg — waiters on the same key never take one.
    pub async fn build_permit(&self) -> tokio::sync::OwnedSemaphorePermit {
        // acquire() only fails on close(), which never happens here.
        // INFALLIBLE: the builds semaphore is never closed, so acquire cannot fail
        Arc::clone(&self.builds).acquire_owned().await.expect("build semaphore")
    }
    /// Observability + budget guard tests.
    pub fn build_permits_available(&self) -> usize {
        self.builds.available_permits()
    }
}

/// The inflight half of the single-flight (see [`crate::flight`]): the
/// explicit finish only ran on the linear path; the paired
/// [`crate::flight::SlotGuard`] reclaims the (revision-stamped) slot key on
/// the panic path too.
impl crate::flight::FlightCache for SearchCache {
    type Slot = ComputeSlot;
    fn flight_slot(&self, key: &str) -> Arc<Self::Slot> {
        self.slot(key)
    }
    fn flight_remove(&self, key: &str, slot: &Arc<Self::Slot>) {
        // INFALLIBLE: mutex poisoning only follows a panic while held; crashing on it is the deliberate policy
        if self.inner.lock().expect("search cache lock poisoned").inflight.get(key).is_some_and(|c| Arc::ptr_eq(c, slot)) {
            self.finish(key);
        }
    }
    #[cfg(test)]
    fn flight_len(&self, key: &str) -> usize {
        self.inner.lock().unwrap().inflight.contains_key(key) as usize
    }
}

/// Heap hygiene for the search legs (Gate D iter-24): the collection cache
/// got its deferred `malloc_trim` on the refresher tick in iter 15; the
/// search caches (iter-22 byte budget + rev pruning) churn the same
/// multi-MB bodies with no trim path, and iter-22 measured ~180 MB of freed
/// heap retained above the live store after the search_db leg. This timer
/// consumes the same arm-flag shape: `insert` arms it on a big drop, the
/// tick (never a serving thread) trims. 2 s cadence — a full trim costs
/// well under a ms at these heap sizes, and the flag gates it when idle.
pub fn spawn_trim_timer(state: &AppState) {
    let cache = Arc::clone(&state.search_cache);
    crate::collection::tune_allocator(); // idempotent; owns("collection") may not run
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if cache.take_trim() {
                crate::collection::trim_heap();
            }
        }
    });
}
