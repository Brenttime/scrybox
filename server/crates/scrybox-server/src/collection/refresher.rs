//! Background generation refresher (debounced revision poller + pre-warm
//! fan-out), the idle-heap trim timer and the glibc allocator tuning.

use std::sync::Arc;
use std::time::Duration;

use crate::db::DbPool;
use crate::AppState;

use super::cache::slot_key;
use super::cache::CacheEntry;
use super::cache::CollectionCache;
use super::cache::RevPair;
use super::cache::DECK_MISSING;
use super::cache::PREWARM_GEN_BUDGET_MS;
use super::cache::REFRESH_ACTIVE;
use super::cache::REFRESH_DEBOUNCE_TICKS;
use super::cache::REFRESH_TICK;
use super::params::CollectionParams;

/// glibc holds freed multi-MB blocks in its arenas (dynamic mmap threshold
/// climbs to 32 MB, and `free` only trims the heap top), so a run that
/// repeatedly rebuilds the ~27 MB full-collection body ratchets RSS upward
/// even when the cache map holds only a few live bodies (iter-15: ~3 GB
/// against a live set well under 1 GB). Three levers, set once at boot
/// (memory queue item 2 / review `MEMORY.md` #4, owner ruling 2026-11-13
/// 20:25): allocations ≥ `ALLOC_MMAP_THRESHOLD_BYTES` always go through mmap
/// (munmapped on free — covers the 27-32 MB full-collection bodies, gz
/// members and the 32 MB chunk-pool buffers, which at the old 64 MB ceiling
/// lived in the brk/arena heap and fragmented it — the 224 MB `[heap]`
/// region in `MEMORY.md`'s a2mmap0 sample); the trim threshold is pinned so
/// `malloc_trim` can return the rest; and the arena count defaults to
/// `ARENA_MAX_DEFAULT` IN CODE so the win no longer depends on the launcher
/// exporting `MALLOC_ARENA_MAX` (an explicit, valid env value still wins —
/// it is glibc's own boot-time setting and the operator's intent).
pub fn tune_allocator() {
    #[cfg(target_env = "gnu")]
    {
        #[expect(
            clippy::multiple_unsafe_ops_per_block,
            reason = "three independent mallopt knobs, all set together once at boot"
        )]
        // SAFETY: mallopt is safe to call at runtime for these M_* commands;
        // each call sets one independent glibc allocator knob to a constant,
        // in-range value, and glibc serialises mallopt internally.
        unsafe {
            libc::mallopt(libc::M_MMAP_THRESHOLD, ALLOC_MMAP_THRESHOLD_BYTES);
            libc::mallopt(libc::M_TRIM_THRESHOLD, 1 << 20);
            if arena_max_from_env().is_none() {
                libc::mallopt(libc::M_ARENA_MAX, ARENA_MAX_DEFAULT);
            }
        }
    }
}

/// Owner-bound 4-8 MB (`MEMORY.md` #4: measured with no speed cost; the mmap/
/// munmap per 27 MB build adds ~1 ms, negligible against the build cost).
/// 8 MB keeps sub-body-sized working sets (search pages, chunk pieces)
/// arena-side while every full build lands in mmap'd, free()-returned pages.
pub(crate) const ALLOC_MMAP_THRESHOLD_BYTES: libc::c_int = 8 << 20;
/// Matches the `MALLOC_ARENA_MAX`=2 both lanes already run (`MEMORY.md` #1:
/// the single biggest env lever, −345 MB peak on this 4-core box).
pub(crate) const ARENA_MAX_DEFAULT: libc::c_int = 2;

/// `MALLOC_ARENA_MAX` honoured when set to a positive integer (glibc reads
/// it itself at boot; the in-code default must not silently override an
/// operator's value). Garbage/0/negative/unset → None → apply the default.
fn arena_max_from_env() -> Option<libc::c_int> {
    std::env::var("MALLOC_ARENA_MAX")
        .ok()?
        .trim()
        .parse::<libc::c_int>()
        .ok()
        .filter(|v| *v > 0)
}

