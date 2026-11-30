//! Lane B unit 6c: catalog.js twin — the local scan-catalog build engine
//! (cache phase via cardSets, embed phase via milo on ort) plus the four
//! admin build-control routes and the weekly auto-update job behind
//! `RUST_ROUTES=catalog_build`:
//!
//!   GET  /api/admin/catalogs          list + progress + last
//!   GET  /api/admin/catalogs/progress in-memory counters only
//!   POST /api/admin/catalogs/build    start (409 'already running'/unknown game)
//!   POST /api/admin/catalogs/stop     cancel flag
//!
//! `current`/`last` are process-global exactly like Node's module state: one
//! build at a time, `state()` returns a snapshot copy, `stop()` only flips
//! the `cancelled` flag (a cancelled build still writes what it has).
//!
//! Byte-parity notes:
//!   * meta JSON key order `dim, ids, srcs, game, lang, model, builtAt` and
//!     `srcs` insertion order (prev.srcs order, existing keys updated in
//!     place, new ids appended) ride the `preserve_order` Map — the
//!     JSON.stringify shape matched;
//!   * ids order = reused rows (queue order, pushed synchronously by pump)
//!     interleaved with embed completions (Promise.race order →
//!     `JoinSet` completion order) then the scoped-merge kept rows;
//!   * images fetch with UA `Scrybox/1.8.5 (+github)` + `Accept: image/*`,
//!     8 in flight, redirect-follow, 30 s `AbortSignal` twin;
//!   * the POST /build response is the pre-spawn snapshot, like Node's
//!     synchronous `state()` return from `start()`;
//!   * normalJson (express.json 1 mb, strict) runs BEFORE the admin auth
//!     gate (server.js app chain) — over-limit/strict-parse failures
//!     Forward the untouched request, exactly like the cardscan lane.

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Mutex,
};

use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, HeaderValue, Method, StatusCode, Uri},
    response::Response,
};
use http_body_util::BodyExt;
use serde_json::{Map, Value};

use crate::auth::{authenticate, bearer_token};
use crate::card_sets::{list_all_sets, CacheErr};
use crate::cards_tags::json_response;
use crate::cardscan::parse_outer_json;
use crate::catalog_read::{to_name, LangEntry};
use crate::collection_writes::node_exact;
use crate::cvscan;
use crate::poison::LockExt;
use crate::scryfall::Scry;
use crate::sets::{scan_exclusions, Exclusions, ScryfallSetsMemo};
use crate::AppState;

/// catalog.js `UA` — the app version read from package.json at require time
/// in the Node original. Now pinned against frontend/package.json (and this
/// string) by `app_version_pins_frontend_package_json`; bump both together.
pub const SCRYBOX_UA: &str = "Scrybox/1.8.5 (+https://github.com/Brenttime/scrybox)";

use crate::util::now_ms;

// ---------------------------------------------------------------------------
// Job state (catalog.js `current` / `last`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Job {
    pub game: String,
    pub lang: String,
    pub sets: Vec<String>,
    pub phase: String,
    pub done: usize,
    pub total: usize,
    pub message: String,
    pub started_at: i64,
    pub cancelled: bool,
}

impl Job {
    /// `{...job}` in the job-literal key order Node serialises.
    fn to_value(&self) -> Value {
        let mut m = Map::new();
        m.insert("game".into(), self.game.clone().into());
        m.insert("lang".into(), self.lang.clone().into());
        m.insert(
            "sets".into(),
            self.sets
                .iter()
                .map(|s| Value::String(s.clone()))
                .collect::<Vec<_>>()
                .into(),
        );
        m.insert("phase".into(), self.phase.clone().into());
        m.insert("done".into(), (self.done as u64).into());
        m.insert("total".into(), (self.total as u64).into());
        m.insert("message".into(), self.message.clone().into());
        m.insert("startedAt".into(), (self.started_at as u64).into());
        m.insert("cancelled".into(), self.cancelled.into());
        Value::Object(m)
    }
}

static CURRENT: Mutex<Option<Job>> = Mutex::new(None);
static LAST: Mutex<Option<Value>> = Mutex::new(None);

/// Review M1: clears `CURRENT` into `LAST` (phase "error") if the job
/// future unwinds or is dropped before its own `finally` ran, so a panic
/// never leaves the build stuck as "already running".
struct JobGuard;

impl Drop for JobGuard {
    fn drop(&mut self) {
        CURRENT.clear_poison();
        LAST.clear_poison();
        let mut cur = CURRENT.guard();
        if let Some(mut j) = cur.take() {
            j.phase = "error".into();
            if j.message.is_empty() {
                j.message = "job aborted".into();
            }
            *LAST.guard() = Some(j.to_value());
        }
    }
}

/// Spawn a job future with the M1 guard held for its whole lifetime.
fn spawn_guarded<F: std::future::Future<Output = ()> + Send + 'static>(
    fut: F,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let _guard = JobGuard;
        fut.await;
    })
}

fn with_current<F: FnOnce(&mut Job)>(f: F) {
    if let Some(j) = CURRENT.guard().as_mut() {
        f(j);
    }
}

fn cancelled() -> bool {
    CURRENT.guard().as_ref().is_some_and(|j| j.cancelled)
}

/// catalog.js `state()` — snapshot copy or null.
pub fn state() -> Value {
    CURRENT.guard().as_ref().map_or(Value::Null, Job::to_value)
}

/// catalog.js `lastResult()` — the `state()` snapshot taken in `finally`.
pub fn last_result() -> Value {
    LAST.guard().clone().unwrap_or(Value::Null)
}

/// catalog.js `stop()` — flip the flag on the running build.
pub fn stop() -> bool {
    match CURRENT.guard().as_mut() {
        Some(j) => {
            j.cancelled = true;
            true
        }
        None => false,
    }
}

#[cfg(test)]
pub fn reset_for_test() {
    *CURRENT.guard() = None;
    *LAST.guard() = None;
}

// ---------------------------------------------------------------------------
// catalog.js file naming (the cvScan local-catalog pair)
// ---------------------------------------------------------------------------

fn meta_path(dir: &Path, game: &str, lang: &str) -> PathBuf {
    dir.join(format!(
        "milo-{game}{}-local.json",
        cvscan::suffix_lang(lang)
    ))
}
fn bin_path(dir: &Path, game: &str, lang: &str) -> PathBuf {
    dir.join(format!(
        "milo-{game}{}-local.bin",
        cvscan::suffix_lang(lang)
    ))
}

// ---------------------------------------------------------------------------
// list() / newSetCount()
// ---------------------------------------------------------------------------

