//! The encoded-body store: revision-filtered LRU byte budget, the
//! single-flight coalescing slots (`crate::flight`), the deferred heap-trim
//! arming and the pre-warm cost gate's bookkeeping.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::{OnceCell, Semaphore};

use crate::db::DbPool;
use crate::poison::LockExt;

use super::build::build_body_parallel;
use super::build::build_body_stream;
use super::build::StreamedBody;
use super::etag::body_etag;
use super::etag::gunzip_bytes;
use super::etag::gzip_members;
use super::params::CollectionParams;

/// Background pre-warm (iter 14, owner hint "`collection_full` write-mix
/// rebuild could be incremental/pre-warmed"): poll the revision counter and
/// pre-build the post-bump body for recently-requested shapes, so the first
/// request after an invalidation never rides the ~400 ms full-body compute
/// path. Purely an optimization: the request-path miss build is untouched
/// and the refresher produces the identical body through the same code, so
/// strict parity (BRIEF rule 1) is unaffected.
pub(crate) const REFRESH_TICK: Duration = Duration::from_millis(250);
/// Only shapes requested within this window are pre-built; a shape nobody
/// asks for must not cost background query work (Node does no unrequested
/// work either).
pub(crate) const REFRESH_ACTIVE: Duration = Duration::from_secs(30);
/// Debounce: the revision must be observed stable across two consecutive
/// ticks before the fan-out — keeps in-flight edit+revert write pairs from
/// spawning builds for the intermediate state.
pub(crate) const REFRESH_DEBOUNCE_TICKS: u8 = 2;
/// After a failed pre-build, back off per key instead of retrying every tick.
const REFRESH_COOLDOWN: Duration = Duration::from_secs(5);
/// Soft cap on the recently-requested-shape map (params variety × users).
const RECENT_MAX: usize = 256;

/// Byte budget for stored bodies (raw + lazy gz). The 64-shape cap alone is
/// not a memory bound: six ~27 MB full-collection shapes plus allocator-
/// retained freed blocks ratcheted RSS to ~3 GB over a realistic run
/// (iter-15). Above this budget `put` LRU-evicts (least-recently-served
/// first) until the stored bytes fit.
///
/// Gate D iter-22: the 1 GiB default was chosen to stop the 3 GB runaway,
/// not as a target — per-leg bench attribution showed this budget alone
/// (+379 MB `VmHWM` on `collection_full_varied`) overshoots the idle-66/
/// peak-110 Gate D envelope. Default 256 MiB at iter-22; memory queue
/// item 7 (`MEMORY.md` #10) lowers it to 64 MiB: the realistic mix never
/// used more than a fraction of 256 while the number doubled the
/// worst-case retained store. Env-tunable
/// (`SCRYBOX_COLLECTION_CACHE_MAX_MB`) for hosts that want the old headroom.
const STORE_MAX_BYTES_DEFAULT: u64 = 64 << 20; // 64 MiB

/// Soft cap on the number of distinct cached shapes (review cj L5). The old
/// implementation `clear()`ed the whole map above it — flushing hot shapes
/// and inviting rebuild stampedes; `evict_over_count` now enforces the same
/// bound by LRU. Kept in sync with the shape cap the map was designed for;
/// the byte budget, not this, is the memory bound.
const ENTRY_MAX: usize = 64;

