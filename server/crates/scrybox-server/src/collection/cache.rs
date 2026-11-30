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
mod prewarm_gate {
    //! Iter-15 cost gate + per-generation budget for the refresher fan-out
    //! (unbudgeted fan-out of cheap shapes starved the request path).
    use super::*;

    fn params(offset: i64) -> CollectionParams {
        CollectionParams {
            user_id: 1,
            is_trade: None,
            card_id: None,
            paginated: true,
            limit: 100,
            offset,
            alloc: false,
            count_zero: false,
            qs: String::new(),
        }
    }

    fn seed(cache: &CollectionCache, p: &CollectionParams, cost_ms: u64) {
        cache.touch(p);
        let _entry = cache.put(
            &p.cache_key(),
            1,
            b"{}".to_vec(),
            StoreMeta {
                total: None,
                cost: Duration::from_millis(cost_ms),
            },
        );
    }

    #[test]
    fn cheap_and_never_built_shapes_never_fan_out() {
        let cache = CollectionCache::new();
        seed(&cache, &params(0), 2); // below the 40 ms gate
        cache.touch(&params(100)); // touched but never built
        let keys = cache.prewarm_keys(
            REFRESH_ACTIVE,
            PREWARM_MIN_COST_MS_DEFAULT,
            PREWARM_GEN_BUDGET_MS,
        );
        assert!(
            keys.is_empty(),
            "cheap or never-built shapes must not fan out: {keys:?}"
        );
    }

    #[test]
    fn expensive_shapes_fan_out_mru_first_until_budget_exhausts() {
        let cache = CollectionCache::new();
        // 2000 ms budget vs three 900 ms shapes: the third must not fit.
        seed(&cache, &params(0), 900);
        seed(&cache, &params(100), 900);
        seed(&cache, &params(200), 900);
        seed(&cache, &params(300), 5); // cheapest but freshest: must be skipped
        let keys = cache.prewarm_keys(
            REFRESH_ACTIVE,
            PREWARM_MIN_COST_MS_DEFAULT,
            PREWARM_GEN_BUDGET_MS,
        );
        assert_eq!(
            keys.len(),
            2,
            "budget must cut the third 900 ms shape: {keys:?}"
        );
        assert_eq!(keys[0].1.offset, 200, "fan-out must be MRU-first");
        assert_eq!(keys[1].1.offset, 100);
    }
}

#[cfg(test)]
mod store_budget {
    //! Iter-16 store RSS hygiene: superseded-generation bodies are dropped
    //! on the next put, stored bytes are held under a byte budget by
    //! least-recently-served eviction, and a big drop arms the deferred
    //! `malloc_trim` for the refresher tick.

    use super::*;

    fn params(offset: i64) -> CollectionParams {
        CollectionParams {
            user_id: 1,
            is_trade: None,
            card_id: None,
            paginated: true,
            limit: 100,
            offset,
            alloc: false,
            count_zero: false,
            qs: String::new(),
        }
    }

    #[test]
    fn default_budget_is_64_mib_and_env_tunable() {
        // Memory queue item 7 (MEMORY.md #10): the 256 MiB default was a
        // runaway stop, not a target — Gate D attribution never used more
        // than a fraction of it while it doubled the worst-case retained
        // store. Pin the lowered value so a silent re-raise is a test
        // failure, not a slow ratchet.
        assert_eq!(STORE_MAX_BYTES_DEFAULT, 64 << 20);
        std::env::set_var("SCRYBOX_COLLECTION_CACHE_MAX_MB", "5");
        assert_eq!(store_max_bytes(), 5 << 20);
        std::env::set_var("SCRYBOX_COLLECTION_CACHE_MAX_MB", "garbage");
        assert_eq!(store_max_bytes(), STORE_MAX_BYTES_DEFAULT);
        std::env::remove_var("SCRYBOX_COLLECTION_CACHE_MAX_MB");
    }

