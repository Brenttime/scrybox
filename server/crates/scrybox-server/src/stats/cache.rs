//! Response cache (utils/statsCache.js mirror): per-user current/last
//! bodies, the LRU + stale-while-revalidate bookkeeping, and the
//! single-flight state that keeps the five-query build off the hot path.

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use rusqlite::Connection;
use tokio::sync::OnceCell;
use tokio::sync::Semaphore;

use crate::collection::body_etag;
use crate::collection::gzip_bytes;
use crate::collection::wants_encoding;
use crate::db::DbPool;
use crate::poison::LockExt;

use super::jsnum::js_number_string;
use super::REFRESH_COOLDOWN;
use super::REFRESH_DEBOUNCE_TICKS;

const TTL: Duration = Duration::from_mins(5); // statsCache.js TTL_MS
const MAX_ENTRIES: usize = 500; // statsCache.js MAX_ENTRIES

struct StoreEntry {
    at: Instant,
    seq: u64, // insertion order (Map iteration order in Node)
    entry: Arc<StatsEntry>,
}

/// How long a superseded body may keep serving while its replacement is
/// rebuilt in the background (iter 12, stale-while-revalidate). OWNER RULING
/// (Brent, 2026-11-10): the /api/stats exception to hard rule 1 is bounded at
/// a MAX of 5 seconds of staleness — past that a request must see the exact
/// post-write body, so the entry is pinned to exactly 5 s (see the
/// `stale_grace_matches_owner_bound` test; raising this silently breaks rule
/// 1). A cold cache or an entry past this grace blocks and computes, exactly
/// like the old path.
const STALE_GRACE: Duration = Duration::from_secs(5);

/// Single-flight slot: concurrent misses on one cache key share a single
/// `build_body`. Node's statsCache has no such coalescing, but it does not
/// need one to be MATCHED — it just loses every stampede: one invalidation
/// (price sweep, collection edit) makes every in-flight dashboard request
/// run the full ~0.6 s computation on Node's single event loop. Serving N
/// waiters from one computation is what keeps the realistic (varied+writes)
/// bench honest instead of a regeneration storm.
type ComputeSlot = OnceCell<Result<Arc<StatsEntry>, String>>;

#[derive(Default)]
struct Inner {
    gens: HashMap<i64, u64>,
    store: HashMap<String, StoreEntry>,
    /// Most recently COMPUTED body per user (any key/rev). Backs the
    /// stale-while-revalidate path: a rev churn (write) never leaves the
    /// request path waiting on the ~0.6 s aggregate as long as a recent
    /// body exists. Insertion time drives the `STALE_GRACE` bound.
    latest: HashMap<i64, (Arc<StatsEntry>, Instant)>,
    seq: u64,
    inflight: HashMap<String, Arc<ComputeSlot>>,
    /// Background refresher bookkeeping (iter 13): last stats request per
    /// user — gates which users get a post-bump body pre-built.
    seen: HashMap<i64, Instant>,
    /// The (gen, rev) the current `latest` body was computed for; compared
    /// against the live counters to decide whether the SWR slot still
    /// represents the current DB state.
    latest_key: HashMap<i64, (u64, Option<String>)>,
    /// Debounce state: (gen, rev) under observation per user and the number
    /// of consecutive ticks it has been seen stable.
    observed: HashMap<i64, (u64, Option<String>, u8)>,
    /// Per-user backoff instant after a failed background pre-build.
    cooldown: HashMap<i64, Instant>,
}

pub(crate) struct StatsEntry {
    pub(super) raw: Bytes,
    /// Pre-gzipped body for clients that accept it; None when the raw body
    /// sits under the compression middleware's 1024-byte threshold.
    pub(super) gz: Option<Bytes>,
    pub(super) etag: String,
}

impl StatsEntry {
    pub(crate) fn new(raw: Bytes) -> Self {
        let gz = wants_encoding(Some("gzip"), "gzip", raw.len()).then(|| gzip_bytes(&raw));
        let etag = body_etag(&raw);
        Self { raw, gz, etag }
    }
    pub(crate) fn raw(&self) -> &Bytes {
        &self.raw
    }
    // `&Option<&Bytes>`-style ref_option rewrite would change the accessor
    // shape out-of-lane callers (stats_subs.rs) destructure, so it stays.
    #[expect(
        clippy::ref_option,
        reason = "out-of-lane caller clones the &Option<Bytes> directly"
    )]
    pub(crate) fn gz(&self) -> &Option<Bytes> {
        &self.gz
    }
    pub(crate) fn etag(&self) -> &str {
        &self.etag
    }
}