/// catalog.js `newSetCount(game, lang)` — printable sets still missing from
/// `card_cache` for this language, minus recorded gaps. Query failure → None.
pub fn new_set_count(conn: &rusqlite::Connection, game: &str, lang: &str) -> Option<usize> {
    if game != "mtg" {
        return Some(0);
    }
    let mut gaps: std::collections::HashSet<String> = std::collections::HashSet::new();
    {
        let mut st = conn
            .prepare("SELECT set_id FROM set_data_gaps WHERE language = ?")
            .ok()?;
        let rows = st.query_map([lang], |r| r.get::<_, String>(0)).ok()?;
        for s in rows.flatten() {
            gaps.insert(s.to_lowercase());
        }
    }
    let mut cached: std::collections::HashSet<String> = std::collections::HashSet::new();
    {
        let mut st = conn
            .prepare("SELECT DISTINCT LOWER(set_id) FROM card_cache WHERE language = ?")
            .ok()?;
        let rows = st
            .query_map([lang], |r| r.get::<_, Option<String>>(0))
            .ok()?;
        for row in rows {
            if let Ok(Some(s)) = row {
                cached.insert(s);
            }
        }
    }
    let mut n = 0usize;
    let mut st = conn
        .prepare("SELECT id FROM sets WHERE COALESCE(total, 0) > 0")
        .ok()?;
    let rows = st.query_map([], |r| r.get::<_, String>(0)).ok()?;
    for row in rows {
        let Ok(id) = row else { continue };
        let mut s = id.to_lowercase();
        if let Some(stripped) = s.strip_prefix("mtg-") {
            s = stripped.to_string();
        }
        if !gaps.contains(&s) && !cached.contains(&s) {
            n += 1;
        }
    }
    Some(n)
}

/// Per-language `card_cache` aggregates from `list()`'s grouping query
/// (uncached sets derive `cached` from the join, so a missing row is 0).
#[derive(Clone, Copy)]
struct LangCacheCounts {
    cached: u64,
    with_art: u64,
}

/// One catalog.js `list()` row. Key order matches the object literal;
/// `claimed` is appended by the caller for grouped rows only.
fn lang_entry(
    conn: &rusqlite::Connection,
    model: Option<&Path>,
    game: &str,
    lang: &str,
    counts: LangCacheCounts,
) -> Result<Map<String, Value>, String> {
    let mut e = Map::new();
    e.insert("game".into(), game.into());
    e.insert("lang".into(), lang.into());
    let mut built = Value::Null;
    if let Some(model) = model {
        if meta_path(model, game, lang).exists() {
            let raw =
                std::fs::read_to_string(meta_path(model, game, lang)).map_err(|e| e.to_string())?;
            let meta: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
            let rows = meta
                .get("ids")
                .and_then(Value::as_array)
                .ok_or("meta.ids")?
                .len();
            let bytes = std::fs::metadata(bin_path(model, game, lang))
                .map_err(|e| e.to_string())?
                .len();
            let mut b = Map::new();
            b.insert("rows".into(), (rows as u64).into());
            b.insert(
                "builtAt".into(),
                meta.get("builtAt").cloned().unwrap_or(Value::Null),
            );
            b.insert("bytes".into(), bytes.into());
            built = Value::Object(b);
        }
    }
    e.insert("built".into(), built.clone());
    e.insert("cached".into(), counts.cached.into());
    e.insert("withArt".into(), counts.with_art.into());
    let new_sets = match &built {
        Value::Null => Value::Null,
        _ => new_set_count(conn, game, lang).map_or(Value::Null, |n| Value::from(n as u64)),
    };
    e.insert("newSets".into(), new_sets);
    e.insert(
        "published".into(),
        (built.is_null() && cvscan::is_built(game, lang)).into(),
    );
    Ok(e)
}

/// catalog.js `list()`.
pub fn list(
    conn: &rusqlite::Connection,
    model: Option<&Path>,
    game: &str,
) -> Result<Value, String> {
    let mut out: Vec<Value> = Vec::new();
    let langs = {
        let mut st = conn
            .prepare("SELECT language, COUNT(*) cached, SUM(CASE WHEN image_url IS NOT NULL AND image_url != '' THEN 1 ELSE 0 END) withArt FROM card_cache GROUP BY language")
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        let mut v = Vec::new();
        for row in rows {
            let (lang, cached, with_art) = row.map_err(|e| e.to_string())?;
            v.push((
                lang.unwrap_or_else(|| "English".into()),
                cached as u64,
                with_art.map(|w| w as u64),
            ));
        }
        v
    };
    if !langs.iter().any(|(l, _, _)| l == "English") {
        // Synthetic English row: NO claimed key, withArt 0 (object literal).
        let e = lang_entry(
            conn,
            model,
            game,
            "English",
            LangCacheCounts {
                cached: 0,
                with_art: 0,
            },
        )?;
        out.push(Value::Object(e));
    }
    let claimed_t: i64 = conn
        .query_row("SELECT SUM(total) t FROM sets", [], |r| {
            r.get::<_, Option<i64>>(0)
        })
        .map_err(|e| e.to_string())?
        .unwrap_or(0);
    for (lang, cached, with_art) in langs {
        let mut e = lang_entry(
            conn,
            model,
            game,
            &lang,
            LangCacheCounts {
                cached,
                with_art: with_art.unwrap_or(0),
            },
        )?;
        if lang == "English" {
            // Node adds `claimed` to grouped English rows after the literal.
            e.insert("claimed".into(), (claimed_t.max(0) as u64).into());
        }
        out.push(Value::Object(e));
    }
    Ok(Value::Array(out))
}

// ---------------------------------------------------------------------------
// keptFromPrev + prev loading (exported for the resume lib tests)
// ---------------------------------------------------------------------------

pub struct Prev {
    pub vecs: Map<String, Value>,
    pub srcs: Map<String, Value>,
}

/// catalog.js `keptFromPrev(prev, freshIds)` — prev entries untouched by
/// this build, in prev.vecs (meta.ids) order.
pub fn kept_from_prev(
    prev: &Prev,
    fresh_ids: &[String],
) -> Vec<(String, Vec<f32>, Option<String>)> {
    let mut out = Vec::new();
    for (id, v) in &prev.vecs {
        if fresh_ids.iter().any(|f| f == id) {
            continue;
        }
        if let Some(arr) = v.as_array() {
            let vec: Vec<f32> = arr
                .iter()
                .filter_map(|x| x.as_f64().map(|f| f as f32))
                .collect();
            let src = prev.srcs.get(id).and_then(Value::as_str).map(String::from);
            out.push((id.clone(), vec, src));
        }
    }
    out
}

fn load_prev(model: &Path, game: &str, lang: &str) -> Option<Prev> {
    let raw = std::fs::read_to_string(meta_path(model, game, lang)).ok()?;
    let meta: Value = serde_json::from_str(&raw).ok()?;
    let ids: Vec<String> = meta
        .get("ids")?
        .as_array()?
        .iter()
        .map(|v| v.as_str().unwrap_or_default().to_string())
        .collect();
    let dim = meta.get("dim")?.as_u64()? as usize;
    let srcs = meta
        .get("srcs")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let bin = std::fs::read(bin_path(model, game, lang)).ok()?;
    let mut vecs = Map::new();
    for (i, id) in ids.iter().enumerate() {
        let off = i * dim * 4;
        if off + dim * 4 > bin.len() {
            break;
        }
        let v: Vec<Value> = bin[off..off + dim * 4]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| Value::from(f64::from(f32::from_le_bytes(*c))))
            .collect();
        vecs.insert(id.clone(), Value::Array(v));
    }
    Some(Prev { vecs, srcs })
}

// ---------------------------------------------------------------------------
// start() + the job body
// ---------------------------------------------------------------------------

/// JS `ToString` for interpolated JSON values ('unknown game ${game}').
pub(crate) fn js_to_string_pub(v: Option<&Value>) -> String {
    js_to_string(v)
}

