//! Lane B unit 6c: utils/modelAssets.js twin — the scan engine's
//! downloadable pieces (models + published catalog) behind
//! `RUST_ROUTES=catalog_build`:
//!
//!   GET  /api/admin/models          status (assets, progress, last)
//!   POST /api/admin/models/download start (409 'already running'/unknown what)
//!
//! One download at a time (module-global `current`), stream-to-`.tmp` +
//! rename, exact-size assertion, `cvScan.reload('mtg')` on success. HF is a
//! hardcoded base — the download legs are exercised against an unreachable
//! host in tests (phase='error'), never the live CDN.

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, HeaderValue, StatusCode, Uri},
    response::Response,
};
use http_body_util::BodyExt;
use serde_json::{Map, Value};

use crate::auth::{authenticate, bearer_token};
use crate::cards_tags::json_response;
use crate::collection_writes::node_exact;
use crate::cvscan;
use crate::poison::LockExt;
use crate::AppState;

const HF: &str = "https://huggingface.co";

struct Asset {
    name: &'static str,
    repo: &'static str,
    file: &'static str,
    bytes: u64,
    game: Option<&'static str>,
    snapshot: Option<&'static str>,
}

const MODELS: [Asset; 2] = [
    Asset {
        name: "cornelius.onnx",
        repo: "HanClinto/ccgdetector-fastweb-single",
        file: "fastweb-single-1.39.onnx",
        bytes: 3_185_226,
        game: None,
        snapshot: None,
    },
    Asset {
        name: "milo.onnx",
        repo: "HanClinto/milo",
        file: "model.onnx",
        bytes: 5_191_100,
        game: None,
        snapshot: None,
    },
];

const CATALOGS: [Asset; 1] = [Asset {
    name: "milo-mtg.npz",
    repo: "HanClinto/milo",
    file: "catalogs/milo1-scryfall-mtg-2026-07-09.npz",
    bytes: 56_252_182,
    game: Some("mtg"),
    snapshot: Some("2026-07-09"),
}];

fn license() -> Value {
    let mut m = Map::new();
    m.insert("spdx".into(), "MIT AND AGPL-3.0-only".into());
    m.insert(
        "urls".into(),
        Value::Array(
            [
                "https://huggingface.co/HanClinto/ccgdetector-fastweb-single",
                "https://huggingface.co/HanClinto/milo",
            ]
            .map(Value::from)
            .to_vec(),
        ),
    );
    Value::Object(m)
}

// ---------------------------------------------------------------------------
// Job state (modelAssets.js `current` / `last`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct DlJob {
    what: String,
    name: String,
    done: u64,
    total: u64,
    phase: String,
    message: String,
}

impl DlJob {
    fn to_value(&self) -> Value {
        let mut m = Map::new();
        m.insert("what".into(), self.what.clone().into());
        m.insert("name".into(), self.name.clone().into());
        m.insert("done".into(), self.done.into());
        m.insert("total".into(), self.total.into());
        m.insert("phase".into(), self.phase.clone().into());
        m.insert("message".into(), self.message.clone().into());
        Value::Object(m)
    }
}

static CURRENT: Mutex<Option<DlJob>> = Mutex::new(None);
static LAST: Mutex<Option<Value>> = Mutex::new(None);

/// Review M1: clears `CURRENT` into `LAST` (phase "error") if the job
/// future unwinds or is dropped before its own `finally` ran, so a panic
/// never leaves the download stuck as "already running".
struct JobGuard;

/// Wall-clock milliseconds since the epoch, saturating to 0 on the exotic
/// pre-epoch system clock failure (same as the JS `Date.now() || 0` twin).
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// A finished job's JSON: the job fields plus `finishedAt`.
fn finished_job_value(j: &DlJob) -> Value {
    let mut v = j.to_value();
    if let Some(o) = v.as_object_mut() {
        o.insert("finishedAt".into(), now_ms().into());
    }
    v
}