fn store_max_bytes() -> u64 {
    std::env::var("SCRYBOX_COLLECTION_CACHE_MAX_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .map_or(STORE_MAX_BYTES_DEFAULT, |mb| mb << 20)
}

/// Review M4 (memory design): bodies at least this large are cached in ONE
/// encoding — the gzip copy — instead of raw + lazy gz. The full-collection
/// shape is ~27 MB raw / ~3 MB gz, so the double copy cost ~30 MB per cached
/// shape while every realistic client (and the bench) asks for gzip.
/// Identity-encoded requests re-inflate on demand (deterministic: the bytes
/// are identical; the Express-default `ETag` is computed over raw at build).
/// Below the threshold entries keep raw + lazy gz: a lazy compress costs
/// ~1 ms for small shapes, and pre-compressing every cheap paged shape would
/// charge the (bench-critical) first-hit latency for no real memory win.
const SINGLE_ENC_MIN_BYTES: u64 = 4 << 20; // 4 MiB

/// Freed bytes (pruned/evicted) in one `put` before the refresher tick is
/// asked to return heap to the OS (`malloc_trim`). Small churn is left for
/// the allocator to reuse; the refresher swaps this flag off the request
/// path so the trim never lands on a serving thread.
pub(crate) const TRIM_DIRTY_BYTES: u64 = 64 << 20; // 64 MiB
/// Cost gate for the pre-warm fan-out (iter 15). Unbudgeted fan-out over
/// every recent shape — cheap paged builds included — kept 2 of the 4 cores
/// busy on every write-mix tick, starved the `search_db` request path
/// (realistic rps collapsed 5136 → 32–186) and grew RSS to ~3.5 GB vs
/// iter-12's 1147 MB. Only shapes whose LAST successful build cost at least
/// this many ms are worth pre-warming; cheap shapes rebuild lazily for free.
/// Overridable per-process via `AppState::prewarm_min_cost_ms`
/// (`SCRYBOX_PREWARM_MIN_COST_MS`).
pub(crate) const PREWARM_MIN_COST_MS_DEFAULT: u64 = 40;
/// Per-generation estimate-time budget (iter 15): a settled revision fans out
/// at most this much estimated build time (summed from last-build costs),
/// most-recently-requested first. Bounds the blast radius when many expensive
/// shapes are all recent at once.
pub(crate) const PREWARM_GEN_BUDGET_MS: u64 = 2_000;
/// Recent entries older than this are dropped when the reaper runs.
const RECENT_WINDOW: Duration = Duration::from_secs(120);

/// Cache validity key. `coll` is `collection_read_revision` (bumped by
/// `collection/card_cache` triggers); `deck` is `deck_list_revision` (bumped
/// by `decks/deck_cards` triggers) and is only meaningful for shapes with
/// `needs_alloc()` — every other shape stores and compares `NO_DECK` so a
/// deck edit never invalidates plain pages (review 2026-11-13 C1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RevPair {
    coll: i64,
    deck: i64,
}

/// Deck-revision value for shapes that do not embed `checked_out_qty`.
pub const NO_DECK: i64 = 0;
/// Deck-revision value when the counter row is missing on an alloc shape —
/// distinct from every real revision so the entry self-heals once the
/// counter exists (mirrors `rev_i` = -1 for a missing collection counter).
pub const DECK_MISSING: i64 = i64::MIN;

impl RevPair {
    /// Validity key for one shape. Non-alloc shapes ignore the deck
    /// counter entirely; alloc shapes must rebuild when EITHER counter moves.
    pub fn for_shape(p: &CollectionParams, coll: Option<i64>, deck: Option<i64>) -> RevPair {
        RevPair {
            coll: coll.unwrap_or(-1),
            deck: if p.needs_alloc() {
                deck.unwrap_or(DECK_MISSING)
            } else {
                NO_DECK
            },
        }
    }
}

impl From<i64> for RevPair {
    /// Plain-collection-revision construction (non-alloc shapes, tests).
    fn from(coll: i64) -> Self {
        RevPair {
            coll,
            deck: NO_DECK,
        }
    }
}

/// Single-flight slot key: cache key + validity pair (review 2026-11-13 H1,
/// same pattern as `search.rs`'s `format!("{key}\u{0}{rev_i}")`). Without the
/// revision in the slot key, a build started at R1 owns the coalescing cell;
/// a request that already probed R2 calls `slot(key)`, gets handed the R1
/// cell by `get_or_try_init`, and can serve the stale R1 body under the
/// route `ETag` computed from R2 — sticky in the browser cache until the next
/// write. Keying the slot by the pair makes each revision a separate
/// coalescing group; stale in-flight builds simply lose the race.
pub(crate) fn slot_key(key: &str, rp: RevPair) -> String {
    format!("{key}\u{0}{}\u{0}{}", rp.coll, rp.deck)
}