/// Idle-heap return (`MEMORY.md` #4): trim used to run ONLY when a prune or
/// eviction freed ≥ `TRIM_DIRTY_BYTES` (64 MB), so during quiet periods the
/// freed multi-MB blocks just sat in the arenas — `MEMORY.md` measured settle
/// stuck at 388-443 MB because the trim never fired. This timer trims every
/// 30 s while NEITHER cache has produced a body (both `computes` counters
/// unchanged), i.e. only when no request-path compute is in flight or just
/// landed; a full `malloc_trim` costs well under a ms at these heap sizes
/// (iter-24 measurement), so a quiet 2 s poll is the whole cost.
const IDLE_TRIM_TICK: Duration = Duration::from_secs(2);
const IDLE_TRIM_QUIET_TICKS: u32 = 15;

pub fn spawn_idle_trim_timer(state: &AppState) {
    let collection = Arc::clone(&state.collection_cache);
    let search = Arc::clone(&state.search_cache);
    tune_allocator(); // idempotent; runs even when the collection/search groups are off
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(IDLE_TRIM_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last: Option<(u64, u64)> = None;
        let mut quiet_ticks: u32 = 0;
        loop {
            tick.tick().await;
            if idle_trim_due(
                &mut last,
                (collection.computes(), search.computes()),
                &mut quiet_ticks,
            ) {
                trim_heap();
            }
        }
    });
}

/// Decision core of `spawn_idle_trim_timer`, pure for testing: returns true
/// once per `IDLE_TRIM_QUIET_TICKS` consecutive ticks during which the
/// computes pair was unchanged, resetting the streak whenever it fires or
/// the counters move.
fn idle_trim_due(last: &mut Option<(u64, u64)>, now: (u64, u64), quiet_ticks: &mut u32) -> bool {
    if *last == Some(now) {
        *quiet_ticks = quiet_ticks.saturating_add(1);
    } else {
        *last = Some(now);
        *quiet_ticks = 0;
    }
    if *quiet_ticks >= IDLE_TRIM_QUIET_TICKS {
        *quiet_ticks = 0;
        true
    } else {
        false
    }
}

/// Return free heap pages to the OS. Runs on the refresher timer only
/// (never a serving thread); armed by `put` freeing ≥ `TRIM_DIRTY_BYTES`.
pub(crate) fn trim_heap() {
    #[cfg(target_env = "gnu")]
    {
        // SAFETY: malloc_trim(0) is safe from any thread at any time; glibc
        // serialises it internally and it only releases unused heap pages.
        unsafe {
            libc::malloc_trim(0);
        }
    }
}

/// Background pre-warm (iter 14, owner hint): poll the `collection_read_revision`
/// counter and, after a bump settles, pre-build the current body for every
/// recently-requested shape through the SAME single-flight slot and build
/// semaphore as the request path. Requests landing after an invalidation are
/// then answered from the cache instead of waiting on a ~400 ms (full shape)
/// blocking build. Bodies are produced by the streaming build
/// (`build_and_store` → `build_body_stream`), so the refresher takes the
/// same path, and this cannot change any response — strict parity is preserved
/// (unlike the stats route's bounded-SWR exception, this route needs none).
///
/// Costs are bounded: only shapes requested within `REFRESH_ACTIVE`, only
/// shapes whose last build cost ≥ the cost gate (cheap shapes rebuild
/// lazily — unbudgeted fan-out of 50+ cheap shapes per write-mix tick
/// starved the request path and ballooned RSS, iter-15 fix), at most
/// `PREWARM_GEN_BUDGET_MS` of estimated build time per settled revision, only
/// after the revision has been observed stable for `REFRESH_DEBOUNCE_TICKS`
/// ticks (edit+revert write-mix pairs must not fan out builds for
/// intermediate states), a failed pre-build backs off per key for
/// `REFRESH_COOLDOWN`, and concurrent builds never exceed the cross-key
/// semaphore the request path already enforces.
pub fn spawn_refresher(state: &AppState) {
    let Some(pool) = state.db.clone() else { return };
    let cache = Arc::clone(&state.collection_cache);
    let min_cost_ms = state.prewarm_min_cost_ms;
    tune_allocator();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(REFRESH_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut debounce = RevisionDebounce::default();
        loop {
            tick.tick().await;
            // Heap hygiene: a big prune/eviction above arms the flag; the
            // trim runs here on the timer, never on a serving thread.
            if cache.take_trim() {
                trim_heap();
            }
            let active = cache.prewarm_keys(REFRESH_ACTIVE, min_cost_ms, PREWARM_GEN_BUDGET_MS);
            if active.is_empty() {
                continue;
            }
            let Ok((rev, deck_rev)) = tick_revisions(&pool).await else {
                return; // runtime shutting down
            };
            let Some(rev) = rev else {
                debounce.reset();
                continue;
            };
            let observed = (rev, deck_rev.unwrap_or(DECK_MISSING));
            if !debounce.note(observed) {
                continue;
            }
            let mut retry_next_tick = false;
            for (key, p) in active {
                let rp = RevPair::for_shape(&p, Some(rev), deck_rev);
                if cache.is_current(&key, rp) || cache.on_cooldown(&key) {
                    continue;
                }
                retry_next_tick |= prewarm_shape(&cache, &pool, &key, p, rp);
            }
            if !retry_next_tick {
                debounce.mark_built(observed);
            }
        }
    });
}

