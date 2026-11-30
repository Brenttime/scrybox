//! Blocking compute (the five queries + body render), the debounced
//! background refresher, and the boot-warm prebuild.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use bytes::Bytes;
use tokio::sync::OnceCell;

use crate::collection::body_etag;
use crate::collection::gzip_bytes;
use crate::collection::wants_encoding;
use crate::db::DbPool;
use crate::AppState;

use super::cache::StatsCache;
use super::cache::StatsEntry;
use super::query::build_body;
use super::REFRESH_ACTIVE;
use super::REFRESH_TICK;

/// One cache entry computed on a blocking thread: run the five queries,
/// render the body, stamp the `ETag`, pre-gzip for the `Accept-Encoding` branch
/// (the compression middleware's 1024-byte threshold lives in
/// `wants_encoding`), store under `key` + record as the user's newest body.
pub(super) fn compute_and_store(
    cache: &Arc<StatsCache>,
    pool: &DbPool,
    user_id: i64,
    key: String,
) -> Result<Arc<StatsEntry>, String> {
    let t_build = std::time::Instant::now();
    let raw = build_body(pool, user_id)?;
    let raw = Bytes::from(raw);
    let etag = body_etag(&raw);
    let gz = wants_encoding(Some("gzip"), "gzip", raw.len()).then(|| gzip_bytes(&raw));
    let entry = Arc::new(StatsEntry { raw, gz, etag });
    cache.set(user_id, key, Arc::clone(&entry));
    cache.computes.fetch_add(1, Ordering::Relaxed);
    tracing::info!(
        user_id,
        elapsed_ms = t_build.elapsed().as_secs_f64() * 1000.0,
        "stats build"
    );
    Ok(entry)
}

/// Background refresher (owner ruling, iter 12 note #1 / iter 13): poll the
/// revision counter and pre-build the current body for recently-active
/// users after a bump, so requests landing in the post-write window are
/// either answered from the store or from a fresh SWR slot — never from the
/// blocking compute path. This only ever makes served bodies FRESHER: the
/// store receives an exact-for-current-rev entry earlier than the
/// request-path build would; the 5 s stale-while-revalidate bound is
/// untouched, staleness is never widened.
///
/// Costs are bounded the way Node's own work is: only users who requested
/// stats within `REFRESH_ACTIVE` get a build, only after the (gen, rev) has
/// been observed stable for `REFRESH_DEBOUNCE_TICKS` ticks (so in-flight edit
/// +revert pairs do not fan out builds and the immediate post-write request
/// stays a deterministic `miss`, matching what Node answers in that window),
/// and a failed pre-build backs off for `REFRESH_COOLDOWN`. The build runs
/// through the SAME single-flight slot as the request path, so a bump that
/// is already being rebuilt by a request never double-computes.
pub fn spawn_refresher(state: &AppState) {
    let Some(pool) = state.db.clone() else { return };
    let cache = Arc::clone(&state.stats_cache);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(REFRESH_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let users = cache.active_users(REFRESH_ACTIVE);
            if users.is_empty() {
                continue;
            }
            // One revision read per tick, kept off the runtime workers.
            let pool2 = Arc::clone(&pool);
            // runtime shutting down: skip the tick.
            let Ok(rev) = tokio::task::spawn_blocking(move || {
                pool2.get().ok().and_then(|c| StatsCache::db_revision(&c))
            })
            .await
            else {
                continue;
            };
            for user_id in users {
                let Some(key) = cache.refresh_due(user_id, rev.as_deref()) else {
                    continue;
                };
                let (slot, guard) = crate::flight::slot_guarded(&cache, &key);
                tokio::spawn(run_refresher_build(
                    RefresherBuild {
                        cache: Arc::clone(&cache),
                        pool: Arc::clone(&pool),
                        slot,
                        guard,
                    },
                    user_id,
                    key,
                ));
            }
        }
    });
}

/// Everything one debounced pre-build needs beyond the user/key pair:
/// the shared cache/pool, the single-flight slot it settles, and the
/// flight guard that keeps the slot exclusive while the build runs.
struct RefresherBuild {
    cache: Arc<StatsCache>,
    pool: Arc<DbPool>,
    slot: Arc<OnceCell<Result<Arc<StatsEntry>, String>>>,
    guard: crate::flight::SlotGuard<StatsCache>,
}