pub struct CacheEntry {
    rev: i64,
    deck_rev: i64,
    /// Raw JSON body. Large shapes (>= `CollectionCache::single_enc_min`)
    /// store ONLY the gzip copy (review M4) and keep this `None` — identity
    /// clients re-inflate on demand via [`CacheEntry::raw_body`].
    raw: Option<Bytes>,
    /// Uncompressed body length, retained even when `raw` is dropped: the
    /// 1 KB compression threshold and the identity-encode path need it.
    pub(crate) raw_len: usize,
    pub(crate) total: Option<u64>,
    /// Express-default body `ETag`, computed once with the body (over RAW —
    /// stable regardless of which encoding is stored).
    pub(crate) etag: String,
    /// gzip is filled lazily on the first gzip-demanding hit for small
    /// shapes; large shapes have it pre-filled at `put` (single-encoding,
    /// review M4). Node pays for compression inside each response that asks
    /// for it; precomputing small shapes at build time charged ~300 ms per
    /// rebuild even on clients (and the bench) that never send
    /// Accept-Encoding.
    gz: OnceCell<Bytes>,
    /// Monotonic LRU clock value: stamped at `put`, refreshed on every cache
    /// hit in `get`. Eviction under `STORE_MAX_BYTES` drops the smallest.
    seen: AtomicU64,
}

impl CacheEntry {
    /// Heap held by this entry: whichever encoding(s) are actually stored
    /// (small shapes: raw + lazily-built gz; large shapes: gz only, M4).
    fn bytes(&self) -> u64 {
        self.raw.as_ref().map_or(0, |r| r.len() as u64)
            + self.gz.get().map_or(0, |g| g.len() as u64)
    }

    /// Body for an identity-encoded client: the stored raw copy, or — for
    /// gz-only (M4) entries — a fresh inflate of the stored gzip. Inflating
    /// is deterministic, so the bytes are identical and the Express-default
    /// `ETag` (computed over raw at build) stays valid.
    pub(crate) async fn raw_body(&self) -> Result<Bytes, String> {
        if let Some(r) = &self.raw {
            return Ok(r.clone());
        }
        let gz = self
            .gz
            .get()
            .cloned()
            .ok_or_else(|| "gz-only entry has no gz (put invariant broken)".to_string())?;
        tokio::task::spawn_blocking(move || {
            gunzip_bytes(&gz)
                .map(Bytes::from)
                .map_err(|e| format!("gunzip: {e}"))
        })
        .await
        .map_err(|e| format!("gunzip task panicked: {e}"))?
    }

    /// Body for a gzip-encoded client: the stored gzip copy when present,
    /// else the lazy parallel compress of raw (coalesced through the
    /// `OnceCell`, as before).
    pub(crate) async fn gz_body(&self) -> Result<Bytes, String> {
        let raw = self.raw.clone();
        self.gz
            .get_or_try_init(move || async move {
                let raw = raw.ok_or_else(|| {
                    std::io::Error::other("gz-only entry must have gz pre-filled at put")
                })?;
                tokio::task::spawn_blocking(move || {
                    Ok::<_, std::io::Error>(Bytes::from(gzip_members(&raw, 6)))
                })
                .await
                .map_err(|e| std::io::Error::other(format!("gzip task panicked: {e}")))?
            })
            .await
            .cloned()
            .map_err(|e| e.to_string())
    }
}

/// Single-flight slot, same shape as the stats cache (`stats.rs`): every
/// concurrent miss on one key shares a single query+shape+serialize. Without
/// it, a write-mix bench stampede runs duplicate ~26 MB builds per shape.
type ComputeSlot = OnceCell<Result<Arc<CacheEntry>, String>>;