fn js_to_string(v: Option<&Value>) -> String {
    // Consolidated: JS ToString over JSON values lives in mfx_payload
    // (value-kind matrix tests there); only the undefined case is local.
    crate::mfx_payload::js_to_string_opt(v)
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_none_or(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

pub struct StartOpts {
    pub skip_cache: bool,
    pub keep_going: bool,
    pub sets: Vec<String>,
}

/// Everything the spawned job needs — built from `AppState` by the route, or
/// directly by the weekly job thread (which owns its own Scry client like
/// the other `scry_jobs` timers).
pub struct JobCore {
    pub db: PathBuf,
    pub model: Option<PathBuf>,
    pub scry: std::sync::Arc<Scry>,
    pub memo: ScryfallSetsMemo,
}

/// catalog.js `start(game, lang, opts)` — Ok(pre-spawn state snapshot) or
/// Err(message) for the route's 409.
pub fn start(
    core: JobCore,
    langs: &[LangEntry],
    game_v: Option<&Value>,
    lang_v: Option<&Value>,
    opts: StartOpts,
) -> Result<Value, String> {
    // Node checks `current` first, then the game — order is observable.
    let mut cur = CURRENT.guard();
    if cur.is_some() {
        return Err("a catalog build is already running".into());
    }
    let game_owned;
    let game: &str = if let Some(Value::String(s)) = game_v {
        s.as_str()
    } else {
        game_owned = js_to_string(game_v);
        &game_owned
    };
    if game != "mtg" {
        return Err(format!("unknown game {game}"));
    }
    let lang = {
        let n = to_name(langs, lang_v.and_then(Value::as_str));
        if n.is_empty() {
            "English".to_string()
        } else {
            n
        }
    };
    let job = Job {
        game: game.to_string(),
        lang,
        sets: opts
            .sets
            .iter()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect(),
        phase: "starting".into(),
        done: 0,
        total: 0,
        message: String::new(),
        started_at: now_ms(),
        cancelled: false,
    };
    // Reply snapshot taken BEFORE publishing current — Node's start()
    // returns synchronously while the IIFE has not reached its first await.
    let reply = job.to_value();
    *cur = Some(job);
    drop(cur);

    spawn_guarded(run_job(RunJobArgs {
        core,
        langs: langs.to_vec(),
        opts,
    }));
    Ok(reply)
}

/// Everything `run_job` consumes as one bundle (SB010/SB011: the two build
/// flags ride in `StartOpts`, so the job entry point takes one parameter).
struct RunJobArgs {
    core: JobCore,
    langs: Vec<LangEntry>,
    opts: StartOpts,
}

/// server.js `autoUpdateCatalogs` twin — runs at the weekly sets-refresh tick
/// (`scry_jobs::weekly_loop`); one behind-catalog kick per tick.
#[expect(
    clippy::needless_pass_by_value,
    reason = "pub signature is the scry_jobs caller's contract (other lane's file); the Arc handles are cloned per kick, not consumed. FOLLOW-UP: change to &Arc<Scry> and &ScryfallSetsMemo when the scry_jobs lane lands and update that caller."
)]
pub fn auto_update_tick(db: &Path, scry: std::sync::Arc<Scry>, memo: ScryfallSetsMemo) {
    if std::env::var("CATALOG_AUTO_UPDATE").ok().as_deref() == Some("0") {
        return;
    }
    if state().is_object() {
        return; // a build is already running
    }
    let shared = std::env::var_os("SCRYBOX_SHARED_DIR").map(PathBuf::from);
    let Some(langs) = crate::catalog_read::load_languages_dir(shared.as_deref()) else {
        return;
    };
    let Some(rows) = auto_update_rows(db) else {
        return;
    };
    let model = cvscan::model_dir_pub();
    for row in rows {
        let built = row.get("built").is_some_and(|b| !b.is_null());
        let new_sets = row.get("newSets").and_then(Value::as_u64).unwrap_or(0);
        if !built || new_sets == 0 {
            continue;
        }
        let game = row.get("game").and_then(Value::as_str).unwrap_or("mtg");
        let lang = row.get("lang").and_then(Value::as_str).unwrap_or("English");
        tracing::info!("catalog: {game}/{lang} is {new_sets} set(s) behind — updating (CATALOG_AUTO_UPDATE=0 to disable)");
        let core = JobCore {
            db: db.to_path_buf(),
            model,
            scry: std::sync::Arc::clone(&scry),
            memo: std::sync::Arc::clone(&memo),
        };
        kick_auto_build(core, &langs, game, lang);
        return; // one at a time; the next tick picks up the next one
    }
}

/// The weekly check's `list()` rows for mtg; None when the check cannot run
/// (open/list failures log like the Node timer's catch did).
fn auto_update_rows(db: &Path) -> Option<Vec<Value>> {
    let conn = match rusqlite::Connection::open(db) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("Catalog auto-update check failed: {e}");
            return None;
        }
    };
    let model = cvscan::model_dir_pub();
    match list(&conn, model.as_deref(), "mtg") {
        Ok(Value::Array(rows)) => Some(rows),
        Ok(_) => None,
        Err(e) => {
            tracing::error!("Catalog auto-update check failed: {e}");
            None
        }
    }
}

/// Kick one behind catalog: the tick's single `start()` call. A start error
/// (a build raced in since the `state()` check) is logged, not raised — the
/// next tick retries, matching the Node timer's swallow-and-continue.
fn kick_auto_build(core: JobCore, langs: &[LangEntry], game: &str, lang: &str) {
    let game_v = Value::String(game.to_string());
    let lang_v = Value::String(lang.to_string());
    let outcome = start(
        core,
        langs,
        Some(&game_v),
        Some(&lang_v),
        StartOpts {
            skip_cache: false,
            keep_going: false,
            sets: vec![],
        },
    );
    if let Err(e) = outcome {
        tracing::debug!("catalog: auto-update start skipped: {e}");
    }
}

struct JobCtx {
    game: String,
    lang: String,
    sets: Vec<String>,
    model: PathBuf,
    scry: std::sync::Arc<Scry>,
    memo: ScryfallSetsMemo,
    langs: Vec<LangEntry>,
}

async fn run_job(args: RunJobArgs) {
    let RunJobArgs {
        core:
            JobCore {
                db,
                model,
                scry,
                memo,
            },
        langs,
        opts:
            StartOpts {
                skip_cache,
                keep_going,
                sets: _,
            },
    } = args;
    let result: Result<String, String> = async {
        let model = model.ok_or("no CV_MODEL_DIR")?;
        let job = CURRENT.guard().clone().ok_or("job vanished")?;
        let ctx = JobCtx {
            game: job.game,
            lang: job.lang,
            sets: job.sets,
            model,
            scry,
            memo,
            langs,
        };

        let cached = if skip_cache {
            CacheSummary {
                cards: 0,
                gaps: None,
                failed: 0,
            }
        } else {
            cache_phase(&db, &ctx).await
        };
        let embedded = if cancelled() && !keep_going {
            None
        } else {
            Some(embed_phase(&db, &ctx).await?)
        };
        let skipped = match cached.gaps {
            Some(g) if g > 0 => format!(", {g} set(s) skipped — no card data upstream"),
            _ => String::new(),
        };
        Ok(match &embedded {
            Some(e) => format!(
                "{} cards embedded ({} new, {} reused, {} failed){skipped}",
                e.rows.unwrap_or(0),
                e.built,
                e.reused,
                e.failed
            ),
            None => format!("cached {} cards{skipped}", cached.cards),
        })
    }
    .await;

    match result {
        Ok(msg) => with_current(|j| {
            j.phase = if j.cancelled {
                "cancelled".into()
            } else {
                "done".into()
            };
            j.message = msg;
        }),
        Err(e) => {
            tracing::error!("catalog: {} job failed: {e}", "mtg");
            with_current(|j| {
                j.phase = "error".into();
                j.message = e;
            });
        }
    }
    // finally: last = state(); current = null.
    let snap = state();
    let mut cur = CURRENT.guard();
    *LAST.guard() = Some(snap);
    *cur = None;
}