    #[test]
    fn superseded_generation_bodies_are_dropped() {
        let cache = CollectionCache::new();
        // Two bodies from generation 1.
        cache.put(
            &params(0).cache_key(),
            1,
            vec![1u8; 1000],
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        cache.put(
            &params(100).cache_key(),
            1,
            vec![2u8; 1000],
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        assert_eq!(cache.inner.guard().entries.len(), 2);
        // A generation-2 body lands: the generation-1 bodies are dead weight
        // (get filters by exact rev) and must be dropped, not just shadowed.
        cache.put(
            &params(200).cache_key(),
            2,
            vec![3u8; 32],
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        let inner = cache.inner.guard();
        assert_eq!(
            inner.entries.len(),
            1,
            "superseded-generation bodies must be dropped"
        );
        assert_eq!(inner.entries.values().next().unwrap().rev, 2);
    }

    #[test]
    fn late_stale_put_does_not_resurrect_old_generation() {
        let cache = CollectionCache::new();
        cache.put(
            &params(0).cache_key(),
            2,
            vec![1u8; 64],
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        // A slow generation-1 build lands after generation 2 settled: its
        // body is served to its own requester (returned Arc) but never
        // stored.
        let stale = cache.put(
            &params(100).cache_key(),
            1,
            vec![2u8; 1000],
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        assert_eq!(stale.rev, 1, "the caller still gets its own body");
        let inner = cache.inner.guard();
        assert_eq!(inner.entries.len(), 1);
        assert_eq!(inner.entries.values().next().unwrap().rev, 2);
    }

    #[test]
    fn byte_budget_evicts_least_recently_served_first() {
        let cache = CollectionCache::new();
        // Budget fits exactly three 1000-byte bodies; the fourth forces one
        // eviction and the LRU clock picks the victim.
        cache.max_bytes.store(3000, Ordering::Relaxed);
        let body = vec![9u8; 1000];
        cache.put(
            &params(0).cache_key(),
            1,
            body.clone(),
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        cache.put(
            &params(100).cache_key(),
            1,
            body.clone(),
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        cache.put(
            &params(200).cache_key(),
            1,
            body.clone(),
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        // Serving refreshes the LRU clock, so offset-0 must survive eviction
        // even though it was inserted first.
        assert!(cache.get(&params(0).cache_key(), 1).is_some());
        cache.put(
            &params(300).cache_key(),
            1,
            body,
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        let inner = cache.inner.guard();
        let stored: usize = inner
            .entries
            .values()
            .map(|e| e.raw.as_ref().map_or(0, Bytes::len))
            .sum();
        assert!(stored <= 3000, "stored bytes must fit the budget: {stored}");
        assert!(
            inner.entries.contains_key(&params(0).cache_key()),
            "recently served survives"
        );
        assert!(
            inner.entries.contains_key(&params(300).cache_key()),
            "the new entry survives"
        );
        assert!(
            !inner.entries.contains_key(&params(100).cache_key()),
            "oldest serve (unrefreshed) is the victim"
        );
    }

    #[test]
    fn big_evictions_arm_the_deferred_heap_trim() {
        let cache = CollectionCache::new();
        cache.max_bytes.store(2500, Ordering::Relaxed);
        cache.trim_dirty_bytes.store(1000, Ordering::Relaxed);
        let body = vec![7u8; 1000];
        cache.put(
            &params(0).cache_key(),
            1,
            body.clone(),
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        cache.put(
            &params(100).cache_key(),
            1,
            body.clone(),
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        assert!(!cache.take_trim(), "no big drop yet");
        // Third body forces one eviction (>= trim_dirty_bytes freed).
        cache.put(
            &params(200).cache_key(),
            1,
            body,
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        assert!(
            cache.take_trim(),
            "evicting >= trim_dirty_bytes must arm the trim"
        );
        assert!(!cache.take_trim(), "take_trim swaps the flag off");
    }

    #[test]
    fn count_cap_evicts_lru_instead_of_wiping_hot_entries() {
        // Review cj L5: crossing the 64-shape cap must NOT wipe the whole
        // map (that flushed hot entries and set rebuild stampedes); it must
        // evict least-recently-served shapes down to the cap.
        let cache = CollectionCache::new();
        let body = vec![5u8; 1000];
        for i in 0..64 {
            cache.put(
                &params(i * 100).cache_key(),
                1,
                body.clone(),
                StoreMeta {
                    total: None,
                    cost: Duration::from_millis(50),
                },
            );
        }
        // Serve the FIRST shape so its LRU clock is fresher than every other
        // stored shape. (Under the old unconditional clear() this get is the
        // green half only; the breach below wipes everything.)
        assert!(
            cache.get(&params(0).cache_key(), 1).is_some(),
            "at-cap shapes all survive"
        );
        for i in 64..71 {
            cache.put(
                &params(i * 100).cache_key(),
                1,
                body.clone(),
                StoreMeta {
                    total: None,
                    cost: Duration::from_millis(50),
                },
            );
        }
        let inner = cache.inner.guard();
        assert!(
            inner.entries.contains_key(&params(0).cache_key()),
            "recently served survives the cap"
        );
        assert!(
            inner.entries.contains_key(&params(7000).cache_key()),
            "the new entry survives"
        );
        assert!(
            inner.entries.len() <= 64,
            "count cap holds: {}",
            inner.entries.len()
        );
        assert!(
            !inner.entries.contains_key(&params(100).cache_key()),
            "oldest serve (unrefreshed) is the victim"
        );
    }

    #[test]
    fn lazily_built_gz_copy_counts_toward_budget() {
        let cache = CollectionCache::new();
        cache.max_bytes.store(2500, Ordering::Relaxed);
        let a = cache.put(
            &params(0).cache_key(),
            1,
            vec![1u8; 1000],
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        cache.put(
            &params(100).cache_key(),
            1,
            vec![2u8; 1000],
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        // gz for offset-0 lands after put (as in the serve path): 2000 + 800 > 2500.
        a.gz.set(Bytes::from(vec![0u8; 800])).unwrap();
        cache.account_encoded();
        let inner = cache.inner.guard();
        let stored: u64 = inner.entries.values().map(|e| e.bytes()).sum();
        assert!(stored <= 2500, "raw+gz must fit the budget: {stored}");
    }

    #[test]
    fn single_oversized_entry_is_never_self_evicted() {
        let cache = CollectionCache::new();
        cache.max_bytes.store(500, Ordering::Relaxed);
        cache.put(
            &params(0).cache_key(),
            1,
            vec![3u8; 4000],
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        let inner = cache.inner.guard();
        assert!(
            inner.entries.contains_key(&params(0).cache_key()),
            "the only entry survives even over budget (hot full shape)"
        );
    }

    // --- review 2026-11-13 C1: deck counter keys allocation shapes only -----

    #[test]
    fn rev_pair_keys_deck_counter_only_for_alloc_shapes() {
        // Alloc shape: EITHER counter moving changes the validity key.
        let a = CollectionParams {
            alloc: true,
            ..params(0)
        };
        assert_ne!(
            RevPair::for_shape(&a, Some(1), Some(1)),
            RevPair::for_shape(&a, Some(1), Some(2)),
            "deck edit must invalidate allocation shapes (C1)"
        );
        assert_ne!(
            RevPair::for_shape(&a, Some(1), Some(1)),
            RevPair::for_shape(&a, Some(2), Some(1)),
        );
        // Missing deck counter is distinct from every real revision.
        assert_ne!(
            RevPair::for_shape(&a, Some(1), None),
            RevPair::for_shape(&a, Some(1), Some(0)),
        );
        // Plain paginated shape: deck counter ignored entirely.
        let page = params(0); // paginated=true, alloc=false
        assert_eq!(
            RevPair::for_shape(&page, Some(1), Some(1)),
            RevPair::for_shape(&page, Some(1), Some(999)),
            "deck edits must not invalidate plain pages"
        );
        // Full (unpaginated) shape needs alloc keying even without the flag.
        let full = CollectionParams {
            paginated: false,
            ..params(0)
        };
        assert_ne!(
            RevPair::for_shape(&full, Some(1), Some(1)),
            RevPair::for_shape(&full, Some(1), Some(2)),
        );
    }

    #[test]
    fn deck_revision_bump_misses_alloc_entries_only() {
        let cache = CollectionCache::new();
        let ka = CollectionParams {
            alloc: true,
            ..params(0)
        }
        .cache_key();
        let page = params(0);
        let kp = page.cache_key();
        cache.put(
            &ka,
            RevPair { coll: 1, deck: 1 },
            b"a".to_vec(),
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        // Stored exactly the way the handler stores a plain page: NO_DECK.
        cache.put(
            &kp,
            RevPair::for_shape(&page, Some(1), Some(1)),
            b"p".to_vec(),
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        let a = CollectionParams {
            alloc: true,
            ..params(0)
        };
        assert!(
            cache
                .get(&ka, RevPair::for_shape(&a, Some(1), Some(2)))
                .is_none(),
            "stale allocation body must not survive a deck edit"
        );
        assert!(
            cache
                .get(&kp, RevPair::for_shape(&page, Some(1), Some(2)))
                .is_some(),
            "plain page survives deck traffic"
        );
        // Unmoved counter still hits.
        assert!(cache
            .get(&ka, RevPair::for_shape(&a, Some(1), Some(1)))
            .is_some());
    }

    // --- review 2026-11-13 H1: single-flight slots keyed by revision --------

    #[test]
    fn in_flight_slot_is_keyed_by_revision() {
        let cache = CollectionCache::new();
        let p = params(0);
        let key = p.cache_key();
        let rp1 = RevPair::for_shape(&p, Some(1), Some(7));
        let rp2 = RevPair::for_shape(&p, Some(2), Some(7));
        let old_build = cache.slot(&slot_key(&key, rp1));
        // The refresher's guard: a build in flight for a DIFFERENT revision
        // must not mask this revision (checked before slot() creates the cell).
        assert!(
            !cache.inflight_contains(&slot_key(&key, rp2)),
            "old-revision in-flight must not mask a new-revision build (H1)"
        );
        assert!(cache.inflight_contains(&slot_key(&key, rp1)));
        // A write bumped coll 1->2 while the R1 build owns the coalescing
        // cell: the new-revision probe must NOT be handed the R1 cell by
        // get_or_try_init (that serves the R1 body under the R2 ETag).
        let fresh = cache.slot(&slot_key(&key, rp2));
        assert!(
            !Arc::ptr_eq(&old_build, &fresh),
            "stale-revision in-flight must not be shared with a new-revision request (H1)"
        );
        // Same revision still coalesces onto one cell.
        let same = cache.slot(&slot_key(&key, rp1));
        assert!(
            Arc::ptr_eq(&old_build, &same),
            "same-revision misses must coalesce"
        );
    }
}

// ---------------------------------------------------------------------------
// Review M4 (memory design): one encoding stored per large body.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod single_encoding {
    use super::*;

    fn params(offset: i64) -> CollectionParams {
        CollectionParams {
            user_id: 1,
            is_trade: None,
            card_id: None,
            paginated: true,
            limit: 100,
            offset,
            alloc: false,
            count_zero: false,
            qs: String::new(),
        }
    }

    /// Highly compressible JSON-shaped filler so gzip wins big.
    fn compressible(len: usize) -> Vec<u8> {
        let unit = br#"{"card_id":"00000000-0000-0000-0000-000000000000","qty":1,"notes":""},"#;
        let mut v = Vec::with_capacity(len);
        while v.len() < len {
            v.extend_from_slice(unit);
        }
        v.truncate(len);
        v
    }

    #[test]
    fn large_bodies_store_gz_only() {
        let cache = CollectionCache::new();
        cache.single_enc_min.store(1 << 20, Ordering::Relaxed);
        let body = compressible(5 << 20); // 5 MiB -> multi-member gzip path
        let entry = cache.put(
            &params(0).cache_key(),
            1,
            body.clone(),
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        assert!(
            entry.raw.is_none(),
            "M4: the raw copy must not be retained once gz exists"
        );
        let gz = entry
            .gz
            .get()
            .expect("M4: gz must be stored at put time for large shapes");
        assert!(
            (gz.len() as u64) < (body.len() / 4) as u64,
            "gzip should dominate JSON: gz={} raw={}",
            gz.len(),
            body.len()
        );
        assert_eq!(
            entry.bytes(),
            gz.len() as u64,
            "stored bytes count the ONE encoding"
        );
        assert_eq!(
            entry.raw_len,
            body.len(),
            "raw_len survives the dropped copy"
        );
        assert_eq!(
            entry.etag,
            body_etag(&body),
            "ETag is computed over RAW regardless"
        );
        // Multi-member round-trip: gunzip must reassemble every member.
        assert_eq!(
            gunzip_bytes(gz).unwrap(),
            body,
            "identity re-inflate is byte-exact"
        );
    }

    #[test]
    fn incompressible_large_bodies_keep_raw() {
        let cache = CollectionCache::new();
        cache.single_enc_min.store(1024, Ordering::Relaxed);
        // Pseudo-random bytes defeat gzip: gz must NOT be stored (no store growth).
        // (A multiplicative counter is NOT random: odd multipliers just permute
        // 0..255 with period 256 — compressible.)
        let mut s: u64 = 0x2545_F491_4F6C_DD1D;
        let body: Vec<u8> = (0..4096)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                s as u8
            })
            .collect();
        let entry = cache.put(
            &params(0).cache_key(),
            1,
            body.clone(),
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        assert!(
            entry.raw.is_some(),
            "a losing gzip copy must not replace raw"
        );
        assert!(
            entry.gz.get().is_none(),
            "no gz stored when compression does not win >= 2x"
        );
        assert_eq!(entry.bytes(), body.len() as u64);
    }

    #[test]
    fn small_bodies_keep_raw_and_lazy_gz() {
        let cache = CollectionCache::new();
        let body = compressible(1000);
        let entry = cache.put(
            &params(0).cache_key(),
            1,
            body,
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        assert!(
            entry.raw.is_some(),
            "below the threshold the serve-latency trade stands"
        );
        assert!(entry.gz.get().is_none(), "gz stays lazy for small shapes");
    }

    #[tokio::test]
    async fn both_encodings_serve_byte_identical_bodies() {
        let cache = CollectionCache::new();
        cache.single_enc_min.store(1 << 20, Ordering::Relaxed);
        let body = compressible(5 << 20);
        let entry = cache.put(
            &params(0).cache_key(),
            1,
            body.clone(),
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        // gzip client: the stored copy, no re-compression (pointer-stable).
        let gz1 = entry.gz_body().await.unwrap();
        let gz2 = entry.gz_body().await.unwrap();
        assert!(
            gz1.as_ptr() == gz2.as_ptr() && gz1.len() == gz2.len(),
            "one shared stored gz copy per entry"
        );
        let decoded = gunzip_bytes(&gz1).unwrap();
        assert_eq!(decoded, body, "gzip client body decodes to the exact raw");
        // identity client: re-inflated on demand, byte-identical to Node's raw.
        let raw = entry.raw_body().await.unwrap();
        assert_eq!(&raw[..], &body[..], "identity body must be byte-identical");
        assert_eq!(
            entry.bytes(),
            gz1.len() as u64,
            "re-inflation must not store a second copy"
        );
    }

    #[tokio::test]
    async fn small_entry_gz_fills_lazily_and_stays_shared() {
        let cache = CollectionCache::new();
        let body = compressible(2000);
        let entry = cache.put(
            &params(0).cache_key(),
            1,
            body.clone(),
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        let (a, b) = tokio::join!(entry.gz_body(), entry.gz_body());
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(
            a.as_ptr() == b.as_ptr() && a.len() == b.len(),
            "concurrent first gzip hits coalesce on the OnceCell"
        );
        assert_eq!(gunzip_bytes(&a).unwrap(), body);
    }
}

#[cfg(test)]
mod poison_m2 {
    //! REVIEW-errors-maint M2 (lane-A remainder): every path through the
    //! collection store's std Mutex locks via `crate::poison::LockExt`, so
    //! a panic unwinding under the guard recovers the data instead of
    //! turning one bug into a permanent cache outage (the pre-conversion
    //! `inner.lock().unwrap()` panicked for EVERY later get/put).
    use super::*;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    fn params(offset: i64) -> CollectionParams {
        CollectionParams {
            user_id: 1,
            is_trade: None,
            card_id: None,
            paginated: true,
            limit: 100,
            offset,
            alloc: false,
            count_zero: false,
            qs: String::new(),
        }
    }

    #[test]
    fn poisoned_store_still_serves_and_stores() {
        let cache = CollectionCache::new();
        let key = params(0).cache_key();
        cache.put(
            &key,
            1,
            vec![7u8; 64],
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        // Poison the store WHILE HELD, without mutating: the panic unwinds
        // through the guard and the mutex is poisoned from then on.
        let poisoned = catch_unwind(AssertUnwindSafe(|| {
            std::thread::scope(|s| {
                s.spawn(|| {
                    let _g = cache.inner.lock().unwrap();
                    panic!("simulated panic under the collection store guard");
                });
            });
        }));
        assert!(
            poisoned.is_err(),
            "precondition: the poisoning thread must panic"
        );
        // Pre-fix (`.lock().unwrap()`) BOTH of these panicked with "mutex is poisoned".
        assert!(
            cache.get(&key, 1).is_some(),
            "reads must survive a poisoned store"
        );
        let k2 = params(100).cache_key();
        cache.put(
            &k2,
            1,
            vec![8u8; 64],
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
        assert!(
            cache.inner.guard().entries.contains_key(&k2),
            "writes must survive a poisoned store"
        );
    }
}

#[cfg(test)]
mod stream_build {
    //! Memory queue item 3 (BRIEF, owner ruling 2026-11-14): the streaming
    //! stitcher feeds the group buffers straight into the incremental SHA1
    //! (Express body `ETag`) and the rolling 4 `MiB-member` gzip encoder — the
    //! whole raw body, the member copies and the gz concat never exist.

    use super::super::build::stream_feed;
    use super::super::build::CHUNK_KEEP_MAX_CAP;
    use super::super::build::CHUNK_POOL_MAX_BUFFERS;
    use super::super::build::CHUNK_POOL_MAX_BYTES;
    use super::*;
    use std::io::Write;
    use std::time::Duration;

    fn one_shot_gzip(raw: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
        e.write_all(raw).unwrap();
        e.finish().unwrap()
    }

    fn groups_of(chunks: &[&[u8]]) -> Vec<Vec<u8>> {
        chunks.iter().map(|c| c.to_vec()).collect()
    }

    #[test]
    fn stitch_produces_oracle_bytes_etag_and_gz() {
        // Groups hold `row,row,...`; the stitcher adds [ ] and the commas
        // between non-empty groups (empty groups are skipped entirely).
        let groups = groups_of(&[br#"{"a":1}"#, b"", br#"{"b":2},{"c":3}"#]);
        let oracle = br#"[{"a":1},{"b":2},{"c":3}]"#;
        let s = stream_feed(groups, 1, Some(3));
        match s {
            StreamedBody::Encoded {
                gz,
                etag,
                raw_len,
                members,
                total,
            } => {
                assert_eq!(raw_len, oracle.len());
                assert_eq!(total, Some(3));
                assert_eq!(members, 1);
                assert_eq!(
                    gunzip_bytes(&gz).unwrap(),
                    oracle,
                    "streamed gz must inflate to the oracle bytes"
                );
                assert_eq!(
                    etag,
                    body_etag(oracle),
                    "streamed etag must equal body_etag(oracle)"
                );
            }
            StreamedBody::Small { .. } => panic!("threshold 1 must yield the encoded arm"),
        }
    }

    #[test]
    fn threshold_edge_selects_small_vs_encoded_exactly() {
        // raw = "[ab,cd]" → 7 bytes.
        let mk = || groups_of(&[b"ab", b"cd"]);
        match stream_feed(mk(), 7, None) {
            StreamedBody::Encoded { raw_len, .. } => assert_eq!(
                raw_len, 7,
                "raw_len == threshold ⇒ encoded (matches put's >=)"
            ),
            StreamedBody::Small { .. } => panic!("raw_len == threshold must take the encoded arm"),
        }
        match stream_feed(mk(), 8, None) {
            StreamedBody::Small { raw, total } => {
                assert_eq!(raw, b"[ab,cd]");
                assert_eq!(total, None);
            }
            StreamedBody::Encoded { .. } => panic!("raw_len < threshold must keep raw"),
        }
    }

    #[test]
    fn single_member_is_byte_identical_to_one_shot_gzip() {
        // Same flate2 write encoder + level ⇒ identical bytes whether the
        // member is fed slice-by-slice (stream) or in one write (gzip_at).
        let chunks: Vec<String> = (0..500)
            .map(|i| format!("{{\"n\":{i},\"s\":\"{:0>40}\"}}", i * 7))
            .collect();
        let joined: Vec<&[u8]> = chunks.iter().map(String::as_bytes).collect();
        let oracle_str = format!("[{}]", chunks.join(","));
        let oracle = oracle_str.as_bytes();
        match stream_feed(groups_of(&joined), 1, None) {
            StreamedBody::Encoded { gz, .. } => assert_eq!(
                gz,
                one_shot_gzip(oracle),
                "single member must be byte-identical to one-shot gzip_at"
            ),
            StreamedBody::Small { .. } => panic!(),
        }
    }

    #[test]
    fn members_split_at_4mib_boundaries_with_no_trailing_empty() {
        const M: usize = 4 << 20;
        // raw = "[" + a*(M-2) + "]" → exactly 4 MiB ⇒ ONE member (no trailing
        // empty member after an exact boundary, matching raw.chunks(MEMBER)).
        match stream_feed(groups_of(&[vec![b'a'; M - 2].as_slice()]), 1, None) {
            StreamedBody::Encoded {
                gz,
                members,
                raw_len,
                ..
            } => {
                assert_eq!(raw_len, M);
                assert_eq!(
                    members, 1,
                    "exact member multiple must not emit a trailing empty member"
                );
                assert_eq!(gunzip_bytes(&gz).unwrap().len(), M);
            }
            StreamedBody::Small { .. } => panic!(),
        }
        // Two groups straddling the boundary: raw = 2M + 7 bytes ⇒ 3 members.
        let big = vec![b'a'; M - 1];
        let bigger = vec![b'b'; M + 5];
        let mut oracle = Vec::new();
        oracle.push(b'[');
        oracle.extend_from_slice(&big);
        oracle.push(b',');
        oracle.extend_from_slice(&bigger);
        oracle.push(b']');
        match stream_feed(vec![big, bigger], 1, None) {
            StreamedBody::Encoded {
                gz,
                members,
                raw_len,
                ..
            } => {
                assert_eq!(raw_len, oracle.len());
                assert_eq!(
                    members,
                    oracle.len().div_ceil(M),
                    "members must split at exact 4 MiB raw boundaries"
                );
                assert_eq!(
                    gunzip_bytes(&gz).unwrap(),
                    oracle,
                    "multi-member concat must inflate to the exact raw bytes"
                );
            }
            StreamedBody::Small { .. } => panic!(),
        }
    }

    #[test]
    fn empty_and_single_group_shapes() {
        match stream_feed(Vec::new(), 1, None) {
            StreamedBody::Encoded {
                gz,
                etag,
                raw_len,
                members,
                ..
            } => {
                assert_eq!(raw_len, 2);
                assert_eq!(members, 1);
                assert_eq!(gunzip_bytes(&gz).unwrap(), b"[]");
                assert_eq!(etag, body_etag(b"[]"));
            }
            StreamedBody::Small { .. } => panic!(),
        }
        // Empty groups with a generous threshold buffer the raw body (the
        // classic raw + lazy-gz storage shape).
        match stream_feed(vec![Vec::new()], 1 << 30, None) {
            StreamedBody::Small { raw, .. } => assert_eq!(raw, b"[]"),
            StreamedBody::Encoded { .. } => panic!(),
        }
    }

    #[tokio::test]
    async fn put_encoded_stores_gz_only_entry_with_identity_inflate() {
        let cache = CollectionCache::new();
        let unit = br#"{"card_id":"00000000-0000-0000-0000-000000000000","qty":1},"#;
        let mut raw = Vec::from(&b"["[..]);
        while raw.len() < 100_000 {
            raw.extend_from_slice(unit);
        }
        raw.pop(); // drop the trailing comma for valid JSON
        raw.push(b']');
        let gz = one_shot_gzip(&raw);
        let etag = body_etag(&raw);
        let e = cache.put_encoded(
            "k1",
            5i64,
            EncodedBody {
                gz: gz.clone(),
                etag: etag.clone(),
                raw_len: raw.len(),
            },
            StoreMeta {
                total: Some(9),
                cost: Duration::from_millis(10),
            },
        );
        assert!(e.raw.is_none(), "streamed large entry must not keep raw");
        assert_eq!(e.raw_len, raw.len());
        assert_eq!(e.etag, etag);
        assert_eq!(
            e.bytes(),
            gz.len() as u64,
            "budget counts only the stored encoding"
        );
        assert_eq!(gunzip_bytes(&gz).unwrap(), raw);
        // Identity client path inflates deterministically to the raw bytes.
        assert_eq!(&e.raw_body().await.unwrap()[..], &raw[..]);
        assert_eq!(
            cache.computes(),
            1,
            "put_encoded counts as one computed body"
        );
        // LRU budget accounting sees the gz bytes: budget for exactly one
        // entry ⇒ the second evicts the first.
        cache
            .max_bytes
            .store(gz.len() as u64 + 64, Ordering::Relaxed);
        let _e2 = cache.put_encoded(
            "k2",
            5i64,
            EncodedBody {
                gz: gz.clone(),
                etag: etag.clone(),
                raw_len: raw.len(),
            },
            StoreMeta {
                total: None,
                cost: Duration::from_millis(10),
            },
        );
        let inner = cache.inner.guard();
        assert!(
            !inner.entries.contains_key("k1"),
            "gz bytes must count toward eviction"
        );
        assert!(inner.entries.contains_key("k2"));
    }

    #[test]
    #[expect(
        clippy::assertions_on_constants,
        reason = "owner-bound guards: these asserts must fire when a memory-queue constant drifts past its pinned ceiling"
    )]
    fn owner_bounds_guards() {
        // BRIEF memory queue item 3 (owner ruling 2026-11-14): one full
        // build at a time; the arena holds at most one full-build set.
        assert_eq!(
            CollectionCache::new().builds.available_permits(),
            1,
            "one concurrent full build"
        );
        assert!(
            CHUNK_POOL_MAX_BYTES <= 32 << 20,
            "chunk pool must stay ≤ one full set (32 MiB), got {CHUNK_POOL_MAX_BYTES}"
        );
        assert!(
            CHUNK_POOL_MAX_BUFFERS <= 4,
            "chunk pool must hold ≤ one 4-worker build set, got {CHUNK_POOL_MAX_BUFFERS}"
        );
        assert!(CHUNK_KEEP_MAX_CAP <= 32 << 20);
    }
}
