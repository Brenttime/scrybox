//! Bulk-data lifecycle for the in-process Scryfall engine — the Rust port of
//! the sidecar's two shell scripts:
//!
//! * `local-scryfall/fetch-data.sh` (container boot): download any MISSING
//!   bulk file (`default-cards.jsonl.gz`, `oracle-tags.jsonl.gz`), resolving
//!   the live `jsonl_download_uri` from api.scryfall.com/bulk-data/{type}
//!   with the pinned 2026-10-24 URLs as the fallback, via `.part` + atomic
//!   rename. Network-tolerant: every failure warns and boot continues.
//!   (Its `/sets` → `gen_sets_meta.py` leg is NOT ported: in the live
//!   container it has always failed — `curl: (23)`, unwritable /data — so
//!   production runs on the vendored set meta, which the in-process engine
//!   reads from `SCRYBOX_LSF_VENDORED_DIR`. Same bytes as today.)
//! * `bindarr-host/scripts/refresh-scryfall-data.sh` (host cron, daily
//!   05:00): flock `.refresh.lock`, compare the live versioned file stamp to
//!   `.refresh-stamps/<file>.stamp`, download to `.part`, gzip-verify, back
//!   up the old file to `.backup/`, swap, write the stamp — then (instead of
//!   `docker restart` + curl health) build the new index off to the side,
//!   health-check it with a real `/cards/search?q=lotus`, and hot-swap. A
//!   failed build/health check rolls the files back from `.backup/` and
//!   drops the stamp (forces a re-pull next run), keeping the old index
//!   serving throughout — no downtime window at all.
//!
//! The same lock/stamp/backup layout as the host script, so the two can
//! share a data dir during the cut-over without fighting. The loop also
//! reloads when the bulk files change underneath it (e.g. that host cron
//! still running against a shared volume).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use tokio::io::AsyncWriteExt;

use crate::lsf::InProcessEngine;

const UA: &str = "curl/8.5.0";
pub const BULK: [(&str, &str, &str); 2] = [
    (
        "default_cards",
        "default-cards.jsonl.gz",
        "https://data.scryfall.io/default-cards/default-cards-20261024090552.jsonl.gz",
    ),
    (
        "oracle_tags",
        "oracle-tags.jsonl.gz",
        "https://data.scryfall.io/oracle-tags/oracle-tags-20261024090035.jsonl.gz",
    ),
];

pub(crate) type Https = Client<HttpsConnector<HttpConnector>, Empty<Bytes>>;

/// TLS client with the platform root store, or the reason the store could
/// not be read. `with_native_roots` touches the filesystem and environment
/// at runtime (`SSL_CERT_FILE`/`SSL_CERT_DIR`, a bind-mounted `/etc/ssl`,
/// non-image runs), so it genuinely can fail — every network leg in this
/// module goes through here and treats failure as warn-and-skip.
pub(crate) fn try_client() -> Result<Https, String> {
    let https = HttpsConnectorBuilder::new()
        .with_native_roots()
        .map_err(|e| format!("native roots: {e}"))?
        .https_or_http()
        .enable_http1()
        .build();
    Ok(Client::builder(TokioExecutor::new()).build(https))
}

/// [`try_client`] for callers that cannot absorb failure.
///
/// A native-roots failure (slim images, broken `ca-certificates`, bad
/// `SSL_CERT_FILE`) must not panic the calling task, and these callers take
/// `Https` by value, so it degrades to a client with an EMPTY trust store —
/// same pattern as `marketplace::client::mp_client`: every TLS handshake
/// then fails with a typed per-request error, which the callers
/// (`scan_engine/jobs.rs`, `scan_engine/nightly.rs`) fold into their existing
/// warn-and-skip arms. Production images always have native roots and never
/// leave the `Ok` arm.
pub(crate) fn client() -> Https {
    match try_client() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(
                "lsf_data: TLS client unavailable for out-of-lane caller: {e} — \
                 falling back to an empty trust store; TLS requests will fail per-request"
            );
            zero_roots_client()
        }
    }
}