struct CacheSummary {
    cards: usize,
    gaps: Option<usize>,
    // Node's cachePhase stats carry `failed` (provider failures logged, not
    // surfaced in the job snapshot) — parity mirror.
    #[expect(
        dead_code,
        reason = "Node parity mirror: cachePhase's failed count is not surfaced in the snapshot"
    )]
    failed: usize,
}

/// Open the build DB with the standard 5 s busy timeout for a synchronous
/// write leg; None when the open fails (callers skip the write, matching
/// Node's swallowed per-set errors).
fn open_build_conn(db: &Path) -> Option<rusqlite::Connection> {
    let conn = rusqlite::Connection::open(db).ok()?;
    if let Err(e) = conn.busy_timeout(std::time::Duration::from_millis(5000)) {
        tracing::debug!(error = %e, "catalog cache: busy_timeout rejected");
    }
    Some(conn)
}

/// Per-set outcome of the cache leg (drives the `CacheSummary` counters).
enum SetOutcome {
    Cached(usize),
    Absent,
    Failed,
}

/// One set through the cache leg: fetch via the provider, then either store
/// the rows (and clear any recorded gap) or record the gap — the per-set
/// try/catch of catalog.js `cachePhase`.
async fn cache_one_set(db: &Path, ctx: &JobCtx, set: &str, ex: Exclusions) -> SetOutcome {
    let req = crate::card_sets::SetFetchRequest {
        set,
        lang_display: &ctx.lang,
        langs: &ctx.langs,
        exclusions: ex,
    };
    match crate::card_sets::fetch_set_cards(&ctx.scry, &ctx.memo, req).await {
        Ok((fetched, code)) => {
            if let Some(conn) = open_build_conn(db) {
                crate::card_sets::cache_set_rows(&conn, &fetched, &code);
                if let Err(e) = conn.execute(
                    "DELETE FROM set_data_gaps WHERE language = ?1 AND set_id = ?2",
                    rusqlite::params![ctx.lang, set.to_lowercase()],
                ) {
                    tracing::debug!(error = %e, "catalog cache: gap-row delete failed");
                }
            }
            SetOutcome::Cached(fetched.len())
        }
        Err(CacheErr::Absent(msg)) => {
            record_cache_gap(
                db,
                &ctx.lang,
                set,
                &msg.chars().take(200).collect::<String>(),
            );
            SetOutcome::Absent
        }
        Err(CacheErr::Failed(_)) => SetOutcome::Failed,
    }
}

/// catalog.js `cachePhase` absent branch: note the set as gapped.
fn record_cache_gap(db: &Path, lang: &str, set: &str, reason: &str) {
    let Some(conn) = open_build_conn(db) else {
        return;
    };
    if let Err(e) = conn.execute(
        "INSERT OR REPLACE INTO set_data_gaps (language, set_id, reason) VALUES (?1, ?2, ?3)",
        rusqlite::params![lang, set.to_lowercase(), reason],
    ) {
        tracing::debug!(error = %e, "catalog cache: gap-row insert failed");
    }
}

/// catalog.js `cachePhase` — provider fill of `card_cache` for every set.
/// The Connection is opened per synchronous leg, never held across an
/// await (rusqlite is !Send).
async fn cache_phase(db: &Path, ctx: &JobCtx) -> CacheSummary {
    let sets: Vec<String> = if ctx.sets.is_empty() {
        list_all_sets(&ctx.scry, &ctx.memo).await
    } else {
        ctx.sets.clone()
    };
    with_current(|j| {
        j.phase = "cache".into();
        j.total = sets.len();
        j.done = 0;
    });
    let mut cards = 0usize;
    let mut gaps = 0usize;
    let mut failed = 0usize;
    let ex: Exclusions = match rusqlite::Connection::open(db) {
        Ok(c) => scan_exclusions(&c),
        Err(_) => Exclusions {
            tokens: false,
            art_cards: false,
            jumpstart: false,
            promos: false,
        },
    };
    for set in &sets {
        if cancelled() {
            return CacheSummary {
                cards,
                gaps: Some(gaps),
                failed,
            };
        }
        with_current(|j| j.message.clone_from(set));
        match cache_one_set(db, ctx, set, ex).await {
            SetOutcome::Cached(n) => cards += n,
            SetOutcome::Absent => gaps += 1,
            SetOutcome::Failed => failed += 1,
        }
        with_current(|j| j.done += 1);
    }
    CacheSummary {
        cards,
        gaps: Some(gaps),
        failed,
    }
}

struct EmbedSummary {
    built: usize,
    reused: usize,
    failed: usize,
    // Node's embedPhase tracks a `wrote` flag the Rust path logs instead of
    // returning — parity mirror.
    #[expect(
        dead_code,
        reason = "Node parity mirror: embedPhase's wrote flag is logged, not returned"
    )]
    wrote: bool,
    rows: Option<usize>,
}

#[derive(Clone)]
struct ImgRow {
    id: String,
    image_url: String,
}

/// catalog.js `embedPhase` — including the finally-reload placement: session
/// creation sits OUTSIDE Node's try (builder failure skips the reload), the
/// early empty-rows return sits before it (no reload either).
/// Accumulating state of one embed pass (catalog.js `embedPhase` locals:
/// ids/vecs/srcs + the built/reused/failed counters), bundled so the queue
/// pump and the scoped merge can share it without 10-parameter signatures.
struct EmbedRun {
    ids: Vec<String>,
    vecs: Vec<Vec<f32>>,
    srcs: Map<String, Value>,
    built: usize,
    reused: usize,
    failed: usize,
    total: usize,
}

impl EmbedRun {
    fn new(prev: Option<&Prev>, total: usize) -> Self {
        Self {
            ids: Vec::new(),
            vecs: Vec::new(),
            srcs: prev.map(|p| p.srcs.clone()).unwrap_or_default(),
            built: 0,
            reused: 0,
            failed: 0,
            total,
        }
    }

    /// The summary Node's embedPhase returns when nothing was written;
    /// `rows` is None whenever no vectors made it into the bin (Node
    /// returns before writing).
    fn summary_unwritten(&self) -> EmbedSummary {
        self.summary_of(Wrote::No)
    }

    /// The summary Node's embedPhase returns after a successful write.
    fn summary_written(&self) -> EmbedSummary {
        self.summary_of(Wrote::Yes)
    }

    fn summary_of(&self, wrote: Wrote) -> EmbedSummary {
        EmbedSummary {
            built: self.built,
            reused: self.reused,
            failed: self.failed,
            wrote: matches!(wrote, Wrote::Yes),
            rows: if self.vecs.is_empty() {
                None
            } else {
                Some(self.ids.len())
            },
        }
    }
}