impl Drop for JobGuard {
    // No `clear_poison()` here (unlike the pre-refactor twin): every access
    // to CURRENT/LAST in this file goes through `LockExt::guard`, which
    // recovers the inner value at acquisition instead of propagating the
    // panic, so the lock can never stay poisoned. Re-adding a plain
    // `.lock()`/`.lock().unwrap()` against CURRENT or LAST would break this
    // — keep all access on `guard()`.
    fn drop(&mut self) {
        let mut cur = CURRENT.guard();
        if let Some(mut j) = cur.take() {
            j.phase = "error".into();
            if j.message.is_empty() {
                j.message = "job aborted".into();
            }
            *LAST.guard() = Some(finished_job_value(&j));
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

fn with_current<F: FnOnce(&mut DlJob)>(f: F) {
    if let Some(j) = CURRENT.guard().as_mut() {
        f(j);
    }
}

/// modelAssets `state()`.
pub fn state() -> Value {
    CURRENT
        .guard()
        .as_ref()
        .map_or(Value::Null, DlJob::to_value)
}

/// modelAssets `lastResult()`.
pub fn last_result() -> Value {
    LAST.guard().clone().unwrap_or(Value::Null)
}

fn is_present(dir: &Path, a: &Asset) -> bool {
    std::fs::metadata(dir.join(a.name)).is_ok_and(|m| m.len() == a.bytes)
}

fn model_dir(st_model: Option<PathBuf>) -> Option<PathBuf> {
    st_model.or_else(cvscan::model_dir_pub)
}

/// Which status list an asset belongs to. Catalog entries carry `game`
/// and `snapshot` keys (even when null), model entries omit both — the
/// caller decides by list membership, exactly like the Node twin, so a
/// future catalog entry with `game: None` still emits both keys.
#[derive(Clone, Copy)]
enum AssetList {
    Model,
    Catalog,
}

/// An asset entry for the status JSON. `present` is the exact-size check
/// under `dir`; `list` decides whether the `game`/`snapshot` keys appear,
/// interleaved exactly like the Node twin.
fn asset_value(dir: Option<&Path>, a: &Asset, list: AssetList) -> Value {
    let present = dir.is_some_and(|d| is_present(d, a));
    let catalog = matches!(list, AssetList::Catalog);
    let mut e = Map::new();
    e.insert("name".into(), a.name.into());
    if catalog {
        e.insert("game".into(), a.game.into());
    }
    e.insert("bytes".into(), a.bytes.into());
    if catalog {
        e.insert("snapshot".into(), a.snapshot.into());
    }
    e.insert("present".into(), present.into());
    Value::Object(e)
}

/// modelAssets `status()` — key order dir, license, models, catalogs,
/// progress, last.
pub fn status(st_model: Option<&PathBuf>) -> Value {
    let dir = model_dir(st_model.cloned());
    let dir_display = dir
        .as_ref()
        .map(|d| d.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut m = Map::new();
    m.insert("dir".into(), dir_display.into());
    m.insert("license".into(), license());
    m.insert(
        "models".into(),
        MODELS
            .iter()
            .map(|a| asset_value(dir.as_deref(), a, AssetList::Model))
            .collect::<Vec<_>>()
            .into(),
    );
    m.insert(
        "catalogs".into(),
        CATALOGS
            .iter()
            .map(|a| asset_value(dir.as_deref(), a, AssetList::Catalog))
            .collect::<Vec<_>>()
            .into(),
    );
    m.insert("progress".into(), state());
    m.insert("last".into(), last_result());
    Value::Object(m)
}

/// modelAssets `start(what)` — Ok(state snapshot) or Err(message) for 409.
pub fn start(what: &str, st_model: Option<PathBuf>) -> Result<Value, String> {
    let what = what.to_string();
    let mut cur = CURRENT.guard();
    if cur.is_some() {
        return Err("a download is already running".into());
    }
    let wanted = wanted_assets(&what);
    if wanted.is_empty() {
        return Err(format!("nothing to download for \"{what}\""));
    }
    let job = DlJob {
        what: what.clone(),
        name: wanted[0].name.to_string(),
        done: 0,
        total: wanted.iter().map(|a| a.bytes).sum(),
        phase: "downloading".into(),
        message: String::new(),
    };
    let reply = job.to_value();
    *cur = Some(job);
    drop(cur);

    let dir = model_dir(st_model);
    spawn_guarded(run_download_job(wanted, dir, what));
    Ok(reply)
}

/// The assets behind a `what` selector: `"models"` or `catalog:<game>`.
fn wanted_assets(what: &str) -> Vec<&'static Asset> {
    if what == "models" {
        MODELS.iter().collect()
    } else {
        CATALOGS
            .iter()
            .filter(|c| format!("catalog:{}", c.game.unwrap_or("")) == what)
            .collect()
    }
}

/// The spawned job body: fetch each asset, then record the terminal phase
/// into `LAST` and release `CURRENT`.
async fn run_download_job(wanted: Vec<&'static Asset>, dir: Option<PathBuf>, what: String) {
    let mut base = 0u64;
    let mut fetched = 0usize;
    let wanted_n = wanted.len();
    let result: Result<(), String> = async {
        let dir = dir.ok_or("no CV_MODEL_DIR")?;
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        for a in wanted.iter().copied() {
            with_current(|j| j.name = a.name.to_string());
            let r = fetch_asset(&dir, a, |got| with_current(|j| j.done = base + got)).await?;
            if r == "fetched" {
                fetched += 1;
            }
            base += a.bytes;
            with_current(|j| j.done = base);
        }
        Ok(())
    }
    .await;
    match result {
        Ok(()) => {
            with_current(|j| {
                j.phase = "done".into();
                j.message = format!(
                    "{fetched} file(s) downloaded, {} already present",
                    wanted_n - fetched
                );
            });
            // A newly installed catalog or model has to be picked up
            // without a restart.
            cvscan::reload("mtg", "");
        }
        Err(e) => {
            tracing::error!("model download failed ({what}): {e}");
            with_current(|j| {
                j.phase = "error".into();
                j.message = e;
            });
        }
    }
    finish_job();
}

/// Move the finished job from `CURRENT` into `LAST` (with `finishedAt`).
fn finish_job() {
    let snap = CURRENT
        .guard()
        .as_ref()
        .map_or(Value::Null, finished_job_value);
    *LAST.guard() = Some(snap);
    *CURRENT.guard() = None;
}

/// fetchAsset: stream to `.tmp`, assert exact size, rename. 'present' short
/// circuits. On any failure the tmp file is removed.
async fn fetch_asset(
    dir: &Path,
    a: &'static Asset,
    on_progress: impl FnMut(u64),
) -> Result<&'static str, String> {
    let dest = dir.join(a.name);
    if std::fs::metadata(&dest).is_ok_and(|m| m.len() == a.bytes) {
        return Ok("present");
    }
    let url = format!("{HF}/{}/resolve/main/{}", a.repo, a.file);
    let partial = format!("{}.tmp", dest.to_string_lossy());
    let result: Result<(u64, Vec<u8>), String> = async {
        let mut url = url;
        let body = 'redirects: {
            for _ in 0..10 {
                let uri = url.parse::<Uri>().map_err(|e| e.to_string())?;
                let req = hyper::Request::builder()
                    .method(hyper::Method::GET)
                    .uri(uri)
                    .header(header::USER_AGENT, HeaderValue::from_static("Mozilla/5.0"))
                    .body(String::new())
                    .map_err(|e| e.to_string())?;
                let res = dl_client()?.request(req).await.map_err(|e| e.to_string())?;
                let status = res.status();
                if status.is_redirection() {
                    if let Some(loc) = res
                        .headers()
                        .get(header::LOCATION)
                        .and_then(|v| v.to_str().ok())
                    {
                        url = crate::catalog_build::join_uri(&url, loc);
                        continue;
                    }
                }
                if !status.is_success() {
                    return Err(format!("HTTP {} fetching {}", status.as_u16(), a.name));
                }
                break 'redirects res.into_body();
            }
            return Err("too many redirects".to_string());
        };
        let bytes = body.collect().await.map_err(|e| e.to_string())?.to_bytes();
        Ok((bytes.len() as u64, bytes.to_vec()))
    }
    .await;
    let (got, buf) = match result {
        Ok(v) => v,
        Err(e) => {
            discard_partial(&partial);
            return Err(e);
        }
    };
    // Progress like the streaming writer: chunk-fed ticks after the body
    // is in hand (counters advance identically for the poll loop).
    tick_progress(&buf, on_progress);
    if got != a.bytes {
        discard_partial(&partial);
        return Err(format!(
            "{} came back {got} bytes, expected {} — refusing to install it",
            a.name, a.bytes
        ));
    }
    std::fs::write(&partial, &buf).map_err(|e| e.to_string())?;
    std::fs::rename(&partial, &dest).map_err(|e| e.to_string())?;
    Ok("fetched")
}

/// Best-effort cleanup of a half-written download.
// IGNORED: a failed unlink of a `.tmp` file is invisible to the caller; the
// next fetch overwrites it, so there is nothing actionable to report.
fn discard_partial(partial: &str) {
    if let Err(e) = std::fs::remove_file(partial) {
        tracing::debug!("could not remove partial download {partial}: {e}");
    }
}

/// Feed the caller's progress hook 64 KiB ticks over a freshly downloaded
/// buffer, matching the streaming writer's tick cadence.
fn tick_progress(buf: &[u8], mut on_progress: impl FnMut(u64)) {
    let mut got_tick = 0u64;
    for chunk in buf.chunks(64 * 1024) {
        got_tick += chunk.len() as u64;
        on_progress(got_tick);
    }
}

type DlClient = hyper_util::client::legacy::Client<
    hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
    String,
>;

fn dl_client() -> Result<&'static DlClient, String> {
    use std::sync::OnceLock;
    static C: OnceLock<Result<DlClient, String>> = OnceLock::new();
    C.get_or_init(build_dl_client)
        .as_ref()
        .map_err(Clone::clone)
}