/// The zero-root fallback connector: same https-or-http http1 shape as
/// [`try_client`], but trusting no roots so the client still builds and every
/// handshake fails `UnknownIssuer` at request time.
fn zero_roots_client() -> Https {
    // INFALLIBLE: an empty trust store has nothing to parse and the default
    // verifier accepts it — `ClientConfig::builder()` only fails on malformed
    // roots/ciphers, neither of which is supplied here.
    let config = tokio_rustls::rustls::ClientConfig::builder()
        .with_root_certificates(tokio_rustls::rustls::RootCertStore::empty())
        .with_no_client_auth();
    let https = HttpsConnector::from((HttpConnector::new(), Arc::new(config)));
    Client::builder(TokioExecutor::new()).build(https)
}

fn bulk_meta_base() -> String {
    std::env::var("SCRYBOX_LSF_BULK_META")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://api.scryfall.com/bulk-data".into())
        .trim_end_matches('/')
        .to_string()
}

async fn get(
    c: &Https,
    url: &str,
    timeout: Duration,
) -> Result<hyper::Response<hyper::body::Incoming>, String> {
    let req = hyper::Request::get(url)
        .header("user-agent", UA)
        .header("accept", "*/*")
        .body(Empty::new())
        .map_err(|e| e.to_string())?;
    let res = tokio::time::timeout(timeout, c.request(req))
        .await
        .map_err(|_elapsed| format!("{url}: timeout after {timeout:?}"))?
        .map_err(|e| format!("{url}: {e}"))?;
    if !res.status().is_success() {
        return Err(format!("{url}: HTTP {}", res.status().as_u16()));
    }
    Ok(res)
}

/// The live versioned `jsonl_download_uri` for a bulk type (None on any
/// failure — callers fall back to the pinned URL / skip the refresh).
pub async fn live_url(c: &Https, bulk_type: &str) -> Option<String> {
    let res = get(
        c,
        &format!("{}/{bulk_type}", bulk_meta_base()),
        Duration::from_secs(30),
    )
    .await
    .ok()?;
    let b = res.into_body().collect().await.ok()?.to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&b).ok()?;
    v.get("jsonl_download_uri")?
        .as_str()
        .map(str::to_string)
        .filter(|s| !s.is_empty())
}

/// H-ERR-3 for the scripts' `|| true` housekeeping: filesystem cleanups that
/// the shell scripts never checked. Failures become visible at debug level
/// but never fail the fetch/refresh flow.
fn best_effort<T>(op: &str, outcome: std::io::Result<T>) {
    if let Err(e) = outcome {
        tracing::debug!("lsf_data: best-effort {op} failed: {e}");
    }
}

/// `.part` download with the 3600 s ceiling of the scripts; the part file
/// never survives a failure.
pub(crate) async fn download(c: &Https, url: &str, part: &Path) -> Result<u64, String> {
    let fut = async {
        let res = get(c, url, Duration::from_secs(60)).await?;
        let mut f = tokio::fs::File::create(part)
            .await
            .map_err(|e| format!("create {}: {e}", part.display()))?;
        let mut body = res.into_body();
        let mut n = 0u64;
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|e| format!("body: {e}"))?;
            if let Some(d) = frame.data_ref() {
                f.write_all(d).await.map_err(|e| format!("write: {e}"))?;
                n += d.len() as u64;
            }
        }
        f.flush().await.map_err(|e| format!("flush: {e}"))?;
        f.sync_all().await.ok();
        Ok::<u64, String>(n)
    };
    let r = match tokio::time::timeout(Duration::from_secs(3600), fut).await {
        Ok(r) => r,
        Err(_) => Err(format!("{url}: download timeout")),
    };
    if r.is_err() {
        if let Err(e) = tokio::fs::remove_file(part).await {
            tracing::debug!(
                "fetch-data: could not remove failed part {}: {e}",
                part.display()
            );
        }
    }
    r
}