/// Bookkeeping attached to a stored body at `put`/`put_encoded` time: the
/// paginated `total` echoed by the count query and the measured build time
/// (the pre-warm cost gate's input).
#[derive(Clone, Copy)]
struct StoreMeta {
    total: Option<u64>,
    cost: Duration,
}

/// A pre-encoded large shape handed to `put_encoded`: gz + body `ETag` straight
/// off the `build_body_stream` group stream.
struct EncodedBody {
    gz: Vec<u8>,
    etag: String,
    raw_len: usize,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<String, Arc<CacheEntry>>,
    inflight: HashMap<String, Arc<ComputeSlot>>,
    /// Shapes requested recently, with their parsed params — the candidate
    /// set for the background refresher (see `spawn_refresher`).
    recent: HashMap<String, (CollectionParams, Instant)>,
    /// Last successful build time (ms) per shape key — the pre-warm cost
    /// gate's input (iter 15). Absent = never built, so never pre-warmed.
    cost: HashMap<String, u64>,
    /// Per-key backoff after a failed pre-build (refresher only).
    cooldown: HashMap<String, Instant>,
}

/// Serialized responses keyed by (params, `collection_read_revision`).
/// Node's write triggers bump the revision, which invalidates every entry.
pub struct CollectionCache {
    inner: Mutex<Inner>,
    /// Number of full bodies actually computed (single-flight test + ops).
    computes: AtomicU64,
    /// Cross-key cap on concurrent full builds (a full shape is ~26 MB raw;
    /// unbounded builds under stampede drove RSS to ~4 GB in iter 4's
    /// realistic run).
    ///
    /// ONE full build at a time — memory queue item 3 (BRIEF, owner ruling
    /// 2026-11-14). The old permits=2 was a speed decision made while a
    /// build materialized raw + concat + members; with `build_body_stream`
    /// the dominant transients are gone (no whole-body concat, no member
    /// copies, `RowStore` dropped before stitching), the chunk pool is sized
    /// for exactly one build, and the second concurrent build only queued
    /// an identical ~600 ms build — halving the build-stampede transient is
    /// the point of the queue item.
    builds: Arc<Semaphore>,
    /// Monotonic LRU clock stamped into `CacheEntry::seen` (a clock, not a
    /// wall clock: tests get deterministic eviction order).
    clock: AtomicU64,
    /// Byte budget for `Inner::entries` bodies; settable in tests.
    max_bytes: AtomicU64,
    /// Bodies at least this large are stored gz-only (review M4: one
    /// encoding per body); settable in tests. Below it, entries keep raw and
    /// build gz lazily on first gzip demand (serve-latency trade).
    single_enc_min: AtomicU64,
    /// Freed-bytes threshold that arms `trim_dirty`; settable in tests.
    trim_dirty_bytes: AtomicU64,
    /// True once a `put` freed at least `trim_dirty_bytes` and the heap has
    /// not been returned yet (the refresher tick swaps it off).
    trim_dirty: AtomicBool,
    /// Highest revision any entry was built for. Entries from older
    /// generations are dead weight (`get` filters by exact rev) and get
    /// pruned on the next `put`.
    max_rev: AtomicI64,
}

impl Default for CollectionCache {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            computes: AtomicU64::new(0),
            builds: Arc::new(Semaphore::new(1)),
            clock: AtomicU64::new(0),
            max_bytes: AtomicU64::new(store_max_bytes()),
            single_enc_min: AtomicU64::new(SINGLE_ENC_MIN_BYTES),
            trim_dirty_bytes: AtomicU64::new(TRIM_DIRTY_BYTES),
            trim_dirty: AtomicBool::new(false),
            max_rev: AtomicI64::new(i64::MIN),
        }
    }
}

