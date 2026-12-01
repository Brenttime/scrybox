//! Scheduler — port of `moxfieldScheduler.js` (20s tick + boot catch-up).

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, OnceLock};

use rusqlite::Connection;
use serde_json::Value;

use crate::db::DbPool;
use crate::poison::LockExt;
use crate::util::now_ms;
use crate::AppState;

use super::content::run_content_sync;
use super::decklist::sync_decklist;
use super::error::SyncError;
use super::sql::{exec, params_of, query_one, query_rows, row_i64, row_str, Row};

const TICK_SECS: u64 = 20;
const DEFAULT_DECKLIST_MIN: i64 = 60;
const DEFAULT_CONTENT_MIN: i64 = 1;
const MIN_INTERVAL_MIN: i64 = 1;
const MAX_INTERVAL_MIN: i64 = 24 * 60;
const MS_PER_MIN: i64 = 60 * 1000;

/// `clampInterval` — parseInt, finite, >= 1, capped at a day.
pub fn clamp_interval(value: Option<&Value>, fallback: i64) -> i64 {
    match crate::mfx_payload::js_parse_int(value) {
        Some(n) if n >= MIN_INTERVAL_MIN => n.min(MAX_INTERVAL_MIN),
        _ => fallback,
    }
}

fn parse_sqlite_utc(value: Option<&str>) -> i64 {
    // SQLite CURRENT_TIMESTAMP is 'YYYY-MM-DD HH:MM:SS' in UTC; Node's
    // Date.parse of the T/Z-normalised form, NaN → 0.
    let Some(v) = value.filter(|s| !s.is_empty()) else {
        return 0;
    };
    let iso = format!(
        "{}{}",
        v.replace(' ', "T"),
        if v.contains('Z') { "" } else { "Z" }
    );
    chrono::DateTime::parse_from_rfc3339(&iso)
        .map(|d| d.timestamp_millis())
        .or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(iso.trim_end_matches('Z'), "%Y-%m-%dT%H:%M:%S")
                .map(|d| d.and_utc().timestamp_millis())
        })
        .unwrap_or(0)
}

struct SchedState {
    last_decklist_at: HashMap<i64, i64>,
    last_content_at: HashMap<i64, i64>,
    in_flight: HashSet<i64>,
}

fn sched_state() -> &'static Mutex<SchedState> {
    static S: OnceLock<Mutex<SchedState>> = OnceLock::new();
    S.get_or_init(|| {
        Mutex::new(SchedState {
            last_decklist_at: HashMap::new(),
            last_content_at: HashMap::new(),
            in_flight: HashSet::new(),
        })
    })
}

/// Poison-tolerant lock (via `poison::LockExt`): a panic elsewhere must not
/// wedge the scheduler. The state is plain job bookkeeping, so recovering it
/// is always safe.
fn sched() -> MutexGuard<'static, SchedState> {
    sched_state().guard()
}

/// RAII marker for `in_flight`: removes the author on drop, so an error or
/// a panic mid-sync never leaves the author skipped forever.
pub struct InFlightGuard(i64);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        sched().in_flight.remove(&self.0);
    }
}

/// Mark `author_id` in flight unless it already is.
pub fn try_in_flight(author_id: i64) -> Option<InFlightGuard> {
    if sched().in_flight.insert(author_id) {
        Some(InFlightGuard(author_id))
    } else {
        None
    }
}