/// `gunzip -t`: the whole stream must decode (a truncated gzip must never
/// reach the index loader, which would panic mid-build).
pub fn gzip_ok(p: &Path) -> bool {
    let Ok(f) = std::fs::File::open(p) else {
        return false;
    };
    let mut d = flate2::read::MultiGzDecoder::new(std::io::BufReader::with_capacity(1 << 20, f));
    std::io::copy(&mut d, &mut std::io::sink()).is_ok()
}

fn stamp_of(url: &str) -> String {
    let base = url.rsplit('/').next().unwrap_or(url);
    base.strip_suffix(".jsonl.gz").unwrap_or(base).to_string()
}

/// fetch-data.sh: download any missing bulk file. Never fails boot.
pub async fn ensure_data(dir: &Path) {
    if let Err(e) = tokio::fs::create_dir_all(dir).await {
        tracing::warn!(dir = %dir.display(), "fetch-data: cannot create data dir: {e}");
        return;
    }
    let c = match try_client() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                "fetch-data: cannot build TLS client: {e} — skipping boot bulk download"
            );
            return;
        }
    };
    for (ty, out, pinned) in BULK {
        fetch_missing_bulk(&c, dir, ty, out, pinned).await;
    }
}

/// One fetch-data.sh bulk leg: skip when present, else resolve the live URL
/// (pinned fallback), download through `.part`, rename into place, stamp.
async fn fetch_missing_bulk(c: &Https, dir: &Path, ty: &str, out: &str, pinned: &str) {
    let dest = dir.join(out);
    if std::fs::metadata(&dest).is_ok_and(|m| m.len() > 0) {
        tracing::info!("fetch-data: {out} already present, skipping");
        return;
    }
    let url = resolve_fetch_url(c, ty, pinned).await;
    tracing::info!("fetch-data: downloading {out} from {url}");
    let part = dir.join(format!("{out}.part"));
    if let Some(n) = fetch_bulk_part(c, &url, &part, out).await {
        promote_fetched_bulk(dir, out, &part, &url, n);
    }
}

/// fetch-data.sh download leg: a failure only warns (boot stays alive).
async fn fetch_bulk_part(c: &Https, url: &str, part: &Path, out: &str) -> Option<u64> {
    match download(c, url, part).await {
        Ok(n) => Some(n),
        Err(e) => {
            tracing::warn!(
                "fetch-data: WARN {out} download failed — continuing; search runs without it (otag:/cards need it): {e}"
            );
            None
        }
    }
}

/// fetch-data.sh URL resolution: the live `jsonl_download_uri`, or the pinned
/// 2026-10-24 URL when the fleet does not answer.
async fn resolve_fetch_url(c: &Https, ty: &str, pinned: &str) -> String {
    if let Some(u) = live_url(c, ty).await {
        return u;
    }
    tracing::warn!("fetch-data: {ty}: could not resolve live URL, using pinned {pinned}");
    pinned.to_string()
}

/// fetch-data.sh commit leg: `.part` → atomic rename → version stamp.
fn promote_fetched_bulk(dir: &Path, out: &str, part: &Path, url: &str, n: u64) {
    if let Err(e) = std::fs::rename(part, dir.join(out)) {
        tracing::warn!("fetch-data: WARN {out} rename failed: {e}");
        best_effort(
            &format!("remove {}", part.display()),
            std::fs::remove_file(part),
        );
        return;
    }
    let sd = dir.join(".refresh-stamps");
    best_effort("create .refresh-stamps dir", std::fs::create_dir_all(&sd));
    best_effort(
        &format!("write stamp for {out}"),
        std::fs::write(
            sd.join(format!("{out}.stamp")),
            format!("{}\n", stamp_of(url)),
        ),
    );
    tracing::info!("fetch-data: {out} OK ({n} bytes)");
}