/// The inflight half of the single-flight (see [`crate::flight`]): the
/// explicit finish only ran on the linear path; the paired
/// [`crate::flight::SlotGuard`] reclaims the (rev-stamped) slot key on the
/// panic path too (refresher spawn, request path).
impl crate::flight::FlightCache for CollectionCache {
    type Slot = ComputeSlot;
    fn flight_slot(&self, key: &str) -> Arc<Self::Slot> {
        self.slot(key)
    }
    fn flight_remove(&self, key: &str, slot: &Arc<Self::Slot>) {
        if self
            .inner
            .guard()
            .inflight
            .get(key)
            .is_some_and(|c| Arc::ptr_eq(c, slot))
        {
            self.finish(key);
        }
    }
    #[cfg(test)]
    fn flight_len(&self, key: &str) -> usize {
        usize::from(self.inner.guard().inflight.contains_key(key))
    }
}

impl CollectionCache {
    pub fn new() -> Self {
        Self::default()
    }
    pub(crate) fn get(&self, key: &str, rev: impl Into<RevPair>) -> Option<Arc<CacheEntry>> {
        let rp = rev.into();
        let e = self.inner.guard();
        let hit = e
            .entries
            .get(key)
            .filter(|e| e.rev == rp.coll && e.deck_rev == rp.deck)
            .cloned();
        if let Some(entry) = &hit {
            // Serve = most-recently-used; the byte-budget eviction reads
            // this clock to pick its victim.
            entry.seen.store(
                self.clock.fetch_add(1, Ordering::Relaxed),
                Ordering::Relaxed,
            );
        }
        hit
    }
    /// Review cj L5: hold the map to `ENTRY_MAX` distinct shapes by evicting
    /// the least-recently-served entries first — the same seen-clock victim
    /// choice as the byte budget. Runs after the insert, so the newest shape
    /// (highest seen) is never self-evicted.
    fn evict_over_count(e: &mut Inner) -> u64 {
        let mut freed: u64 = 0;
        while e.entries.len() > ENTRY_MAX {
            let victim = e
                .entries
                .iter()
                .min_by_key(|(_, v)| v.seen.load(Ordering::Relaxed))
                .map(|(k, _)| k.clone());
            match victim {
                Some(k) => {
                    if let Some(v) = e.entries.remove(&k) {
                        freed += v.bytes();
                    }
                }
                None => break,
            }
        }
        freed
    }
    /// LRU-evict until stored bytes (raw + any gz copy) fit `max_bytes`;
    /// never evicts the last entry. Returns bytes freed.
    fn evict_over_budget(&self, e: &mut Inner) -> u64 {
        let mut freed: u64 = 0;
        let budget = self.max_bytes.load(Ordering::Relaxed);
        let mut total_bytes: u64 = e.entries.values().map(|v| v.bytes()).sum();
        while total_bytes > budget && e.entries.len() > 1 {
            let victim = e
                .entries
                .iter()
                .min_by_key(|(_, v)| v.seen.load(Ordering::Relaxed))
                .map(|(k, _)| k.clone());
            match victim {
                Some(k) => {
                    if let Some(v) = e.entries.remove(&k) {
                        total_bytes -= v.bytes();
                        freed += v.bytes();
                    }
                }
                None => break,
            }
        }
        freed
    }
    /// Review M3: the gz copy is filled lazily after `put`'s budget check, so
    /// re-run eviction once it lands to keep raw+gz inside `max_bytes`.
    pub(crate) fn account_encoded(&self) {
        let freed = {
            let mut e = self.inner.guard();
            self.evict_over_budget(&mut e)
        };
        if freed >= self.trim_dirty_bytes.load(Ordering::Relaxed) && freed > 0 {
            self.trim_dirty.store(true, Ordering::Relaxed);
        }
    }
    /// Store a freshly built entry and return it. `meta` carries the
    /// paginated `total` and the measured build time (permit acquired → body
    /// complete), recorded for the pre-warm cost gate (iter 15).
    ///
    /// Memory hygiene (iter 16), all under the entries lock:
    /// - bodies from superseded generations are dropped (`get` filters by
    ///   exact rev, so they are pure RSS weight);
    /// - total stored bytes are held under `max_bytes` by evicting the
    ///   least-recently-served entries first;
    /// - a big enough drop arms `trim_dirty` so the refresher tick returns
    ///   the freed heap to the OS off the request path (glibc keeps large
    ///   freed blocks in its arenas otherwise).
    fn put(
        &self,
        key: &str,
        rev: impl Into<RevPair>,
        raw: Vec<u8>,
        meta: StoreMeta,
    ) -> Arc<CacheEntry> {
        let rp = rev.into();
        let StoreMeta { total, cost } = meta;
        let etag = body_etag(&raw);
        let raw_len = raw.len();
        let seen = self.clock.fetch_add(1, Ordering::Relaxed);
        // Review M4 (one encoding per body): large shapes are stored gz-only.
        // Compressing here (the build thread, never a runtime worker) costs
        // one ~150 ms parallel member-gzip per FULL build — a build happens
        // once per revision-generation per shape, while the raw+gz double
        // copy (~1.2x body size extra RSS per cached shape) was paid on every
        // generation the budget kept alive. Guard: gz must win >= 50% (JSON
        // always does; incompressible bodies keep raw + the lazy gz path so
        // an adversarial body can never grow the store).
        let (raw_keep, gz) = if raw_len as u64 >= self.single_enc_min.load(Ordering::Relaxed) {
            let gz = Bytes::from(gzip_members(&raw, 6));
            if gz.len().saturating_mul(2) < raw_len {
                (None, Some(gz))
            } else {
                (Some(Bytes::from(raw)), None)
            }
        } else {
            (Some(Bytes::from(raw)), None)
        };
        let gz_cell = match gz {
            Some(g) => OnceCell::new_with(Some(g)),
            None => OnceCell::new(),
        };
        let entry = Arc::new(CacheEntry {
            rev: rp.coll,
            deck_rev: rp.deck,
            raw: raw_keep,
            raw_len,
            total,
            etag,
            gz: gz_cell,
            seen: AtomicU64::new(seen),
        });
        self.store_entry(key, Arc::clone(&entry), cost);
        entry
    }