/// Debounce state of the revision poller: the fan-out fires only once a
/// revision has been observed stable for `REFRESH_DEBOUNCE_TICKS` ticks and
/// has not been built yet.
#[derive(Default)]
struct RevisionDebounce {
    last_observed: Option<(i64, i64)>,
    stable_ticks: u8,
    built_rev: Option<(i64, i64)>,
}

impl RevisionDebounce {
    /// True when `observed` is settled (stable long enough, not yet built).
    fn note(&mut self, observed: (i64, i64)) -> bool {
        if self.built_rev == Some(observed) {
            return false;
        }
        if self.last_observed == Some(observed) {
            self.stable_ticks = self.stable_ticks.saturating_add(1);
        } else {
            self.last_observed = Some(observed);
            self.stable_ticks = 1;
        }
        self.stable_ticks >= REFRESH_DEBOUNCE_TICKS
    }
    /// Forget the debounce after a tick with no collection counter at all.
    fn reset(&mut self) {
        self.last_observed = None;
        self.stable_ticks = 0;
    }
    fn mark_built(&mut self, observed: (i64, i64)) {
        self.built_rev = Some(observed);
    }
}

/// One revision read per tick (both counters on one connection), kept off
/// the runtime workers. `Err` = the runtime is shutting down.
async fn tick_revisions(
    pool: &Arc<DbPool>,
) -> Result<(Option<i64>, Option<i64>), tokio::task::JoinError> {
    let pool2 = Arc::clone(pool);
    let read = tokio::task::spawn_blocking(move || {
        pool2.get().ok().map(|c| {
            (
                crate::db::current_revision(&c).ok().flatten(),
                crate::db::current_deck_revision(&c).ok().flatten(),
            )
        })
    })
    .await?;
    Ok(read.unwrap_or((None, None)))
}