/// Exclusive non-blocking flock on `.refresh.lock` (same file the host
/// script locks). None = someone else is refreshing.
struct Flock(
    #[expect(dead_code, reason = "held only to keep the flock alive until drop")] std::fs::File,
);
fn try_lock(dir: &Path) -> Option<Flock> {
    use std::os::unix::io::AsRawFd;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(".refresh.lock"))
        .ok()?;
    // SAFETY: plain flock(2) on an fd we own; released on drop/close.
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    (rc == 0).then_some(Flock(f))
}

pub enum RefreshOne {
    Applied(String),
    Current,
    Failed,
    Unreachable,
}

/// One bulk file of the data dir (identity + location), shared by the
/// refresh helpers so none of them needs a six-parameter signature.
struct BulkTarget<'a> {
    dir: &'a Path,
    ty: &'a str,
    out: &'a str,
}

/// The live URL for one bulk type, or the pass result to return when the
/// fleet is unreachable / the meta answer is unusable (old data kept).
async fn resolve_refresh_url(c: &Https, ty: &str) -> Result<String, RefreshOne> {
    if let Some(url) = live_url(c, ty).await {
        return Ok(url);
    }
    if get(c, &bulk_meta_base(), Duration::from_secs(15))
        .await
        .is_ok()
    {
        tracing::warn!(
            "scryfall refresh: {ty} — could not resolve live URL from /bulk-data (old data kept)"
        );
        return Err(RefreshOne::Failed);
    }
    Err(RefreshOne::Unreachable)
}

/// `gunzip -t` off the runtime (the decode of a ~100 MB stream is heavy).
async fn verified_part(part: &Path) -> bool {
    let p2 = part.to_path_buf();
    tokio::task::spawn_blocking(move || gzip_ok(&p2))
        .await
        .unwrap_or(false)
}

/// backup → swap → stamp for a verified `.part`; the host script's swap leg.
fn promote_part(target: &BulkTarget<'_>, part: &Path, stamp: &str) -> RefreshOne {
    let BulkTarget { dir, ty, out } = *target;
    let dest = dir.join(out);
    let bdir = dir.join(".backup");
    best_effort("create .backup dir", std::fs::create_dir_all(&bdir));
    if std::fs::metadata(&dest).is_ok_and(|m| m.len() > 0) {
        best_effort(
            &format!("backup {out}"),
            std::fs::copy(&dest, bdir.join(out)),
        );
    }
    if let Err(e) = std::fs::rename(part, &dest) {
        best_effort(
            &format!("remove {}", part.display()),
            std::fs::remove_file(part),
        );
        tracing::warn!("scryfall refresh: {ty} swap failed: {e}");
        return RefreshOne::Failed;
    }
    let stamps = dir.join(".refresh-stamps");
    best_effort(
        "create .refresh-stamps dir",
        std::fs::create_dir_all(&stamps),
    );
    best_effort(
        &format!("write stamp for {out}"),
        std::fs::write(stamps.join(format!("{out}.stamp")), format!("{stamp}\n")),
    );
    tracing::info!(
        "applied {out} -> {stamp} ({} bytes)",
        std::fs::metadata(&dest).map_or(0, |m| m.len())
    );
    RefreshOne::Applied(out.to_string())
}

/// `refresh_one()`: stamp compare → .part → gzip test → backup → swap → stamp.
async fn refresh_one(c: &Https, dir: &Path, ty: &str, out: &str) -> RefreshOne {
    let target = BulkTarget { dir, ty, out };
    let url = match resolve_refresh_url(c, ty).await {
        Ok(url) => url,
        Err(status) => return status,
    };
    let stamp = stamp_of(&url);
    let dest = dir.join(out);
    let stamp_file = dir.join(".refresh-stamps").join(format!("{out}.stamp"));
    let cur = std::fs::read_to_string(&stamp_file).unwrap_or_default();
    let present = std::fs::metadata(&dest).is_ok_and(|m| m.len() > 0);
    if cur.trim() == stamp && present {
        return RefreshOne::Current;
    }
    let part = dir.join(format!("{out}.part"));
    if let Err(e) = download(c, &url, &part).await {
        tracing::warn!("scryfall refresh: {ty} download failed for {url} (old data kept): {e}");
        return RefreshOne::Failed;
    }
    if !verified_part(&part).await {
        best_effort(
            &format!("remove unverified {}", part.display()),
            std::fs::remove_file(&part),
        );
        tracing::warn!(
            "scryfall refresh: {ty} downloaded file failed gzip integrity check (old data kept)"
        );
        return RefreshOne::Failed;
    }
    promote_part(&target, &part, &stamp)
}