/// One debounced pre-build for a single user: join the request-path
/// single-flight slot for `key`, then settle the backoff on failure. The
/// build runs on the blocking pool through the same budget as requests.
async fn run_refresher_build(job: RefresherBuild, user_id: i64, key: String) {
    let RefresherBuild {
        cache,
        pool,
        slot,
        guard,
    } = job;
    let init_key = key.clone();
    let init_cache = Arc::clone(&cache);
    let init_pool = Arc::clone(&pool);
    let init = move || async move {
        let c = Arc::clone(&init_cache);
        let p = Arc::clone(&init_pool);
        let k = init_key.clone();
        // Budget-gated compute (iter 25): the refresher
        // sweep shares the request path's build budget.
        let _permit = c.build_permit().await;
        // get_or_try_init nests: the stored value is the
        // compute Result; the outer Err carries a JoinError
        // (same shape as the request-path init below).
        tokio::task::spawn_blocking(move || compute_and_store(&c, &p, user_id, k))
            .await
            .map_err(|e| format!("refresh join: {e}"))
    };
    // A compute failure lands as Ok(Err(..)) (the error is
    // the stored value) or Err(JoinError); both must engage
    // the backoff or the poller retries every tick.
    let failure = match slot.get_or_try_init(init).await {
        Ok(Ok(_)) => None,
        Ok(Err(e)) => Some(e.clone()),
        Err(e) => Some(e),
    };
    if let Some(e) = failure {
        tracing::warn!(user_id, error = %e, "stats refresher build failed");
        cache.refresh_failed(user_id);
    }
    drop(guard);
}

/// Boot warm (iter-58 cold-start attribution): pre-build the `/stats` body
/// for a bounded set of users at process start. Measurement: single-shot cold
/// compute is 573 ms (matches Node's ~0.6 s aggregate), but the cold-start
/// storm probe records ~1360 ms — the extra ~800 ms is the build queueing
/// behind the simultaneous first-200 storm on the other hot routes (4 cores;
/// the 27MB `collection_full` response alone pins a gzip thread). A body built
/// at boot takes the first real client off the compute path entirely, exactly
/// like the collection prewarm this complements. Costs are bounded the same
/// way: at most `BOOT_WARM_MAX_USERS` serial builds on blocking threads, keys
/// exact-for-current-rev (a write that lands mid-warm bumps gen/rev and the
/// request simply recomputes), builds go through the request-path
/// single-flight slot (a request already building the key is joined, never
/// double-computed), and `SCRYBOX_STATS_PREWARM=0` restores the pure-lazy
/// shape (see `BootWarmMode` for the third, traffic-gated default).
const BOOT_WARM_MAX_USERS: usize = 4;

/// When the boot warm runs (memory queue item 6, MEMORY.md #9). The gate
/// exists because the warm is the ONLY eager boot-path work left after
/// cvscan went opt-in (iter-23) and the pool page-cache right-sizing
/// (iter-78): up to 4 serial stats-body builds + a scratch pool open at
/// boot, which pins the pre-traffic `VmHWM` above Gate D's <66 MB idle floor.
#[derive(PartialEq, Eq, Debug)]
pub enum BootWarmMode {
    /// Iter-58 shape: warm at boot, before any traffic.
    Eager,
    /// New default: park on `AppState::wait_traffic()` — the first REAL
    /// (non-health) request starts the warm; an idle (health-probed-only)
    /// process never pays the HWM. First-hit cost: the first client is
    /// served by the normal request path (single-flight shared with the
    /// warm), later requests hit the warmed store — bounded by
    /// `BOOT_WARM_MAX_USERS` serial builds either way.
    Traffic,
    /// Pure lazy: no warm at all (the old kill-switch off values).
    Off,
}

/// Kill-switch + gate, mirrors cvscan's `warm_requested` shape:
/// `SCRYBOX_STATS_PREWARM` = `0|false|off|none` -> Off;
/// `boot|eager|1|true` -> Eager (iter-58 restore);
/// `unset/anything-else` -> Traffic (deferred until first real request).
pub fn boot_warm_mode() -> BootWarmMode {
    match std::env::var("SCRYBOX_STATS_PREWARM")
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_default()
        .as_str()
    {
        "0" | "false" | "off" | "none" => BootWarmMode::Off,
        "boot" | "eager" | "1" | "true" => BootWarmMode::Eager,
        _ => BootWarmMode::Traffic,
    }
}