/// Private two-variant flag for [`EmbedRun::summary_of`] (enum over bool).
#[derive(Debug, Clone, Copy)]
enum Wrote {
    Yes,
    No,
}

/// The `card_cache` image rows for this pass (scoped = only the requested
/// sets, derived from `ctx.sets`), opened fresh so no Connection is ever
/// held across an await.
fn load_image_rows(db: &Path, ctx: &JobCtx) -> Result<Vec<ImgRow>, String> {
    let scoped = !ctx.sets.is_empty();
    let conn = rusqlite::Connection::open(db).map_err(|e| e.to_string())?;
    if let Err(e) = conn.busy_timeout(std::time::Duration::from_millis(5000)) {
        tracing::debug!(error = %e, "catalog embed: busy_timeout rejected");
    }
    let sql = if scoped {
        let marks = ctx.sets.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        format!("SELECT id, image_url FROM card_cache WHERE language = ?1 AND image_url IS NOT NULL AND image_url != '' AND LOWER(set_id) IN ({marks}) ORDER BY id")
    } else {
        "SELECT id, image_url FROM card_cache WHERE language = ?1 AND image_url IS NOT NULL AND image_url != '' ORDER BY id".to_string()
    };
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let mut binds: Vec<String> = vec![ctx.lang.clone()];
    if scoped {
        binds.extend(ctx.sets.iter().cloned());
    }
    let refs: Vec<&dyn rusqlite::ToSql> = binds
        .iter()
        .map(|s| {
            let r: &dyn rusqlite::ToSql = s;
            r
        })
        .collect();
    let mapped = stmt
        .query_map(refs.as_slice(), |r| {
            Ok(ImgRow {
                id: r.get::<_, String>(0)?,
                image_url: r.get::<_, String>(1)?,
            })
        })
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for row in mapped {
        out.push(row.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

/// Drain the fetch queue 8-in-flight like catalog.js embedPhase's
/// Promise.race: reuse hits settle inline, fetches settle in completion
/// order, and every settle re-fills the pool (Node's pump loop).
async fn drain_embed_queue(
    session: &Mutex<ort::session::Session>,
    rows: &[ImgRow],
    prev: Option<&Prev>,
    run: &mut EmbedRun,
) {
    let mut queue: VecDeque<ImgRow> = rows.iter().cloned().collect();
    let mut inflight: tokio::task::JoinSet<(String, String, Result<Vec<u8>, String>)> =
        tokio::task::JoinSet::new();
    macro_rules! pump {
        () => {
            while !cancelled() && inflight.len() < 8 {
                let Some(row) = queue.pop_front() else { break };
                let embed_url = row.image_url.clone();
                let hit = prev.as_ref().and_then(|p| {
                    p.vecs.get(&row.id).and_then(Value::as_array).filter(|_| {
                        p.srcs
                            .get(&row.id)
                            .and_then(Value::as_str)
                            .is_some_and(|s| s == embed_url)
                    })
                });
                if let Some(arr) = hit {
                    run.ids.push(row.id.clone());
                    run.vecs.push(
                        arr.iter()
                            .filter_map(|x| x.as_f64().map(|f| f as f32))
                            .collect(),
                    );
                    run.srcs.insert(row.id.clone(), Value::String(embed_url));
                    run.reused += 1;
                    with_current(|j| {
                        j.done += 1;
                        j.message = format!("{}/{}", run.built + run.reused, run.total);
                    });
                    continue;
                }
                let id = row.id.clone();
                let url = embed_url.clone();
                inflight.spawn(async move { (id, url.clone(), fetch_image(url).await) });
            }
        };
    }
    pump!();
    while let Some(settled) = inflight.join_next().await {
        let (id, url, res) = match settled {
            Ok(v) => v,
            Err(_) => (String::new(), String::new(), Err("join error".into())),
        };
        match res {
            Err(_) => run.failed += 1,
            Ok(buf) => match embed_one(session, &buf) {
                Err(_) => run.failed += 1,
                Ok(v) => {
                    run.ids.push(id.clone());
                    run.vecs.push(v);
                    run.srcs.insert(id, Value::String(url));
                    run.built += 1;
                }
            },
        }
        with_current(|j| {
            j.done += 1;
            j.message = format!("{}/{}", run.built + run.reused, run.total);
        });
        pump!();
    }
}

/// Scoped rebuild: untouched rows of the previous catalog ride along, in
/// prev.vecs (meta.ids) order — embedPhase's kept-rows merge after the race.
fn merge_kept_rows(prev: &Prev, run: &mut EmbedRun) {
    for (id, v, src) in kept_from_prev(prev, &run.ids) {
        run.ids.push(id.clone());
        run.vecs.push(v);
        if let Some(s) = src {
            run.srcs.insert(id, Value::String(s));
        }
        run.reused += 1;
    }
}

/// Little-endian f32 packing of the embedding rows (the bin file body).
fn pack_f32_le(vecs: &[Vec<f32>]) -> Vec<u8> {
    let mut bin = Vec::with_capacity(vecs.iter().map(|v| v.len() * 4).sum());
    for v in vecs {
        for f in v {
            bin.extend_from_slice(&f.to_le_bytes());
        }
    }
    bin
}

/// Write the cvScan pair tmp-then-rename (meta JSON key order is the
/// catalog.js literal's — see the byte-parity notes at the top).
fn write_catalog_files(model: &Path, game: &str, lang: &str, run: &EmbedRun) -> Result<(), String> {
    let dim = run.vecs[0].len();
    let bin = pack_f32_le(&run.vecs);
    if let Err(e) = std::fs::create_dir_all(model) {
        tracing::debug!(error = %e, "catalog embed: model dir create failed");
    }
    let mut meta = Map::new();
    meta.insert("dim".into(), (dim as u64).into());
    meta.insert(
        "ids".into(),
        run.ids
            .iter()
            .map(|s| Value::String(s.clone()))
            .collect::<Vec<_>>()
            .into(),
    );
    meta.insert("srcs".into(), Value::Object(run.srcs.clone()));
    meta.insert("game".into(), game.into());
    meta.insert("lang".into(), lang.into());
    meta.insert("model".into(), "milo1".into());
    meta.insert("builtAt".into(), iso_now().into());
    let bin_p = bin_path(model, game, lang);
    let meta_p = meta_path(model, game, lang);
    std::fs::write(format!("{}.tmp", bin_p.display()), &bin).map_err(|e| e.to_string())?;
    let meta_bytes =
        serde_json::to_vec(&Value::Object(meta)).map_err(|e| format!("meta json: {e}"))?;
    std::fs::write(format!("{}.tmp", meta_p.display()), &meta_bytes).map_err(|e| e.to_string())?;
    std::fs::rename(format!("{}.tmp", bin_p.display()), &bin_p).map_err(|e| e.to_string())?;
    std::fs::rename(format!("{}.tmp", meta_p.display()), &meta_p).map_err(|e| e.to_string())?;
    Ok(())
}

async fn embed_phase(db: &Path, ctx: &JobCtx) -> Result<EmbedSummary, String> {
    let scoped = !ctx.sets.is_empty();
    let rows = load_image_rows(db, ctx)?;
    with_current(|j| {
        j.phase = "embed".into();
        j.total = rows.len();
        j.done = 0;
    });
    if rows.is_empty() {
        return Ok(EmbedRun::new(None, 0).summary_unwritten());
    }

    let session = cvscan::build_milo_session()?;

    let reload_tail = || cvscan::reload(&ctx.game, &ctx.lang);

    let prev = load_prev(&ctx.model, &ctx.game, &ctx.lang);
    let mut run = EmbedRun::new(prev.as_ref(), rows.len());
    drain_embed_queue(&session, &rows, prev.as_ref(), &mut run).await;

    if scoped {
        if let Some(p) = prev.as_ref() {
            merge_kept_rows(p, &mut run);
        }
    }

    if run.vecs.is_empty() {
        reload_tail();
        return Ok(run.summary_unwritten());
    }
    write_catalog_files(&ctx.model, &ctx.game, &ctx.lang, &run)?;
    reload_tail();
    Ok(run.summary_written())
}

fn iso_now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

// ---------------------------------------------------------------------------
// image fetch (catalog.js fetch: UA + Accept image/*, follow redirect, 30 s)
// ---------------------------------------------------------------------------

type ImgClient = hyper_util::client::legacy::Client<
    hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
    String,
>;

/// Built once; a native-roots failure (e.g. slim container without
/// ca-certificates) is cached and surfaces as a per-image fetch error.
fn image_client() -> Result<&'static ImgClient, String> {
    use std::sync::OnceLock;
    static C: OnceLock<Result<ImgClient, String>> = OnceLock::new();
    C.get_or_init(|| {
        let https = hyper_rustls::HttpsConnectorBuilder::new()
            .with_native_roots()
            .map_err(|e| format!("native TLS roots unavailable: {e}"))?
            .https_or_http()
            .enable_http1()
            .build();
        Ok(
            hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .pool_idle_timeout(std::time::Duration::from_secs(30))
                .build(https),
        )
    })
    .as_ref()
    .map_err(Clone::clone)
}

async fn fetch_image(url: String) -> Result<Vec<u8>, String> {
    let fut = async {
        let client = image_client()?;
        let mut url = url;
        for _ in 0..10 {
            let uri = url.parse::<Uri>().map_err(|e| e.to_string())?;
            let req = hyper::Request::builder()
                .method(Method::GET)
                .uri(uri)
                .header(header::USER_AGENT, HeaderValue::from_static(SCRYBOX_UA))
                .header(header::ACCEPT, HeaderValue::from_static("image/*"))
                .body(String::new())
                .map_err(|e| e.to_string())?;
            let res = client.request(req).await.map_err(|e| e.to_string())?;
            let status = res.status();
            if status.is_redirection() {
                if let Some(loc) = res
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                {
                    url = join_uri(&url, loc);
                    continue;
                }
            }
            if !status.is_success() {
                return Err(format!("HTTP {status}"));
            }
            let bytes = res
                .into_body()
                .collect()
                .await
                .map_err(|e| e.to_string())?
                .to_bytes();
            return Ok(bytes.to_vec());
        }
        Err("too many redirects".to_string())
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), fut)
        .await
        .map_err(|e| format!("timeout: {e}"))?
}

/// Resolve a Location header against the request URL (fetch's
/// redirect:'follow' does this for free; hyper does not).
pub(crate) fn join_uri(base: &str, loc: &str) -> String {
    if loc.starts_with("http://") || loc.starts_with("https://") {
        return loc.to_string();
    }
    let Some(rest) = base.find("://") else {
        return loc.to_string();
    };
    let scheme = &base[..rest + 3];
    let after = &base[rest + 3..];
    let auth = after.find('/').map_or(after, |i| &after[..i]);
    if loc.starts_with('/') {
        return format!("{scheme}{auth}{loc}");
    }
    let path = &after[auth.len()..];
    let dir = path.rfind('/').map_or("", |i| &path[..=i]);
    format!("{scheme}{auth}{dir}{loc}")
}

/// `sharp(buf).resize(448,448,{fit:'fill'}).removeAlpha().raw()` → embed.
fn embed_one(session: &Mutex<ort::session::Session>, buf: &[u8]) -> Result<Vec<f32>, String> {
    let rgb = cvscan::decode_rgb(buf)?;
    let filled = cvscan::resize_fill(&rgb, 448, 448);
    cvscan::embed_raw(session, &filled.px)
}

// ---------------------------------------------------------------------------
// Routes (admin.js catalogs block)
// ---------------------------------------------------------------------------

fn json_error(status: StatusCode, msg: &str) -> Response {
    let mut m = Map::new();
    m.insert("error".into(), msg.into());
    json_response(status, &Value::Object(m))
}

/// normalJson twin (express.json 1 mb strict, runs BEFORE the admin auth
/// gate) — shared by the POST /build arm and the POST/PUT arms (identical
/// code in the Node chain). Ok(parsed value + rebuilt request); Err is the
/// response to return untouched (413/500/forward): content-length above the
/// cap answers the parser's 413 for JSON (REVIEW-auth.md H1), non-JSON skips
/// the parser (empty body, cleared content-length), and a stream error past
/// the cap forwards body-less for Node's own verdict.
#[expect(
    clippy::result_large_err,
    reason = "route-edge error type: the Response is what the caller returns anyway"
)]
async fn parse_body_like_node(st: &AppState, req: Request) -> Result<(Value, Request), Response> {
    let (mut parts, body) = req.into_parts();
    let cl_over_cap = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        .is_some_and(|n| n > crate::collection_writes::BODY_NORMAL);
    let bytes = match axum::body::to_bytes(body, crate::collection_writes::BODY_NORMAL + 1).await {
        Ok(b) => b,
        Err(_) if cl_over_cap && crate::collection_writes::is_json_ct(&parts.headers) => {
            return Err(crate::collection_writes::too_large());
        }
        Err(_) if cl_over_cap => {
            parts.headers.remove(header::CONTENT_LENGTH);
            axum::body::Bytes::new()
        }
        // Node-zero: a chunked stream past the cap is body-parser's
        // 413 for JSON; non-JSON skips the parser (empty body).
        Err(_)
            if st.cfg.node_upstream.is_empty()
                && crate::collection_writes::is_json_ct(&parts.headers) =>
        {
            return Err(crate::collection_writes::too_large());
        }
        Err(_) if st.cfg.node_upstream.is_empty() => {
            parts.headers.remove(header::CONTENT_LENGTH);
            axum::body::Bytes::new()
        }
        Err(_) => {
            parts.headers.remove(header::CONTENT_LENGTH);
            return Err(
                crate::proxy(State(st.clone()), Request::from_parts(parts, Body::empty())).await,
            );
        }
    };
    match parse_outer_json(&parts.headers, &bytes) {
        Ok(v) => Ok((v, Request::from_parts(parts, Body::from(bytes.to_vec())))),
        // Node-zero: normalJson SyntaxError → global handler 500.
        Err(()) if st.cfg.node_upstream.is_empty() => {
            Err(crate::collection_writes::internal_error())
        }
        Err(()) => Err(crate::proxy(
            State(st.clone()),
            Request::from_parts(parts, Body::from(bytes.to_vec())),
        )
        .await),
    }
}