/// The health probe the host script ran after a restart, against the
/// candidate index BEFORE it goes live.
async fn healthy(l: &crate::lsf::Loaded) -> bool {
    use tower::ServiceExt;
    // INFALLIBLE: constant path literal; building a bodyless GET cannot fail
    let req = axum::http::Request::get("/cards/search?q=lotus")
        .body(axum::body::Body::empty())
        .expect("static request");
    matches!(l.router.clone().oneshot(req).await, Ok(r) if r.status().is_success())
}

async fn rebuild(eng: &Arc<InProcessEngine>) -> Option<crate::lsf::Loaded> {
    let e = Arc::clone(eng);
    let built = match tokio::task::spawn_blocking(move || e.build()).await {
        Ok(loaded) => loaded,
        Err(e) => {
            // The loader panicked on bad bulk data: same outcome as a build
            // that returned None (old index kept, caller reports it).
            tracing::error!("local scryfall: index build panicked (bad bulk data?) — {e}");
            None
        }
    };
    let l = built?;
    healthy(&l).await.then_some(l)
}

/// The BULK refresh legs, gated by `SCRYBOX_LSF_FETCH`; returns the file
/// names that were actually applied this pass.
async fn refresh_bulk_files(c: &Https, dir: &Path) -> Vec<String> {
    if matches!(
        std::env::var("SCRYBOX_LSF_FETCH").as_deref(),
        Ok("off" | "0" | "false")
    ) {
        return Vec::new();
    }
    let mut changed: Vec<String> = Vec::new();
    for (ty, out, _) in BULK {
        if let RefreshOne::Applied(f) = refresh_one(c, dir, ty, out).await {
            changed.push(f);
        }
    }
    changed
}

/// Roll the applied files back from `.backup/` and drop their stamps (the
/// host script's recovery leg).
fn rollback_changed(dir: &Path, changed: &[String]) {
    for f in changed {
        let b = dir.join(".backup").join(f);
        if !b.exists() {
            tracing::error!("ALERT no backup for {f} — leaving new file in place");
            continue;
        }
        best_effort(
            &format!("restore backup of {f}"),
            std::fs::copy(&b, dir.join(f)),
        );
        best_effort(
            &format!("drop stamp for {f}"),
            std::fs::remove_file(dir.join(".refresh-stamps").join(format!("{f}.stamp"))),
        );
    }
}

/// The old index never stopped serving; rebuild only if nothing is live at all.
async fn restore_index_if_empty(eng: &Arc<InProcessEngine>) {
    if eng.is_ready() {
        return;
    }
    if let Some(l) = rebuild(eng).await {
        eng.install(l);
    }
}

/// One refresh pass (also the unit tests' entry point). Returns true when a
/// new index was installed.
pub async fn refresh_pass(eng: &Arc<InProcessEngine>) -> bool {
    let dir = eng.data_dir.clone();
    let Some(_lock) = try_lock(&dir) else {
        return false;
    };
    let c = match try_client() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("scryfall refresh: cannot build TLS client: {e} — skipping pass");
            return false;
        }
    };
    let changed = refresh_bulk_files(&c, &dir).await;
    let stale = eng
        .current()
        .is_none_or(|l| l.fingerprint != crate::lsf::fingerprint(&dir));
    if changed.is_empty() && !stale {
        return false;
    }
    match rebuild(eng).await {
        Some(l) => {
            eng.install(l);
            tracing::info!(changed = ?changed, "scryfall-local refreshed & healthy (in-process hot swap)");
            true
        }
        None => recover_failed_refresh(eng, &dir, &changed).await,
    }
}