/// Back-compat shape used before the gate (on == not Off).
pub fn boot_warm_requested() -> bool {
    boot_warm_mode() != BootWarmMode::Off
}

pub fn spawn_boot_warm(state: &AppState) {
    let Some(pool) = state.db.clone() else { return };
    let mode = boot_warm_mode();
    if mode == BootWarmMode::Off {
        return;
    }
    // Iter-64 boot-RSS attribution (Gate D): running the warm through the
    // SERVING pool pre-faulted its 32 MB/conn mmap windows — boot RSS 144 MB
    // vs 14 MB with the warm off, ~85 MB of it clean file-backed pages that
    // stay in RSS as long as the mapping lives. Run the whole warm on a
    // mmap-off scratch twin instead: same DB, same queries, same bodies
    // (request-path parity untouched), but the reads go the read() path and
    // the pages leave RSS when the twin drops. The serving pool's windows
    // stay clean until real traffic faults them on demand.
    let cache = Arc::clone(&state.stats_cache);
    let traffic = (mode == BootWarmMode::Traffic).then(|| {
        (
            Arc::clone(&state.traffic_seen),
            Arc::clone(&state.traffic_notify),
        )
    });
    tokio::spawn(run_boot_warm(pool, cache, traffic));
}

/// Background half of `spawn_boot_warm`: optionally park on the traffic
/// gate, open the scratch twin, then build at most `BOOT_WARM_MAX_USERS`
/// bodies serially.
async fn run_boot_warm(
    pool: Arc<DbPool>,
    cache: Arc<StatsCache>,
    traffic: Option<(Arc<std::sync::atomic::AtomicBool>, Arc<tokio::sync::Notify>)>,
) {
    if let Some((seen, notify)) = &traffic {
        // Park until the first real request. The scratch pool is opened
        // AFTER this: an idle process never touches the DB at all on the
        // warm path.
        crate::wait_traffic(seen, notify).await;
    }
    let Ok(scratch) = pool.scratch() else {
        return; // best-effort warm: a scratch-open failure leaves pure lazy
    };
    let pool = Arc::new(scratch);
    let Some(users) = warm_targets(Arc::clone(&pool)).await else {
        return; // runtime-shutdown join failure or query failure: no warm targets
    };
    for user_id in users.into_iter().take(BOOT_WARM_MAX_USERS) {
        warm_one_user(&cache, &pool, user_id).await;
    }
}

/// Warm-target selection on a blocking thread: users WITH collection rows
/// first, id order within tiers — /stats is meaningful for collectors (the
/// storm/bench token belongs to the 25k-row user), while a zero-collection
/// user's body is near-empty and cheap-but-pointless as a warm target.
/// Same `BOOT_WARM_MAX_USERS` cap; parity untouched (bodies identical).
async fn warm_targets(pool: Arc<DbPool>) -> Option<Vec<i64>> {
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().ok()?;
        let mut stmt = conn
            .prepare(
                "SELECT id FROM users ORDER BY
                    EXISTS(SELECT 1 FROM collection c WHERE c.user_id = users.id) DESC,
                    id
                 LIMIT 4",
            )
            .ok()?;
        let ids: Vec<i64> = stmt
            .query_map([], |r| r.get::<_, i64>(0))
            .ok()?
            .filter_map(Result::ok)
            .collect();
        Some(ids)
    })
    .await
    .ok()
    .flatten()
}

/// Build one warm body, joining through the SAME single-flight slot as the
/// request path (a request already building the key is joined, never
/// double-computed); a warm failure is silently left for the request path
/// to retry (no backoff needed — this runs once).
async fn warm_one_user(cache: &Arc<StatsCache>, pool: &Arc<DbPool>, user_id: i64) {
    let p = Arc::clone(pool);
    let rev =
        tokio::task::spawn_blocking(move || p.get().ok().and_then(|c| StatsCache::db_revision(&c)))
            .await
            .ok()
            .flatten();
    let key = StatsCache::key_for(user_id, cache.gen_of(user_id), rev.as_deref());
    if cache.get_entry(&key).is_some() {
        return;
    }
    let (slot, guard) = crate::flight::slot_guarded(cache, &key);
    let init_cache = Arc::clone(cache);
    let init_pool = Arc::clone(pool);
    let init_key = key.clone();
    let init = move || async move {
        let c = Arc::clone(&init_cache);
        let p = Arc::clone(&init_pool);
        let k = init_key.clone();
        tokio::task::spawn_blocking(move || compute_and_store(&c, &p, user_id, k))
            .await
            .map_err(|e| format!("boot warm join: {e}"))
    };
    // Every outcome is deliberately a no-op: the request path recomputes.
    match slot.get_or_try_init(init).await {
        Ok(Ok(_) | Err(_)) | Err(_) => {}
    }
    drop(guard);
}