/// `router.use(authenticateToken)` half of the admin gate. Err carries the
/// `authenticate` response for the caller's `node_exact` (the `requireAdmin`
/// 403s stay in the caller so the invalidate-on-write keeps its Node
/// position between the two middlewares).
#[expect(
    clippy::result_large_err,
    reason = "route-edge error type: the Response is what the caller returns anyway"
)]
fn authenticate_admin(st: &AppState, req: &Request) -> Result<crate::auth::AuthUser, Response> {
    let Some(pool) = st.db.clone() else {
        // Route guard above required st.db.is_some(); unreachable.
        return Err(crate::collection_writes::internal_error());
    };
    let headers = req.headers().clone();
    let token = bearer_token(&headers).map(ToString::to_string);
    authenticate(&pool, token.as_deref(), req.method() == Method::GET)
}

/// GET /api/admin/catalogs row payload: `list()` + progress + last.
fn catalogs_list_response(st: &AppState) -> Response {
    let Ok(conn) = open_conn(st) else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not list catalogs");
    };
    let model = st.model_dir.clone().or_else(cvscan::model_dir_pub);
    match list(&conn, model.as_deref(), "mtg") {
        Ok(catalogs) => {
            let mut m = Map::new();
            m.insert("catalogs".into(), catalogs);
            m.insert("progress".into(), state());
            m.insert("last".into(), last_result());
            json_response(StatusCode::OK, &Value::Object(m))
        }
        Err(e) => {
            tracing::error!("catalog list failed: {e}");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not list catalogs")
        }
    }
}