/// Fan out one pre-warm build for `key`, sharing the coalescing slot with
/// any concurrent request-path miss on the same (key, rev) pair (`slot_key`,
/// review 2026-11-13 H1). Returns true when a build for THIS revision is
/// already in flight (request path or an earlier tick) — it lands shortly
/// and the poller retries next tick; old-revision in-flights have their own
/// slot key and no longer mask this one (H1).
fn prewarm_shape(
    cache: &Arc<CollectionCache>,
    pool: &Arc<DbPool>,
    key: &str,
    p: CollectionParams,
    rp: RevPair,
) -> bool {
    let skey = slot_key(key, rp);
    if cache.inflight_contains(&skey) {
        return true;
    }
    let (slot, guard) = crate::flight::slot_guarded(cache, &skey);
    let cache2 = Arc::clone(cache);
    let pool3 = Arc::clone(pool);
    let key2 = key.to_string();
    tokio::spawn(async move {
        let init_cache = Arc::clone(&cache2);
        let init_pool = Arc::clone(&pool3);
        let init_key = key2.clone();
        let init = move || async move {
            let _permit = init_cache.build_permit().await;
            let r = tokio::task::spawn_blocking(move || -> Result<Arc<CacheEntry>, String> {
                init_cache.build_and_store(&init_pool, &p, &init_key, rp)
            })
            .await
            .map_err(|e| format!("collection refresh join: {e}"))?;
            Ok(r)
        };
        // Shared with any concurrent request-path miss on the same key:
        // whoever gets here first computes, everyone else awaits the same
        // OnceCell. (Type annotation pins the nested Result like the
        // request-path call in `handle`.)
        let res: Result<&Result<Arc<CacheEntry>, String>, String> =
            slot.get_or_try_init(init).await;
        let error = match res {
            Ok(Ok(_)) => None,
            Ok(Err(e)) => Some(e.clone()),
            Err(e) => Some(e),
        };
        if let Some(error) = error {
            tracing::warn!(error = %error, "collection refresher build failed");
            cache2.refresh_failed(&key2);
        }
        drop(guard);
    });
    false
}

#[cfg(test)]
mod alloc_tune {
    //! Memory queue item 2 (`MEMORY.md` #4): `tune_allocator`'s glibc levers
    //! and the idle-trim timer's decision core.

    use super::{
        arena_max_from_env, idle_trim_due, ALLOC_MMAP_THRESHOLD_BYTES, ARENA_MAX_DEFAULT,
        IDLE_TRIM_QUIET_TICKS,
    };

    #[test]
    fn mmap_threshold_and_arena_cap_within_owner_bounds() {
        // Owner ruling 2026-11-13 20:25: mmap threshold 4-8 MB, arena cap 2
        // (the value both lanes already export). Guards against a silent
        // re-bump back to the old 64 MB that left a 224 MB [heap] region.
        assert!((4 << 20..=8 << 20).contains(&ALLOC_MMAP_THRESHOLD_BYTES));
        assert_eq!(ARENA_MAX_DEFAULT, 2);
    }

    #[test]
    fn arena_max_env_override() {
        // Single test owns MALLOC_ARENA_MAX (env is process-global; no
        // sibling test touches it). Explicit valid value wins over the
        // in-code default; garbage must fall through to the default.
        std::env::set_var("MALLOC_ARENA_MAX", "8");
        assert_eq!(arena_max_from_env(), Some(8));
        std::env::set_var("MALLOC_ARENA_MAX", " 3 ");
        assert_eq!(arena_max_from_env(), Some(3), "value is trimmed");
        std::env::set_var("MALLOC_ARENA_MAX", "0");
        assert_eq!(arena_max_from_env(), None, "0 is nonsense, use the default");
        std::env::set_var("MALLOC_ARENA_MAX", "-1");
        assert_eq!(arena_max_from_env(), None);
        std::env::set_var("MALLOC_ARENA_MAX", "abc");
        assert_eq!(arena_max_from_env(), None);
        std::env::remove_var("MALLOC_ARENA_MAX");
        assert_eq!(
            arena_max_from_env(),
            None,
            "unset -> in-code default applies"
        );
    }

    #[test]
    fn idle_trim_fires_only_after_the_quiet_window() {
        let mut last = None;
        let mut q = 0;
        // Activity on either counter keeps resetting: never trim mid-traffic.
        for i in 0..(IDLE_TRIM_QUIET_TICKS * 2) {
            let now = (u64::from(i) / 3, 0);
            assert!(
                !idle_trim_due(&mut last, now, &mut q),
                "moving counters must not trim (tick {i})"
            );
        }
        // Fully idle: fires exactly once per window, not every tick.
        let mut fired = 0;
        for _ in 0..=(IDLE_TRIM_QUIET_TICKS * 2) {
            if idle_trim_due(&mut last, (99, 99), &mut q) {
                fired += 1;
            }
        }
        assert_eq!(fired, 2, "one trim per {IDLE_TRIM_QUIET_TICKS}-tick window");
        // A compute immediately after a trim re-arms the full window.
        assert!(!idle_trim_due(&mut last, (99, 100), &mut q));
    }
}