#[cfg(test)]
mod boot_warm_gate {
    use std::collections::BTreeSet;
    use std::time::Duration;

    use super::*;

    #[test]
    fn boot_warm_mode_contract() {
        // Memory queue item 6 (MEMORY.md #9): three states. Unset is the
        // NEW default (Traffic — deferred to first real request); `1/true/
        // boot/eager` restore the iter-58 eager boot; `0/false` (+off/none)
        // stay the pure-lazy kill switch. Unknown values fall to Traffic:
        // the safe direction (no eager boot work) for a typo'd setting.
        std::env::remove_var("SCRYBOX_STATS_PREWARM");
        assert_eq!(
            boot_warm_mode(),
            BootWarmMode::Traffic,
            "default must defer to first traffic"
        );
        assert!(boot_warm_requested(), "deferred is still 'on'");
        for v in ["boot", "eager", "1", "true", "TRUE", " Boot "] {
            std::env::set_var("SCRYBOX_STATS_PREWARM", v);
            assert_eq!(
                boot_warm_mode(),
                BootWarmMode::Eager,
                "{v} must restore the iter-58 boot shape"
            );
        }
        for v in ["0", "false", "FALSE", "off", "none", " 0 "] {
            std::env::set_var("SCRYBOX_STATS_PREWARM", v);
            assert_eq!(
                boot_warm_mode(),
                BootWarmMode::Off,
                "{v} must restore pure lazy"
            );
            assert!(!boot_warm_requested());
        }
        for v in ["", "garbage", "traffic", "auto", "lazy"] {
            std::env::set_var("SCRYBOX_STATS_PREWARM", v);
            assert_eq!(
                boot_warm_mode(),
                BootWarmMode::Traffic,
                "{v} must fall to the deferred default"
            );
        }
        std::env::remove_var("SCRYBOX_STATS_PREWARM");
    }

    /// The traffic gate itself (`AppState::note_traffic` / `wait_traffic`):
    /// one-shot, late-waiter-safe, and health-exclusion is the layer's
    /// contract (tested end-to-end in `tests/stats_boot_warm_gate.rs`).
    #[tokio::test]
    async fn traffic_gate_is_one_shot_and_wakes_waiters() {
        let cfg = crate::Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            node_upstream: String::new(),
            static_dir: None,
            rust_routes: BTreeSet::default(),
            db_path: None,
            sidecar_url: None,
        };
        let st = AppState::new(cfg.clone());

        // Late-arriving waiter: gate already fired -> returns immediately.
        st.note_traffic();
        tokio::time::timeout(
            Duration::from_millis(50),
            crate::wait_traffic(&st.traffic_seen, &st.traffic_notify),
        )
        .await
        .expect("wait_traffic must resolve after note_traffic");

        // Fresh state: waiter parks until notified mid-flight.
        let st2 = AppState::new(cfg);
        let (seen2, notify2) = (
            Arc::clone(&st2.traffic_seen),
            Arc::clone(&st2.traffic_notify),
        );
        let w = tokio::spawn(async move { crate::wait_traffic(&seen2, &notify2).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        // (Red-before-fix hook: with the swap/notify neutered this hangs
        // until the timeout below fires.)
        st2.note_traffic();
        tokio::time::timeout(Duration::from_millis(200), w)
            .await
            .expect("waiter must wake on note_traffic")
            .unwrap();
        // Second note_traffic is a no-op (no panic, still true).
        st2.note_traffic();
        tokio::time::timeout(
            Duration::from_millis(50),
            crate::wait_traffic(&st2.traffic_seen, &st2.traffic_notify),
        )
        .await
        .expect("idempotent note_traffic keeps the gate open");
    }
}