/// Build the HTTPS client used for admin downloads. Loading native roots
/// genuinely fails when no trust store is present (slim/derived images,
/// `/etc/ssl` bind-mounted away, or a bad `SSL_CERT_*` override), and the
/// client is a lazy `OnceLock` first built on the first admin download —
/// not at startup — so the failure is reported as a job error rather than
/// panicking the spawned task.
fn build_dl_client() -> Result<DlClient, String> {
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_native_roots()
        .map_err(|e| format!("no TLS trust store available: {e}"))?
        .https_or_http()
        .enable_http1()
        .build();
    Ok(
        hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
            .pool_max_idle_per_host(2)
            .build(https),
    )
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

fn json_error(status: StatusCode, msg: &str) -> Response {
    let mut m = Map::new();
    m.insert("error".into(), msg.into());
    json_response(status, &Value::Object(m))
}

/// `requireAdmin` twin: the 403 for API-key or non-admin callers.
fn require_admin(user: &crate::auth::AuthUser) -> Option<Response> {
    if user.via_api_key {
        return Some(json_error(
            StatusCode::FORBIDDEN,
            "API keys cannot access admin endpoints. Use a login session.",
        ));
    }
    if user.role.as_deref() != Some("admin") {
        return Some(json_error(
            StatusCode::FORBIDDEN,
            "Access denied. Administrator privileges required.",
        ));
    }
    None
}

/// GET /api/admin/models + POST /api/admin/models/download.
pub async fn handle_models(State(st): State<AppState>, mut req: Request) -> Response {
    if !(st.db.is_some()
        && (st.cfg.rust_routes.contains("*") || st.cfg.rust_routes.contains("catalog_build")))
    {
        return crate::proxy(State(st), req).await;
    }
    let path = req.uri().path().to_string();
    let is_get = req.method() == axum::http::Method::GET;

    // normalJson ran before the auth gate (server.js chain); parse, Forward
    // on strict-parse failures so Node renders its own page.
    let body_val: Value = if req.method() == axum::http::Method::POST {
        match read_json_body(&st, req).await {
            BodyRead::Proceed(rewound, v) => {
                req = rewound;
                v
            }
            BodyRead::Respond(res) => return res,
        }
    } else {
        Value::Object(Map::new())
    };

    // INFALLIBLE: st.db.is_some() is required by the proxy guard at the top of handle_models
    let pool = st.db.clone().expect("db checked above");
    let headers = req.headers().clone();
    let token = bearer_token(&headers).map(str::to_string);
    let user = match authenticate(&pool, token.as_deref(), is_get) {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    // statsCache.invalidateOnWrite twin: Node bumps before requireAdmin.
    if !is_get {
        crate::stats::on_native_write(&st, user.id);
    }
    if let Some(res) = require_admin(&user) {
        return res;
    }

    // express serves HEAD through router.get (Node-zero only; hybrid keeps
    // HEAD on Node).
    let method = if req.method() == axum::http::Method::HEAD && st.cfg.node_upstream.is_empty() {
        axum::http::Method::GET
    } else {
        req.method().clone()
    };
    match (method, path.as_str()) {
        (axum::http::Method::GET, "/api/admin/models") => {
            json_response(StatusCode::OK, &status(st.model_dir.as_ref()))
        }
        // TOTORO nightly: scan-index refresh status + manual pass.
        (axum::http::Method::GET, "/api/admin/models/scan-index") => {
            json_response(StatusCode::OK, &crate::scan_engine::nightly::status_json())
        }
        (axum::http::Method::POST, "/api/admin/models/scan-index/refresh") => {
            let force = body_val
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            scan_index_refresh(if force {
                ForceRescan::Yes
            } else {
                ForceRescan::No
            })
        }
        (axum::http::Method::POST, "/api/admin/models/download") => {
            start_download_response(&st, &body_val)
        }
        _ => {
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

/// Outcome of the pre-auth `normalJson` body read.
enum BodyRead {
    /// Parsed JSON with the request rewound for the handler.
    Proceed(Request, Value),
    /// A terminal response (413/500 or the Node proxy) to return as-is.
    Respond(Response),
}

/// normalJson twin: read + strict-parse the POST body under the 1 MiB
/// ceiling (REVIEW-auth.md H1), answering/forwarding exactly as the Node
/// chain did before the auth gate.
async fn read_json_body(st: &AppState, req: Request) -> BodyRead {
    // Capped stream read at normalJson's 1mb ceiling. A content-length
    // above the cap (body-parser's immediate 413 arm) answers here for
    // JSON content-types — pre-auth, as Node's global normalJson runs
    // before the auth gate. Non-JSON skips body-parser entirely: the
    // abandoned (empty) body under a cleared content-length is the
    // equivalent request. A chunked stream error past the cap forwards
    // body-less, where Node renders its own verdict (its parser sees the
    // real size and 413s JSON itself).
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
            return BodyRead::Respond(crate::collection_writes::too_large());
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
            return BodyRead::Respond(crate::collection_writes::too_large());
        }
        Err(_) if st.cfg.node_upstream.is_empty() => {
            parts.headers.remove(header::CONTENT_LENGTH);
            axum::body::Bytes::new()
        }
        Err(_) => {
            parts.headers.remove(header::CONTENT_LENGTH);
            let fwd = Request::from_parts(parts, Body::empty());
            return BodyRead::Respond(crate::proxy(State(st.clone()), fwd).await);
        }
    };
    match crate::cardscan::parse_outer_json(&parts.headers, &bytes) {
        Ok(v) => BodyRead::Proceed(Request::from_parts(parts, Body::from(bytes.to_vec())), v),
        // Node-zero: normalJson SyntaxError → global handler 500.
        Err(()) if st.cfg.node_upstream.is_empty() => {
            BodyRead::Respond(crate::collection_writes::internal_error())
        }
        Err(()) => {
            let fwd = Request::from_parts(parts, Body::from(bytes.to_vec()));
            BodyRead::Respond(crate::proxy(State(st.clone()), fwd).await)
        }
    }
}

/// Whether the manual nightly pass must redo entries it would otherwise
/// skip as unchanged (the Node twin's `force` flag).
#[derive(Clone, Copy)]
enum ForceRescan {
    Yes,
    No,
}

/// POST /api/admin/models/scan-index/refresh: 409 without a cardscan data
/// dir, otherwise kick off the nightly pass and answer 202 with its status.
fn scan_index_refresh(force: ForceRescan) -> Response {
    if crate::scan_ocr::data_dir().is_none() {
        return json_error(StatusCode::CONFLICT, "SCRYBOX_CARDSCAN_DATA unset");
    }
    let force = matches!(force, ForceRescan::Yes);
    tokio::spawn(async move {
        // IGNORED: a real refresh failure is recorded by `run_now` into the
        // nightly status the admin polls, and the spawn has no caller to
        // report to. The early returns (`already running`, missing data
        // dir) are NOT recorded there, so they are logged here — and an
        // "already running" rejection is a double-click, not a warning.
        if let Err(e) = crate::scan_engine::nightly::run_now(force, "admin").await {
            if e == "a scan-index refresh is already running" {
                tracing::debug!("scan-index refresh already running: {e}");
            } else {
                tracing::warn!("scan-index refresh failed: {e}");
            }
        }
    });
    json_response(
        StatusCode::ACCEPTED,
        &crate::scan_engine::nightly::status_json(),
    )
}

/// POST /api/admin/models/download: 200 with the fresh progress snapshot,
/// or the 409 `{error, progress}` twin when the job could not start.
fn start_download_response(st: &AppState, body_val: &Value) -> Response {
    let what = body_val.get("what").map_or_else(
        || "models".to_string(),
        |v| crate::catalog_build::js_to_string_pub(Some(v)),
    );
    let mut m = Map::new();
    match start(&what, st.model_dir.clone()) {
        Ok(progress) => {
            m.insert("progress".into(), progress);
            json_response(StatusCode::OK, &Value::Object(m))
        }
        Err(e) => {
            m.insert("error".into(), e.into());
            m.insert("progress".into(), state());
            json_response(StatusCode::CONFLICT, &Value::Object(m))
        }
    }
}

#[cfg(test)]
mod m1_tests {
    use futures_util::FutureExt;

    use super::*;

    #[tokio::test]
    async fn m1_panicking_download_clears_current() {
        *CURRENT.guard() = Some(DlJob {
            what: "models".into(),
            name: "x".into(),
            done: 0,
            total: 1,
            phase: "downloading".into(),
            message: String::new(),
        });
        // Inline catch_unwind drive (same fix as catalog_build's m1 test:
        // JoinHandle completion can race the task future's drop glue under
        // the parallel harness; the guard drop must strictly precede the
        // asserts, and the unwind semantics are identical).
        let res = async {
            let _guard = JobGuard;
            let _held = CURRENT.guard();
            panic!("boom");
        }
        .catch_unwind()
        .await;
        assert!(res.is_err(), "the guarded body must panic");
        assert!(CURRENT.guard().is_none(), "CURRENT stuck after panic");
        assert_eq!(LAST.guard().as_ref().unwrap()["phase"], "error");
    }
}
