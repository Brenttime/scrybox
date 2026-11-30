use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
};
use tokio::sync::{OnceCell, Semaphore};

use bytes::Bytes;
use serde_json::Value;

use crate::poison::LockExt;
use crate::AppState;

// ---------------------------------------------------------------------------
// Cache
// ---------------------------------------------------------------------------

/// The q-leg's X-Catalog-* surface (route lines 142–165 of
/// backend/src/routes/collection.js), frozen at build time.
pub(crate) struct CatalogMeta {
    /// `X-Total-Count` when `include_total`; None omits the header.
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
    /// the Express default `ETag` + `Content-Type`.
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
/// ratcheted the process `VmHWM` +694 MB through this one cache
/// (lane-B iter-22 per-leg attribution). Default 128 MiB at iter-22;
/// memory queue item 7 (MEMORY.md #10) lowers it to 32 MiB — 32 MiB holds
/// the realistic 64-query varied working set gz-dominant shapes with
/// room, while capping the worst case at a quarter of the old budget.
/// Env-tunable like the DB pools.
pub(super) const SEARCH_STORE_MAX_BYTES_DEFAULT: u64 = 32 << 20; // 32 MiB
/// Heap estimate per stale identifier row (small objects; errs generous).
pub(super) const STALE_ROW_BYTES: u64 = 1024;
/// Count cap: more entries than this and the store is wholesale obsolete
/// (>64 → clear). The byte budget is the normal binding bound; this only
/// fires on pathological key churn.
const COUNT_CAP_ENTRIES: usize = 64;

pub(super) fn search_store_max_bytes() -> u64 {
    std::env::var("SCRYBOX_SEARCH_CACHE_MAX_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .map_or(SEARCH_STORE_MAX_BYTES_DEFAULT, |mb| mb << 20)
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
    /// the retained store after the `search_db` leg).
    pub(super) trim_dirty_bytes: AtomicU64,
    pub(super) trim_dirty: AtomicBool,
    /// Gate D iter-25: cold-recompute budget, twin of the collection
    /// cache's `builds` (iter 15). Single-flight coalesces ONE compute per
    /// key, but N distinct cold keys (boot warm, rev-bump fan-out, varied
    /// realistic mix) each spawned an unbounded blocking build. The permit
    /// is acquired INSIDE the `OnceCell` init, around the heavy leg only —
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
            freed += e.clear_if_over_cap();
            if entry.rev > e.max_rev {
                e.max_rev = entry.rev;
            }
            e.total_bytes += bytes;
            e.bytes.insert(key.clone(), bytes);
            e.seen.insert(key.clone(), seen);
            // The new entry joins the map BEFORE the prune passes (they must
            // see it); `key` itself moves into the map so callers pay two
            // clones plus the kept-name copy instead of three clones.
            let keep = key.clone();
            e.entries.insert(key, Arc::clone(&entry));
            if e.entries.len() > 1 {
                freed += e.prune_dead_generations();
            }
            // Byte budget: evict least-recently-served until under budget,
            // always keeping the entry just inserted.
            let max = self.max_bytes.load(Ordering::Relaxed);
            freed += e.evict_to_byte_budget(&keep, max);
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
}

impl Inner {
    /// Count cap: past this many entries the store is treated as wholesale
    /// obsolete (pathological key churn) — clear every map and report the
    /// bytes freed.
    fn clear_if_over_cap(&mut self) -> u64 {
        if self.entries.len() <= COUNT_CAP_ENTRIES {
            return 0;
        }
        let freed = self.total_bytes;
        self.entries.clear();
        self.seen.clear();
        self.bytes.clear();
        self.total_bytes = 0;
        freed
    }

    /// Superseded-generation entries are never served (`get` filters by
    /// exact rev) — drop their bodies instead of counting them; reports the
    /// bytes freed.
    fn prune_dead_generations(&mut self) -> u64 {
        let live = self.max_rev;
        let dead: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, v)| v.rev != live)
            .map(|(k, _)| k.clone())
            .collect();
        dead.iter().map(|k| self.evict_key(k)).sum()
    }

    /// Byte budget: evict least-recently-served until under budget, always
    /// keeping `keep` (the entry just inserted). Reports the bytes freed.
    fn evict_to_byte_budget(&mut self, keep: &str, max: u64) -> u64 {
        let mut freed = 0;
        while self.total_bytes > max && self.entries.len() > 1 {
            let victim = self
                .seen
                .iter()
                .filter(|(k, _)| self.entries.contains_key(*k) && **k != keep)
                .min_by_key(|(_, s)| **s)
                .map(|(k, _)| k.clone());
            match victim {
                Some(k) => freed += self.evict_key(&k),
                None => break,
            }
        }
        freed
    }

    /// Remove one key from all three maps, un-counting its stored bytes and
    /// returning them.
    fn evict_key(&mut self, k: &str) -> u64 {
        self.entries.remove(k);
        let freed = match self.bytes.remove(k) {
            Some(b) => {
                self.total_bytes = self.total_bytes.saturating_sub(b);
                b
            }
            None => 0,
        };
        self.seen.remove(k);
        freed
    }
}

impl SearchCache {
    /// The coalescing slot for a key (created on first miss).
    pub(super) fn slot(&self, key: &str) -> Arc<ComputeSlot> {
        let mut e = self.inner.guard();
        Arc::clone(e.inflight.entry(key.to_string()).or_default())
    }
    /// Drop a finished slot so the NEXT miss starts a fresh computation.
    pub(super) fn finish(&self, key: &str) {
        self.inner.guard().inflight.remove(key);
    }
    /// Observability for the single-flight test and ops dashboards.
    pub fn computes(&self) -> u64 {
        self.computes.load(Ordering::Relaxed)
    }
    /// Swap off the "big heap drop happened" flag (trim timer → `malloc_trim`).
    pub(super) fn take_trim(&self) -> bool {
        self.trim_dirty.swap(false, Ordering::Relaxed)
    }
    /// One compute slot (Gate D iter-25). Held INSIDE the `OnceCell` init,
    /// around the heavy leg — waiters on the same key never take one.
    pub async fn build_permit(&self) -> tokio::sync::OwnedSemaphorePermit {
        // acquire() only fails on close(), which never happens here.
        // INFALLIBLE: the builds semaphore is never closed, so acquire cannot fail
        Arc::clone(&self.builds)
            .acquire_owned()
            .await
            .expect("build semaphore")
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
        if self
            .inner
            .lock()
            .expect("search cache lock poisoned")
            .inflight
            .get(key)
            .is_some_and(|c| Arc::ptr_eq(c, slot))
        {
            self.finish(key);
        }
    }
    #[cfg(test)]
    fn flight_len(&self, key: &str) -> usize {
        usize::from(self.inner.lock().unwrap().inflight.contains_key(key))
    }
}

/// Heap hygiene for the search legs (Gate D iter-24): the collection cache
/// got its deferred `malloc_trim` on the refresher tick in iter 15; the
/// search caches (iter-22 byte budget + rev pruning) churn the same
/// multi-MB bodies with no trim path, and iter-22 measured ~180 MB of freed
/// heap retained above the live store after the `search_db` leg. This timer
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