/// POST /api/admin/catalogs/build — the route's whole body, taking `st` and
/// `req` by value so the langs-missing forward can hand the untouched
/// request to the proxy like the Node chain does.
async fn catalogs_build_response(
    st: AppState,
    langs: Option<Vec<LangEntry>>,
    body_val: Value,
    req: Request,
) -> Response {
    let Some(langs) = langs else {
        // Node-zero: no languages table (SCRYBOX_SHARED_DIR unset —
        // Node's require() would have failed); nothing to forward to.
        if st.cfg.node_upstream.is_empty() {
            return crate::collection_writes::internal_error();
        }
        let (parts, _) = req.into_parts();
        return crate::proxy(State(st), Request::from_parts(parts, Body::empty())).await;
    };
    let sets = body_val
        .get("sets")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| js_to_string(Some(v))).collect())
        .unwrap_or_default();
    let opts = StartOpts {
        skip_cache: truthy(body_val.get("skipCache")),
        keep_going: false,
        sets,
    };
    let Some(db) = st.cfg.db_path.clone() else {
        return crate::collection_writes::internal_error();
    };
    let core = JobCore {
        db,
        model: st.model_dir.clone().or_else(cvscan::model_dir_pub),
        scry: std::sync::Arc::clone(&st.scry),
        memo: std::sync::Arc::clone(&st.scryfall_sets),
    };
    match start(
        core,
        &langs,
        body_val.get("game"),
        body_val.get("lang"),
        opts,
    ) {
        Ok(progress) => {
            let mut m = Map::new();
            m.insert("progress".into(), progress);
            json_response(StatusCode::OK, &Value::Object(m))
        }
        Err(e) => {
            let mut m = Map::new();
            m.insert("error".into(), e.into());
            m.insert("progress".into(), state());
            json_response(StatusCode::CONFLICT, &Value::Object(m))
        }
    }
}

/// GET /api/admin/catalogs/progress — progress + last.
fn progress_response() -> Response {
    let mut m = Map::new();
    m.insert("progress".into(), state());
    m.insert("last".into(), last_result());
    json_response(StatusCode::OK, &Value::Object(m))
}

/// POST /api/admin/catalogs/stop — stopped flag + post-stop progress.
fn stop_response() -> Response {
    let mut m = Map::new();
    m.insert("stopped".into(), stop().into());
    m.insert("progress".into(), state());
    json_response(StatusCode::OK, &Value::Object(m))
}