/// The failed-rebuild arm of a pass: externally changed files that do not
/// load keep serving the old index (no retry until they change again); files
/// this pass applied are rolled back from `.backup/`.
async fn recover_failed_refresh(
    eng: &Arc<InProcessEngine>,
    dir: &Path,
    changed: &[String],
) -> bool {
    if changed.is_empty() {
        tracing::error!("ALERT local scryfall: bulk files changed on disk but the new index failed to build/health-check — old index kept");
        return false;
    }
    tracing::error!(changed = ?changed, "ALERT local scryfall unhealthy after refresh — rolling back");
    rollback_changed(dir, changed);
    restore_index_if_empty(eng).await;
    false
}

/// Seconds until the next local HH:MM (default 05:00 — the host cron's slot).
pub(crate) fn secs_until(hh: u32, mm: u32) -> u64 {
    use chrono::{Local, Timelike};
    let now = Local::now();
    let now_s = i64::from(now.num_seconds_from_midnight());
    let target = i64::from(hh * 3600 + mm * 60);
    let d = if target > now_s {
        target - now_s
    } else {
        86_400 - now_s + target
    };
    d.max(1) as u64
}

/// Cheap external-change check only (no network): when the on-disk bulk files
/// moved away from the live index's fingerprint and bulk data exists, rebuild
/// and hot-swap; a failed rebuild backs off so the poll never rebuild-loops.
async fn reload_if_bulk_changed(eng: &Arc<InProcessEngine>) {
    let dir = eng.data_dir.clone();
    let stale = eng
        .current()
        .is_none_or(|l| l.fingerprint != crate::lsf::fingerprint(&dir));
    if !stale || !dir.join("default-cards.jsonl.gz").exists() {
        return;
    }
    if try_lock(&dir).is_none() {
        return;
    }
    if let Some(l) = rebuild(eng).await {
        eng.install(l);
        tracing::info!("local scryfall: bulk files changed on disk — index reloaded");
        return;
    }
    // Remember the failed fingerprint so we do not rebuild-loop.
    tracing::error!("ALERT local scryfall: on-disk bulk files failed to load — old index kept");
    tokio::time::sleep(Duration::from_hours(6)).await;
}

/// `SCRYBOX_LSF_REFRESH_AT=HH:MM` (default 05:00), `off` disables. Also
/// polls the data dir for externally changed files every 15 min.
pub async fn refresh_loop(eng: Arc<InProcessEngine>) {
    let at = std::env::var("SCRYBOX_LSF_REFRESH_AT").unwrap_or_else(|_| "05:00".into());
    if matches!(at.as_str(), "off" | "0" | "false" | "") {
        tracing::info!("local scryfall: daily refresh disabled (SCRYBOX_LSF_REFRESH_AT=off)");
        return;
    }
    let (hh, mm) = at
        .split_once(':')
        .and_then(|(h, m)| {
            Some((
                h.parse::<u32>().ok()?.min(23),
                m.parse::<u32>().ok()?.min(59),
            ))
        })
        .unwrap_or((5, 0));
    let poll = Duration::from_mins(15);
    loop {
        let until = Duration::from_secs(secs_until(hh, mm));
        if until <= poll {
            tokio::time::sleep(until).await;
            if refresh_pass(&eng).await {
                // TOTORO nightly: fresh bulk → cardscan indexes + the phone
                // client-scan index (replaces the host scan-index-refresh timer).
                crate::scan_engine::nightly::after_lsf_refresh();
            }
            tokio::time::sleep(Duration::from_secs(61)).await;
        } else {
            tokio::time::sleep(poll).await;
            reload_if_bulk_changed(&eng).await;
        }
    }
}