    /// Store a pre-encoded large shape produced by `build_body_stream`
    /// (memory queue item 3): the gz and the body `ETag` came straight off the
    /// group stream, so the raw body never existed. Storage shape is exactly
    /// what `put` produces for a compressible large body (gz-only, raw None).
    fn put_encoded(
        &self,
        key: &str,
        rev: impl Into<RevPair>,
        body: EncodedBody,
        meta: StoreMeta,
    ) -> Arc<CacheEntry> {
        let rp = rev.into();
        let StoreMeta { total, cost } = meta;
        let EncodedBody { gz, etag, raw_len } = body;
        let gz_cell = OnceCell::new_with(Some(Bytes::from(gz)));
        let entry = Arc::new(CacheEntry {
            rev: rp.coll,
            deck_rev: rp.deck,
            raw: None,
            raw_len,
            total,
            etag,
            gz: gz_cell,
            seen: AtomicU64::new(self.clock.fetch_add(1, Ordering::Relaxed)),
        });
        self.store_entry(key, Arc::clone(&entry), cost);
        entry
    }

    /// Build + store one shape (the route/refresher hot path, memory queue
    /// item 3): stream the body, keep gz-only for large compressible shapes
    /// (the stream never materialized raw), raw + lazy gz for small ones.
    /// Incompressible large bodies (adversarial only — the same >= 50%
    /// guard as `put`) fall back to the classic whole-body path so the
    /// store can keep raw. Callers hold the build permit around this.
    pub fn build_and_store(
        &self,
        pool: &Arc<DbPool>,
        p: &CollectionParams,
        key: &str,
        rev: impl Into<RevPair>,
    ) -> Result<Arc<CacheEntry>, String> {
        let t0 = Instant::now();
        let min = self.single_enc_min.load(Ordering::Relaxed);
        match build_body_stream(pool, p, min)? {
            StreamedBody::Small { raw, total } => Ok(self.put(
                key,
                rev,
                raw,
                StoreMeta {
                    total,
                    cost: t0.elapsed(),
                },
            )),
            StreamedBody::Encoded {
                gz,
                etag,
                raw_len,
                total,
                ..
            } => {
                if gz.len().saturating_mul(2) < raw_len {
                    Ok(self.put_encoded(
                        key,
                        rev,
                        EncodedBody { gz, etag, raw_len },
                        StoreMeta {
                            total,
                            cost: t0.elapsed(),
                        },
                    ))
                } else {
                    let (body, total) = build_body_parallel(pool, p)?;
                    Ok(self.put(
                        key,
                        rev,
                        body,
                        StoreMeta {
                            total,
                            cost: t0.elapsed(),
                        },
                    ))
                }
            }
        }
    }