/// GET /api/admin/catalogs + /progress + POST /build + POST /stop.
pub async fn handle_catalogs(State(st): State<AppState>, mut req: Request) -> Response {
    if !(st.db.is_some()
        && (st.cfg.rust_routes.contains("*") || st.cfg.rust_routes.contains("catalog_build")))
    {
        return crate::proxy(State(st), req).await;
    }
    let path = req.uri().path().to_string();
    let is_get = req.method() == Method::GET;

    // server.js chain: normalJson (1 mb strict) runs BEFORE the admin
    // auth gate — parse first, Forward the untouched request on a parse
    // failure (Node's SyntaxError/413 page is authoritative). POST/PUT to
    // stop (or anything else) parses too: Node's router ignores the body
    // there but express.json still ran (empty parse), forward-safe.
    let body_val: Value = if req.method() == Method::POST || req.method() == Method::PUT {
        match parse_body_like_node(&st, req).await {
            Ok((v, r)) => {
                req = r;
                v
            }
            Err(res) => return res,
        }
    } else {
        Value::Object(Map::new())
    };

    // router.use(authenticateToken, requireAdmin) — 401/403 before route
    // matching, so before the method dispatch too.
    let user = match authenticate_admin(&st, &req) {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    // statsCache.invalidateOnWrite twin: Node bumps before requireAdmin.
    if !is_get {
        crate::stats::on_native_write(&st, user.id);
    }
    if user.via_api_key {
        return json_error(
            StatusCode::FORBIDDEN,
            "API keys cannot access admin endpoints. Use a login session.",
        );
    }
    if user.role.as_deref() != Some("admin") {
        return json_error(
            StatusCode::FORBIDDEN,
            "Access denied. Administrator privileges required.",
        );
    }

    let langs = crate::catalog_read::load_languages(&st);

    // express serves HEAD through router.get (Node-zero only; hybrid keeps
    // HEAD on Node).
    let method = if req.method() == Method::HEAD && st.cfg.node_upstream.is_empty() {
        Method::GET
    } else {
        req.method().clone()
    };
    match (method, path.as_str()) {
        (Method::GET, "/api/admin/catalogs") => catalogs_list_response(&st),
        (Method::GET, "/api/admin/catalogs/progress") => progress_response(),
        (Method::POST, "/api/admin/catalogs/build") => {
            catalogs_build_response(st, langs, body_val, req).await
        }
        (Method::POST, "/api/admin/catalogs/stop") => stop_response(),
        _ => {
            // Any other method/path on this prefix: Node's router owns the 404.
            // Node-zero: auth + requireAdmin ran above; no admin route
            // matches → finalhandler 404.
            if st.cfg.node_upstream.is_empty() {
                return crate::static_assets::express_default_404(req.method(), req.uri().path());
            }
            let (parts, _) = req.into_parts();
            crate::proxy(State(st), Request::from_parts(parts, Body::empty())).await
        }
    }
}

fn open_conn(st: &AppState) -> Result<rusqlite::Connection, String> {
    let p = st.cfg.db_path.as_ref().ok_or("no db")?;
    let conn = rusqlite::Connection::open(p).map_err(|e| e.to_string())?;
    conn.busy_timeout(std::time::Duration::from_millis(5000))
        .map_err(|e| e.to_string())?;
    Ok(conn)
}

// ---------------------------------------------------------------------------
// unit pins (Lane B unit 6c)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use serde_json::json;

    /// CURRENT/LAST are process-globals shared by every test in this
    /// binary. `state_and_stop_when_idle` calls `reset_for_test()` (clears
    /// LAST) and could land between `JobGuard::drop` writing LAST and the
    /// assert reading it — the m1 flake (`LAST.as_ref().unwrap()` on None).
    /// Every test that touches the job globals holds this lock.
    static JOB_GLOBALS: Mutex<()> = Mutex::new(());
    fn lock_job_globals() -> std::sync::MutexGuard<'static, ()> {
        JOB_GLOBALS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "the std Mutex over the process-global job state is held across an inline-polled future on purpose — it serialises the shared CURRENT/LAST globals against sibling tests"
    )]
    async fn m1_panicking_job_clears_current() {
        let _globals = lock_job_globals();
        *CURRENT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Job {
            game: "mtg".into(),
            lang: "English".into(),
            sets: vec![],
            phase: "starting".into(),
            done: 0,
            total: 0,
            message: String::new(),
            started_at: 0,
            cancelled: false,
        });
        // Drive the SAME guarded future spawn_guarded wraps (JobGuard over
        // the panicking body), but poll it inline and catch the unwind at
        // the future boundary. Going through tokio::spawn + JoinHandle made
        // this flaky (~30% under the parallel harness): the JoinHandle can
        // resolve with the panic before the runtime has run the task
        // future's drop glue, so the asserts raced JobGuard::drop itself.
        // The unwind semantics under test are identical; the drop now
        // strictly precedes the asserts.
        let res = async {
            let _guard = JobGuard;
            let _held = CURRENT.guard();
            panic!("boom");
        }
        .catch_unwind()
        .await;
        assert!(res.is_err(), "the guarded body must panic");
        assert!(CURRENT.guard().is_none(), "CURRENT stuck after panic");
        assert!(state().is_null());
        assert_eq!(LAST.guard().as_ref().unwrap()["phase"], "error");
    }

    fn seed_conn() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE card_cache (id TEXT, set_id TEXT, language TEXT, image_url TEXT);
             CREATE TABLE sets (id TEXT, total INTEGER);
             CREATE TABLE set_data_gaps (language TEXT, set_id TEXT, reason TEXT);",
        )
        .unwrap();
        conn
    }

    #[test]
    fn js_to_string_matches_js_semantics() {
        assert_eq!(js_to_string(None), "undefined");
        assert_eq!(js_to_string(Some(&Value::Null)), "null");
        assert_eq!(js_to_string(Some(&json!("x"))), "x");
        assert_eq!(js_to_string(Some(&json!(true))), "true");
        assert_eq!(js_to_string(Some(&json!(7))), "7");
        assert_eq!(js_to_string(Some(&json!(7.0))), "7");
        assert_eq!(js_to_string(Some(&json!(7.5))), "7.5");
        assert_eq!(js_to_string(Some(&json!({"a":1}))), "[object Object]");
    }

    #[test]
    fn truthy_matches_js() {
        assert!(!truthy(None));
        assert!(!truthy(Some(&Value::Null)));
        assert!(!truthy(Some(&json!(0))));
        assert!(!truthy(Some(&json!(""))));
        assert!(truthy(Some(&json!("0"))));
        assert!(truthy(Some(&json!([]))));
        assert!(truthy(Some(&json!({}))));
    }

    #[test]
    fn join_uri_resolves_like_fetch() {
        assert_eq!(
            join_uri("https://hf.co/a/b", "https://cdn.x/c"),
            "https://cdn.x/c"
        );
        assert_eq!(join_uri("https://hf.co/a/b", "/c/d"), "https://hf.co/c/d");
        assert_eq!(join_uri("https://hf.co/a/b", "e"), "https://hf.co/a/e");
    }

    #[test]
    fn kept_from_prev_keeps_prev_order_and_drops_fresh() {
        let mut vecs = Map::new();
        vecs.insert("a".into(), json!([1.0, 2.0]));
        vecs.insert("b".into(), json!([3.0, 4.0]));
        vecs.insert("c".into(), json!([5.0, 6.0]));
        let mut srcs = Map::new();
        srcs.insert("a".into(), json!("ua"));
        srcs.insert("c".into(), json!("uc"));
        let prev = Prev { vecs, srcs };
        let kept = kept_from_prev(&prev, &["b".to_string()]);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].0, "a");
        assert_eq!(kept[0].1, vec![1.0, 2.0]);
        assert_eq!(kept[0].2.as_deref(), Some("ua"));
        assert_eq!(kept[1].0, "c");
    }

    #[test]
    fn new_set_count_skips_cached_and_gapped_and_strips_mtg_prefix() {
        let conn = seed_conn();
        conn.execute_batch(
            "INSERT INTO sets (id, total) VALUES ('mtg-xyz', 10), ('abc', 5), ('zero', 0);
             INSERT INTO card_cache (id, set_id, language, image_url) VALUES ('x1', 'xyz', 'English', 'u');
             INSERT INTO set_data_gaps (language, set_id, reason) VALUES ('English', 'abc', 'none');",
        )
        .unwrap();
        assert_eq!(new_set_count(&conn, "mtg", "English"), Some(0));
        // The gap no longer applies once the gap row is gone (fresh conn so
        // the recorded gap does not reappear).
        let conn2 = seed_conn();
        conn2.execute_batch(
            "INSERT INTO sets (id, total) VALUES ('mtg-xyz', 10), ('abc', 5), ('zero', 0);
             INSERT INTO card_cache (id, set_id, language, image_url) VALUES ('x1', 'xyz', 'English', 'u');",
        )
        .unwrap();
        assert_eq!(new_set_count(&conn2, "mtg", "English"), Some(1));
        assert_eq!(new_set_count(&conn, "pokemon", "English"), Some(0));
    }

    #[test]
    fn list_rows_key_order_and_claimed_position() {
        let conn = seed_conn();
        conn.execute(
            "INSERT INTO card_cache (id, set_id, language, image_url) VALUES ('j1', 'xyz', 'Japanese', 'u')",
            [],
        )
        .unwrap();
        let v = list(&conn, None, "mtg").unwrap();
        let rows = v.as_array().unwrap();
        assert_eq!(rows.len(), 2);
        let keys: Vec<&str> = rows[0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "game",
                "lang",
                "built",
                "cached",
                "withArt",
                "newSets",
                "published"
            ]
        );
        assert_eq!(rows[0]["lang"], "English");
        assert!(rows[0].get("claimed").is_none());
        assert_eq!(rows[1]["lang"], "Japanese");

        // English group row gets claimed appended LAST.
        conn.execute(
            "INSERT INTO card_cache (id, set_id, language, image_url) VALUES ('e1', 'xyz', 'English', NULL)",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO sets (id, total) VALUES ('xyz', 3)", [])
            .unwrap();
        let v = list(&conn, None, "mtg").unwrap();
        let rows = v.as_array().unwrap();
        let en = &rows[0];
        assert_eq!(en["lang"], "English");
        assert_eq!(en["cached"], 1);
        assert_eq!(en["withArt"], 0);
        let keys: Vec<&str> = en.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys.last().copied(), Some("claimed"));
        assert_eq!(en["claimed"], 3);
    }

    #[test]
    fn state_and_stop_when_idle() {
        let _globals = lock_job_globals();
        reset_for_test();
        assert_eq!(state(), Value::Null);
        assert_eq!(last_result(), Value::Null);
        assert!(!stop());
    }
}