/// Wait until no scheduler/boot pass is running for `author_id`, then mark
/// it in flight. Manual sync routes use this (wait-then-run keeps the Node
/// response shape — no new status code).
pub async fn wait_in_flight(author_id: i64) -> InFlightGuard {
    loop {
        if let Some(g) = try_in_flight(author_id) {
            return g;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// The two cadences, in minutes.
struct Intervals {
    decklist_min: i64,
    content_min: i64,
}

fn read_intervals(conn: &Connection) -> Intervals {
    // A settings read failure falls back to the defaults, like a missing row.
    let row = query_one(
        conn,
        "SELECT moxfield_decklist_interval_min, moxfield_content_interval_min FROM app_settings WHERE id = 1",
        &[],
    )
    .ok()
    .flatten();
    Intervals {
        decklist_min: clamp_interval(
            row.as_ref()
                .and_then(|r| r.get("moxfield_decklist_interval_min")),
            DEFAULT_DECKLIST_MIN,
        ),
        content_min: clamp_interval(
            row.as_ref()
                .and_then(|r| r.get("moxfield_content_interval_min")),
            DEFAULT_CONTENT_MIN,
        ),
    }
}

/// Which job a due author runs this tick.
#[derive(Clone, Copy)]
enum Job {
    Decklist,
    Content,
}

impl Job {
    fn label(self) -> &'static str {
        match self {
            Job::Decklist => "decklist",
            Job::Content => "content",
        }
    }
}

/// The authors and cadences for one tick, or None (after logging) when the
/// DB is unavailable.
fn load_tick_inputs(pool: &DbPool) -> Option<(Vec<Row>, Intervals)> {
    let authors = {
        let conn = pool
            .get()
            .map_err(|err| tracing::warn!("Moxfield scheduler: no DB connection ({err})"))
            .ok()?;
        query_rows(
            &conn,
            "SELECT id, user_id, moxfield_user FROM moxfield_authors ORDER BY id",
            &[],
        )
        .map_err(|err| tracing::warn!("Moxfield scheduler: could not list authors ({err})"))
        .ok()?
    };
    if authors.is_empty() {
        return None; // nobody tracks Moxfield — nothing to do
    }
    let conn = pool
        .get()
        .map_err(|err| tracing::warn!("Moxfield scheduler: no DB connection ({err})"))
        .ok()?;
    Some((authors, read_intervals(&conn)))
}

/// Only one of the two jobs should run per tick: the slower one wins when
/// both are due (a decklist pass already refreshes every stamp).
fn due_job(author_id: i64, now: i64, intervals: &Intervals) -> Option<Job> {
    let s = sched();
    let last_deck = s.last_decklist_at.get(&author_id).copied().unwrap_or(0);
    let last_content = s.last_content_at.get(&author_id).copied().unwrap_or(0);
    if now - last_deck >= intervals.decklist_min * MS_PER_MIN {
        Some(Job::Decklist)
    } else if now - last_content >= intervals.content_min * MS_PER_MIN {
        Some(Job::Content)
    } else {
        None
    }
}

fn report_count(report: &Row, key: &str) -> i64 {
    report.get(key).and_then(Value::as_i64).unwrap_or(0)
}

async fn run_job(
    st: &AppState,
    job: Job,
    author_id: i64,
    uid: Option<i64>,
    muser: &str,
) -> Result<(), SyncError> {
    match job {
        Job::Decklist => {
            let report = sync_decklist(st, Some(author_id), uid).await?;
            tracing::info!(
                "Moxfield sync: decklist for {muser} — {} new, {} removed, {} total",
                report_count(&report, "decks_created"),
                report_count(&report, "decks_removed"),
                report_count(&report, "decks_on_moxfield"),
            );
        }
        Job::Content => {
            let report = run_content_sync(st, Some(author_id), uid).await?;
            let updated = report_count(&report, "updated");
            if updated > 0 {
                let checked = report_count(&report, "checked");
                tracing::info!("Moxfield sync: {updated} of {checked} decks for {muser} changed on Moxfield — mirrored");
            }
        }
    }
    Ok(())
}

/// Run the due job for one author (skipped while another pass holds it).
async fn tick_author(
    st: &AppState,
    pool: &std::sync::Arc<DbPool>,
    author: &Row,
    now: i64,
    intervals: &Intervals,
) {
    let author_id = row_i64(author, "id").unwrap_or(0);
    if sched().in_flight.contains(&author_id) {
        return; // one sync per author at a time
    }
    let Some(job) = due_job(author_id, now, intervals) else {
        return;
    };
    let Some(_in_flight) = try_in_flight(author_id) else {
        return;
    };
    {
        let mut s = sched();
        match job {
            Job::Decklist => s.last_decklist_at.insert(author_id, now),
            Job::Content => s.last_content_at.insert(author_id, now),
        };
    }
    let uid = row_i64(author, "user_id");
    let muser = row_str(author, "moxfield_user").unwrap_or_default();
    let Err(err) = run_job(st, job, author_id, uid, &muser).await else {
        return;
    };
    // Record it on the author row so the UI can show what went wrong, and
    // back off this tick only — the next due tick retries.
    tracing::warn!(
        "Moxfield sync ({}) for {muser} failed: {}",
        job.label(),
        err.message
    );
    let pool = std::sync::Arc::clone(pool);
    // Off the runtime worker (live-cap Condvar wait; see boot_catch_up).
    let recorded =
        tokio::task::spawn_blocking(move || record_author_error(&pool, author_id, err.message))
            .await;
    if let Err(e) = recorded {
        tracing::error!("Moxfield scheduler: error-record task failed ({e})");
    }
}

/// Best-effort `last_error` stamp for one author (the failure is already logged).
fn record_author_error(pool: &DbPool, author_id: i64, message: String) {
    let Ok(conn) = pool.get() else { return };
    let recorded = exec(
        &conn,
        "UPDATE moxfield_authors SET last_error = ? WHERE id = ?",
        &params_of(vec![Value::String(message).into(), author_id.into()]),
    );
    if let Err(e) = recorded {
        tracing::debug!("Moxfield scheduler: could not record author error ({e})");
    }
}

pub async fn tick(st: &AppState) {
    let Some(pool) = st.db.clone() else { return };
    // Off the runtime worker (live-cap Condvar wait; see boot_catch_up).
    let pool_for_load = std::sync::Arc::clone(&pool);
    let (authors, intervals) =
        match tokio::task::spawn_blocking(move || load_tick_inputs(&pool_for_load)).await {
            Ok(Some(inputs)) => inputs,
            Ok(None) => return, // logged by load_tick_inputs, or nobody tracks Moxfield
            Err(e) => {
                tracing::error!("Moxfield scheduler: tick loader task failed: {e}");
                return;
            }
        };
    let now = now_ms();
    for author in &authors {
        tick_author(st, &pool, author, now, &intervals).await;
    }
}

/// Authors due a boot decklist pass, or None (after logging) on DB failure.
fn load_boot_inputs(pool: &DbPool) -> Option<(Vec<Row>, i64)> {
    let authors = {
        let conn = pool
            .get()
            .map_err(|err| tracing::warn!("Moxfield sync boot catch-up failed: {err}"))
            .ok()?;
        query_rows(
            &conn,
            "SELECT a.id, a.user_id, a.moxfield_user, a.last_decklist_sync_at
     FROM moxfield_authors a",
            &[],
        )
        .map_err(|err| tracing::warn!("Moxfield sync boot catch-up failed: {err}"))
        .ok()?
    };
    let conn = pool
        .get()
        .map_err(|err| tracing::warn!("Moxfield sync boot catch-up failed: {err}"))
        .ok()?;
    Some((authors, read_intervals(&conn).decklist_min))
}

/// Fire-and-forget decklist pass for one author, like Node's .then/.catch.
fn spawn_boot_decklist(st: &AppState, a: &Row, author_id: i64, in_flight: InFlightGuard) {
    let st = st.clone();
    let uid = row_i64(a, "user_id");
    let muser = row_str(a, "moxfield_user").unwrap_or_default();
    tokio::spawn(async move {
        let _in_flight = in_flight;
        match sync_decklist(&st, Some(author_id), uid).await {
            Ok(_) => tracing::info!("Moxfield sync: boot decklist for {muser} complete"),
            Err(err) => tracing::warn!(
                "Moxfield sync: boot decklist for {muser} failed: {}",
                err.message
            ),
        }
    });
}

/// Node's `bootCatchUp()`: fire-and-forget full decklist pass for every
/// author whose last decklist sync is NULL or older than the decklist
/// interval. `pub` for the integration tests (same precedent as `tick`);
/// production calls it only through `spawn_scheduler`.
pub async fn boot_catch_up(st: AppState) {
    let Some(pool) = st.db.clone() else { return };
    // Off the runtime worker: `DbPool::get()` parks on the live-cap Condvar,
    // and a parked worker can starve the very task that would free the slot
    // (issue #228: every group now mounts with the DB, so this boot task
    // rides alongside every request).
    let (authors, decklist_min) =
        match tokio::task::spawn_blocking(move || load_boot_inputs(&pool)).await {
            Ok(Some(inputs)) => inputs,
            Ok(None) => return, // already logged by load_boot_inputs
            Err(e) => {
                tracing::error!("Moxfield sync boot catch-up loader task failed: {e}");
                return;
            }
        };
    let now = now_ms();
    for a in authors {
        // A never-synced author (NULL stamp) or one whose last decklist is
        // older than the interval runs the full decklist, which pulls new
        // decks' contents on the way.
        let author_id = row_i64(&a, "id").unwrap_or(0);
        let last = parse_sqlite_utc(row_str(&a, "last_decklist_sync_at").as_deref());
        let decklist_stale = last == 0 || now - last >= decklist_min * MS_PER_MIN;
        if !decklist_stale {
            continue;
        }
        if let Some(in_flight) = try_in_flight(author_id) {
            sched().last_decklist_at.insert(author_id, now);
            spawn_boot_decklist(&st, &a, author_id, in_flight);
        }
    }
}

pub fn spawn_scheduler(st: &AppState) {
    if st.db.is_none() {
        tracing::warn!("Moxfield scheduler not started: no database");
        return;
    }
    // Node's startMoxfieldScheduler fires boot_catch_up fire-and-forget and
    // arms the 20s interval immediately: two independent tasks, and the
    // interval's FIRST fire is one full tick after start (setInterval).
    let st_boot = st.clone();
    tokio::spawn(async move {
        boot_catch_up(st_boot).await;
    });
    let st = st.clone();
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(std::time::Duration::from_secs(TICK_SECS));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        timer.tick().await; // consume the immediate first poll
        loop {
            // Own task per tick: a panic loses that tick only, like a
            // rejected promise under Node's setInterval.
            let st_tick = st.clone();
            if let Err(e) = tokio::spawn(async move { tick(&st_tick).await }).await {
                tracing::error!("Moxfield scheduler tick panicked: {e}");
            }
            timer.tick().await;
        }
    });
}