pub struct StatsCache {
    inner: Mutex<Inner>,
    /// Number of full bodies actually computed (test + observability).
    pub(super) computes: AtomicU64,
    /// Gate D iter-25: cold-recompute budget. Single-flight already caps
    /// ONE compute per key, but N distinct cold keys (rev-bump fan-out,
    /// fresh boot, refresher sweep) each spawned their own blocking build
    /// with no bound — the realistic peak-write-mix suspect. Same shape as
    /// the collection cache's `builds` (iter 15): the permit is held for
    /// the duration of ONE compute, acquired INSIDE the `OnceCell` init so
    /// same-key waiters never consume a permit.
    builds: Arc<Semaphore>,
}

/// Concurrent cold computes allowed across every stats key (request path,
/// SWR background rebuild, refresher, and the `stats_subs` legs share the
/// store AND this budget). Matches the collection cache's build budget.
const BUILD_BUDGET: usize = 2;

impl Default for StatsCache {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            computes: AtomicU64::new(0),
            builds: Arc::new(Semaphore::new(BUILD_BUDGET)),
        }
    }
}

/// The inflight half of the single-flight (see [`crate::flight`]): the
/// explicit finish only ran on the linear path; the paired
/// [`crate::flight::SlotGuard`] reclaims the slot key on the panic path too
/// (refresher tick, boot warm, SWR background rebuild, request path).
impl crate::flight::FlightCache for StatsCache {
    type Slot = ComputeSlot;
    fn flight_slot(&self, key: &str) -> Arc<Self::Slot> {
        self.slot(key)
    }
    fn flight_remove(&self, key: &str, slot: &Arc<Self::Slot>) {
        // INFALLIBLE: mutex poisoning only follows a panic while held; crashing on it is the deliberate policy
        if self
            .inner
            .lock()
            .expect("stats cache lock poisoned")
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

impl StatsCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// The coalescing slot for a key (created on first miss).
    fn slot(&self, key: &str) -> Arc<ComputeSlot> {
        let mut inner = self.inner.guard();
        Arc::clone(inner.inflight.entry(key.to_string()).or_default())
    }

    /// Drop a finished slot so the NEXT miss starts a fresh computation
    /// (the completed entry now lives in the store).
    fn finish(&self, key: &str) {
        self.inner.guard().inflight.remove(key);
    }

    /// Observability for the single-flight test and ops dashboards.
    pub fn computes(&self) -> u64 {
        self.computes.load(Ordering::Relaxed)
    }

    /// Bodies currently in the store (boot-warm gate test + observability):
    /// the observable proof that a warm ran (or, at boot, has not).
    pub fn store_len(&self) -> usize {
        self.inner.guard().store.len()
    }

    /// One compute slot (Gate D iter-25). Held INSIDE the `OnceCell` init,
    /// around the blocking build — waiters on the same key never take one.
    pub async fn build_permit(&self) -> tokio::sync::OwnedSemaphorePermit {
        // acquire() only fails on close(), which never happens here.
        Arc::clone(&self.builds)
            .acquire_owned()
            .await
            .expect("build semaphore")
    }

    /// Observability + budget guard tests.
    pub fn build_permits_available(&self) -> usize {
        self.builds.available_permits()
    }

    /// statsCache.bump(userId) — invalidate everything computed for a user.
    pub fn bump(&self, user_id: i64) {
        let mut inner = self.inner.guard();
        *inner.gens.entry(user_id).or_insert(0) += 1;
    }

    /// statsCache.keyFor: `${userId}|${gen || 0}|${rev ?? ''}|${name}`.
    pub(super) fn key_for(user_id: i64, gen: u64, rev: Option<&str>) -> String {
        StatsCache::key_named(user_id, gen, rev, "stats")
    }

    /// keyFor with an explicit cache name — the shape statsCache.js uses for
    /// every `cached(nameFn, ...)` route (`history:30d`, `networth`,
    /// `top-mover`). Same store, same gen: a bump invalidates every name for
    /// that user, exactly like the single shared Map in statsCache.js.
    pub(crate) fn key_named(user_id: i64, gen: u64, rev: Option<&str>, name: &str) -> String {
        format!("{user_id}|{gen}|{}|{name}", rev.unwrap_or(""))
    }

    /// Current gen for a user WITHOUT marking them active (the stats
    /// refresher pre-builds the `/stats` body only; a /stats/history request
    /// must not enroll a user in that background work). Public so the
    /// integration tests can observe the invalidateOnWrite bump directly,
    /// independent of the DB-revision component of the cache key.
    pub fn gen_of(&self, user_id: i64) -> u64 {
        *self.inner.guard().gens.get(&user_id).unwrap_or(&0)
    }

    /// statsCache.set for a NON-stats name: same store (Node's cache is one
    /// shared Map across all cached names), but never touches the
    /// stale-while-revalidate `latest` slot — that slot backs the `/stats`
    /// SWR path only; a sub-route body must never be served for `/stats`.
    pub(crate) fn set_named(&self, user_id: i64, key: String, entry: Arc<StatsEntry>) {
        let mut inner = self.inner.guard();
        if !inner.store.contains_key(&key) && inner.store.len() >= MAX_ENTRIES {
            let oldest = inner.store.values().min_by_key(|e| e.seq).map(|e| e.seq);
            if let Some(seq) = oldest {
                inner.store.retain(|_, v| v.seq != seq);
            }
        }
        inner.seq += 1;
        let seq = inner.seq;
        let _ = user_id;
        inner.store.insert(
            key,
            StoreEntry {
                at: Instant::now(),
                seq,
                entry,
            },
        );
    }

    pub(crate) fn get_entry(&self, key: &str) -> Option<Arc<StatsEntry>> {
        self.get(key)
    }

    /// The live data revision (statsCache.dataRevision), read off the pool.
    pub(crate) fn revision(pool: &DbPool) -> Option<String> {
        pool.get().ok().and_then(|c| StatsCache::db_revision(&c))
    }

    /// `db_revision` on an already-held connection.
    pub(crate) fn revision_of(conn: &Connection) -> Option<String> {
        StatsCache::db_revision(conn)
    }

    // --- background refresher support (iter 13) -----------------------------

    /// Record a stats request for `user_id` and return its current gen.
    /// (The request path's key resolution is the only thing that marks a
    /// user "active" for the refresher — mirrors Node doing work only for
    /// users who asked.)
    pub(super) fn touch(&self, user_id: i64) -> u64 {
        let mut inner = self.inner.guard();
        inner.seen.insert(user_id, Instant::now());
        inner.gens.get(&user_id).copied().unwrap_or(0)
    }

    /// Users whose last stats request is within `window`.
    pub(super) fn active_users(&self, window: Duration) -> Vec<i64> {
        let now = Instant::now();
        self.inner
            .guard()
            .seen
            .iter()
            .filter(|(_, at)| now.duration_since(**at) <= window)
            .map(|(u, _)| *u)
            .collect()
    }

    /// Decide whether `user_id` needs a background pre-build for the CURRENT
    /// (gen, rev), applying the stability debounce. Returns the cache key to
    /// build when it is due. The debounce requires the same (gen, rev) on
    /// `REFRESH_DEBOUNCE_TICKS` consecutive observations, so a request that
    /// follows a write immediately still sees `miss` (Node answers `miss`
    /// in that window too) and edit+revert pairs do not fan out builds.
    pub(super) fn refresh_due(&self, user_id: i64, rev: Option<&str>) -> Option<String> {
        let mut inner = self.inner.guard();
        if inner
            .cooldown
            .get(&user_id)
            .is_some_and(|at| Instant::now().duration_since(*at) < REFRESH_COOLDOWN)
        {
            return None;
        }
        let gen = inner.gens.get(&user_id).copied().unwrap_or(0);
        let key = StatsCache::key_for(user_id, gen, rev);
        if inner
            .store
            .get(&key)
            .is_some_and(|e| Instant::now().duration_since(e.at) <= TTL)
        {
            inner.observed.remove(&user_id);
            return None;
        }
        let cur = (gen, rev.map(str::to_string));
        // The SWR slot already holds the CURRENT body and is inside the
        // grace: request-path SWR (with its slot-shared background build)
        // covers this case; pre-building would duplicate the work.
        let swr_covers = inner
            .latest_key
            .get(&user_id)
            .zip(inner.latest.get(&user_id).map(|(_, at)| *at))
            .is_some_and(|((g, r), at)| {
                *g == cur.0 && *r == cur.1 && Instant::now().duration_since(at) <= STALE_GRACE
            });
        if swr_covers {
            inner.observed.remove(&user_id);
            return None;
        }
        let mut due = false;
        let prev_n = match inner.observed.get(&user_id) {
            Some((g, r, n)) if *g == cur.0 && *r == cur.1 => {
                due = *n + 1 >= REFRESH_DEBOUNCE_TICKS;
                *n
            }
            _ => 0,
        };
        inner.observed.insert(user_id, (cur.0, cur.1, prev_n + 1));
        if !due || inner.inflight.contains_key(&key) {
            return None;
        }
        Some(key)
    }

    pub(super) fn refresh_failed(&self, user_id: i64) {
        self.inner.guard().cooldown.insert(user_id, Instant::now());
    }

    /// statsCache.get: TTL-bound hit, expired entries dropped on probe.
    pub(super) fn get(&self, key: &str) -> Option<Arc<StatsEntry>> {
        let mut inner = self.inner.guard();
        let hit = inner.store.get(key)?;
        if Instant::now().duration_since(hit.at) > TTL {
            inner.store.remove(key);
            return None;
        }
        Some(Arc::clone(&hit.entry))
    }

    /// statsCache.set: evict the oldest-inserted entry when full. Re-setting
    /// a live key keeps its original insertion slot (JS Map semantics), which
    /// the stored `seq` preserves. Also records the entry as the user's
    /// newest computed body for the stale-while-revalidate path.
    pub(super) fn set(&self, user_id: i64, key: String, entry: Arc<StatsEntry>) {
        let mut inner = self.inner.guard();
        if !inner.store.contains_key(&key) && inner.store.len() >= MAX_ENTRIES {
            let oldest = inner.store.values().min_by_key(|e| e.seq).map(|e| e.seq);
            if let Some(seq) = oldest {
                inner.store.retain(|_, v| v.seq != seq);
            }
        }
        inner.seq += 1;
        let seq = inner.seq;
        inner
            .latest
            .insert(user_id, (Arc::clone(&entry), Instant::now()));
        inner.latest_key.insert(user_id, parse_key_parts(&key));
        inner.store.insert(
            key,
            StoreEntry {
                at: Instant::now(),
                seq,
                entry,
            },
        );
    }

    /// Stale-while-revalidate lookup (iter 12): the user's most recently
    /// computed body, if computed within `STALE_GRACE`. Returned while a
    /// background rebuild of the current key is in flight, so writes never
    /// put the ~0.6 s aggregate on a request's critical path.
    pub(crate) fn stale_for(&self, user_id: i64) -> Option<Arc<StatsEntry>> {
        let inner = self.inner.guard();
        let (entry, at) = inner.latest.get(&user_id)?;
        (at.elapsed() <= STALE_GRACE).then(|| Arc::clone(entry))
    }

    /// statsCache.dbRevision: one read of the three counters, rendered
    /// `${c ?? '-'}.${d ?? '-'}.${a ?? '-'}`; None when the row is missing or
    /// the query errors (Node's `catch { return null }`) — the key then uses
    /// the empty revision segment.
    pub(super) fn db_revision(conn: &Connection) -> Option<String> {
        let mut stmt = conn
            .prepare_cached(
                "SELECT (SELECT revision FROM collection_read_revision WHERE id = 1) AS c,\n             (SELECT revision FROM deck_list_revision WHERE id = 1) AS d,\n             (SELECT revision FROM stats_aux_revision WHERE id = 1) AS a",
            )
            .ok()?;
        let mut rows = stmt.query([]).ok()?;
        let row = rows.next().ok()??;
        let part = |i: usize| match row.get_ref(i).ok()? {
            rusqlite::types::ValueRef::Null => Some("-".to_string()),
            rusqlite::types::ValueRef::Integer(v) => Some(v.to_string()),
            rusqlite::types::ValueRef::Real(f) => Some(js_number_string(f)),
            _ => None,
        };
        Some(format!("{}.{}.{}", part(0)?, part(1)?, part(2)?))
    }
}

/// Inverse of `key_for`: the (gen, rev) encoded in a cache key. The rev
/// itself contains '|' (it is the `c|d|a` triple), so only the leading
/// fields and the trailing route name are fixed-position.
fn parse_key_parts(key: &str) -> (u64, Option<String>) {
    let mut it = key.split('|');
    let _uid = it.next();
    let gen = it.next().and_then(|g| g.parse().ok()).unwrap_or(0);
    let mut rev_parts: Vec<&str> = it.collect();
    rev_parts.pop(); // trailing "stats"
    let rev = rev_parts.join("|");
    (gen, if rev.is_empty() { None } else { Some(rev) })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod store_tests {
    use super::*;

    fn entry(tag: &str) -> Arc<StatsEntry> {
        Arc::new(StatsEntry {
            raw: Bytes::from(tag.to_string()),
            gz: None,
            etag: format!("W/\"{tag}\""),
        })
    }

    #[test]
    fn stale_grace_matches_owner_bound() {
        // Owner ruling (Brent, 2026-11-10): the stats SWR exception to
        // hard rule 1 is bounded at 5 s max staleness. Any other value is a
        // rule-1 violation; this test is the tripwire.
        assert_eq!(STALE_GRACE, Duration::from_secs(5));
    }

    #[test]
    fn stale_for_returns_the_newest_computed_body_after_a_key_change() {
        let cache = StatsCache::new();
        let e1 = entry("b1");
        cache.set(2, StatsCache::key_for(2, 0, Some("1.1.1")), Arc::clone(&e1));
        // A write bumps the rev counter → the NEXT request's key misses…
        assert!(cache
            .get(&StatsCache::key_for(2, 0, Some("1.2.1")))
            .is_none());
        // …but SWR still has the recent body to serve while it rebuilds.
        let stale = cache.stale_for(2).expect("recent body available");
        assert!(Arc::ptr_eq(&stale, &e1));
    }

    #[test]
    fn stale_for_is_none_when_cold_or_past_grace() {
        let cache = StatsCache::new();
        assert!(
            cache.stale_for(2).is_none(),
            "cold cache must block-and-compute"
        );
        cache.set(2, StatsCache::key_for(2, 0, Some("1.1.1")), entry("b1"));
        assert!(cache.stale_for(2).is_some());
        // Age the newest body past the grace window: stale is no longer
        // servable (Node would never be staler than its own rebuild).
        cache.inner.guard().latest.insert(
            2,
            (
                entry("b1"),
                Instant::now()
                    .checked_sub(STALE_GRACE + Duration::from_secs(1))
                    .expect("test instant is far enough past the clock base"),
            ),
        );
        assert!(cache.stale_for(2).is_none());
    }

    #[test]
    fn stale_body_survives_store_eviction_within_grace() {
        // write-mix churn fills the store with dead rev keys; the newest
        // body must stay servable regardless (bounded by STALE_GRACE).
        let cache = StatsCache::new();
        let keep = entry("b1");
        cache.set(2, "u|0|old|stats".into(), Arc::clone(&keep));
        for i in 0..(MAX_ENTRIES + 10) {
            cache.set(2, format!("u|0|{i}|stats"), entry("filler"));
        }
        assert!(
            cache.get("u|0|old|stats").is_none(),
            "old key evicted from the store"
        );
        // The last set replaced `latest` with filler — that is the entry SWR
        // serves (it is the newest COMPUTED body, matching the DB at its
        // compute time); the point is it is Some, not None.
        assert!(cache.stale_for(2).is_some());
    }
}

#[cfg(test)]
mod poison_m2 {
    //! REVIEW-errors-maint M2 (lane-A remainder): the stats cache's store
    //! (gens/seen/inflight/cooldown maps) locks through `crate::poison::LockExt`;
    //! a poisoning panic must not take down cache-gen bumping for every user.
    use super::*;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    #[test]
    fn poisoned_store_still_bumps_touches_and_reads() {
        let c = StatsCache::new();
        c.bump(7);
        assert_eq!(c.gen_of(7), 1, "baseline gen before poisoning");
        let poisoned = catch_unwind(AssertUnwindSafe(|| {
            std::thread::scope(|s| {
                s.spawn(|| {
                    let _g = c.inner.lock().unwrap();
                    panic!("simulated panic under the stats store guard");
                });
            });
        }));
        assert!(
            poisoned.is_err(),
            "precondition: the poisoning thread must panic"
        );
        // Pre-fix (`.lock().unwrap()`) ALL of these panicked with "mutex is poisoned".
        c.bump(7);
        assert_eq!(c.gen_of(7), 2, "bump must survive a poisoned store");
        assert_eq!(c.touch(7), 2, "touch must survive a poisoned store");
        assert_eq!(
            c.active_users(Duration::from_secs(60)),
            vec![7],
            "active set survives"
        );
    }
}