    /// Shared bookkeeping tail of `put`/`put_encoded`, under the entries lock:
    /// - bodies from superseded generations are dropped (`get` filters by
    ///   exact rev, so they are pure RSS weight);
    /// - total stored bytes are held under `max_bytes` by evicting the
    ///   least-recently-served entries first;
    /// - a big enough drop arms `trim_dirty` so the refresher tick returns
    ///   the freed heap to the OS off the request path (glibc keeps large
    ///   freed blocks in its arenas otherwise).
    fn store_entry(&self, key: &str, entry: Arc<CacheEntry>, cost: Duration) {
        self.max_rev.fetch_max(entry.rev, Ordering::Relaxed);
        let live_rev = self.max_rev.load(Ordering::Relaxed);
        let mut freed: u64 = 0;
        {
            let mut e = self.inner.guard();
            e.cost.insert(key.to_string(), cost.as_millis() as u64);
            e.entries.insert(key.to_string(), entry);
            e.entries.retain(|_, v| {
                if v.rev == live_rev {
                    true
                } else {
                    freed += v.bytes();
                    false
                }
            });
            // Review cj L5: the pre-insert unconditional clear() at >64
            // shapes wiped hot entries too (periodic full-cache flushes +
            // rebuild stampedes under varied-shape traffic). Evict by LRU
            // count AFTER the insert instead — same seen-clock as the byte
            // budget, so the newest shape is never self-evicted.
            freed += Self::evict_over_count(&mut e);
            freed += self.evict_over_budget(&mut e);
        }
        if freed >= self.trim_dirty_bytes.load(Ordering::Relaxed) {
            self.trim_dirty.store(true, Ordering::Relaxed);
        }
        self.computes.fetch_add(1, Ordering::Relaxed);
    }
    /// Swap off the "heap was freed" flag (refresher tick → `malloc_trim`).
    pub(crate) fn take_trim(&self) -> bool {
        self.trim_dirty.swap(false, Ordering::Relaxed)
    }
    /// The coalescing slot for a key (created on first miss).
    fn slot(&self, key: &str) -> Arc<ComputeSlot> {
        let mut inner = self.inner.guard();
        Arc::clone(inner.inflight.entry(key.to_string()).or_default())
    }
    /// Drop a finished slot so the NEXT miss starts a fresh computation.
    fn finish(&self, key: &str) {
        self.inner.guard().inflight.remove(key);
    }
    /// Record a request for this params shape (refresher candidate).
    pub(crate) fn touch(&self, p: &CollectionParams) {
        let key = p.cache_key();
        let mut e = self.inner.guard();
        if e.recent.len() > RECENT_MAX && !e.recent.contains_key(&key) {
            e.recent
                .retain(|_, (_, seen)| seen.elapsed() < RECENT_WINDOW);
            e.cooldown.retain(|_, t| t.elapsed() < REFRESH_COOLDOWN);
            let alive: std::collections::HashSet<String> = e.recent.keys().cloned().collect();
            e.cost.retain(|k, _| alive.contains(k));
        }
        e.recent.insert(key, (p.clone(), Instant::now()));
    }
    /// The refresher's fan-out set for one generation (iter 15): recent
    /// shapes that (a) were built at least once, (b) whose last build cost
    /// ≥ `min_cost_ms` (cheap shapes are cheaper to rebuild lazily than to
    /// pre-build on every bump), taken most-recently-requested first until
    /// `budget_ms` of estimated build time is spent. Never-built shapes are
    /// excluded — the request path pays their first build and records the
    /// cost for a later generation.
    pub(crate) fn prewarm_keys(
        &self,
        window: Duration,
        min_cost_ms: u64,
        budget_ms: u64,
    ) -> Vec<(String, CollectionParams)> {
        let e = self.inner.guard();
        let mut v: Vec<_> = e
            .recent
            .iter()
            .filter(|(_, (_, seen))| seen.elapsed() < window)
            .filter_map(|(k, (p, seen))| e.cost.get(k).map(|c| (k.clone(), p.clone(), *seen, *c)))
            .collect();
        v.sort_by_key(|(_, _, seen, _)| std::cmp::Reverse(*seen));
        let mut out = Vec::new();
        let mut spent: u64 = 0;
        for (k, p, _, c) in v {
            if c < min_cost_ms {
                continue;
            }
            if !out.is_empty() && spent + c > budget_ms {
                break;
            }
            spent += c;
            out.push((k, p));
        }
        out
    }
    /// True when the stored entry for `key` already carries the current rev.
    pub(crate) fn is_current(&self, key: &str, rev: impl Into<RevPair>) -> bool {
        let rp = rev.into();
        let e = self.inner.guard();
        e.entries
            .get(key)
            .is_some_and(|e| e.rev == rp.coll && e.deck_rev == rp.deck)
    }
    /// A build already in flight for this key (request-path or refresher) —
    /// the poller skips it this tick; the slot's owner will land the body.
    pub(crate) fn inflight_contains(&self, key: &str) -> bool {
        self.inner.guard().inflight.contains_key(key)
    }
    pub(crate) fn on_cooldown(&self, key: &str) -> bool {
        let e = self.inner.guard();
        match e.cooldown.get(key) {
            Some(t) => t.elapsed() < REFRESH_COOLDOWN,
            None => false,
        }
    }
    pub(crate) fn refresh_failed(&self, key: &str) {
        self.inner
            .guard()
            .cooldown
            .insert(key.to_string(), Instant::now());
    }
    /// Observability for the single-flight test and ops dashboards.
    pub fn computes(&self) -> u64 {
        self.computes.load(Ordering::Relaxed)
    }
    pub(crate) async fn build_permit(&self) -> tokio::sync::OwnedSemaphorePermit {
        // INFALLIBLE: acquire_owned only fails once the semaphore is
        // closed, and this cache-owned semaphore is never closed.
        Arc::clone(&self.builds)
            .acquire_owned()
            .await
            .expect("build semaphore")
    }
}

#[cfg(test)]
#[path = "cache/prewarm_gate_tests.rs"]
mod prewarm_gate;

#[cfg(test)]
#[path = "cache/store_budget_tests.rs"]
mod store_budget;

// ---------------------------------------------------------------------------
// Review M4 (memory design): one encoding stored per large body.
// ---------------------------------------------------------------------------
#[cfg(test)]
#[path = "cache/single_encoding_tests.rs"]
mod single_encoding;

#[cfg(test)]
#[path = "cache/poison_m2_tests.rs"]
mod poison_m2;

#[cfg(test)]
#[path = "cache/stream_build_tests.rs"]
mod stream_build;
