//! GET /api/stats: auth, cache probe, single-flight join, ETag/gzip
//! response (the byte-parity contract's last mile).

use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::extract::State;
use axum::http::header;
use axum::http::HeaderValue;
use axum::http::Method;
use axum::http::StatusCode;
use axum::response::Response;
use bytes::Bytes;

use crate::collection::etag_matches;
use crate::collection::wants_encoding;
use crate::db::DbPool;
use crate::util::json_error;
use crate::AppState;

use super::cache::StatsCache;
use super::cache::StatsEntry;
use super::warm::compute_and_store;

pub async fn handle(method: Method, State(st): State<AppState>, req: Request) -> Response {
    // Express answers GET (and HEAD) on exactly '/stats' — the handler reads
    // no query parameters (the cache name is the constant 'stats'). Anything
    // else this mount caught — HEAD, POST, '/stats/', the /stats/* sub-routes
    // — goes to Node untouched; a proxied response is byte-perfect by
    // construction.
    if method != Method::GET || req.uri().path() != "/api/stats" || !st.owns("stats") {
        return crate::proxy(State(st.clone()), req).await;
    }
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st.clone()), req).await;
    };
    let headers = req.headers();

    // authenticateToken runs before the route in Node (Bearer session token;
    // API keys are GET-only, which this path is). Same 401/403 bodies.
    // REVIEW M5: async checkout so neither the lookup nor a pool stall can
    // freeze the runtime worker.
    let token = crate::auth::bearer_token(headers).map(str::to_string);
    let user = match crate::auth::authenticate_async(&pool, token.as_deref(), true).await {
        Ok(u) => u,
        Err(res) => return res,
    };

    let inm = headers
        .get("if-none-match")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let ae = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let (origin, entry) =
        match resolve_body(Arc::clone(&pool), Arc::clone(&st.stats_cache), user.id).await {
            Ok(v) => v,
            Err(e) => {
                // stats.js catch: console.error + 500 { error: 'Failed to compute statistics' }
                tracing::error!(error = %e, "stats computation failed");
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to compute statistics",
                );
            }
        };

    serve(&entry, origin, inm.as_deref(), ae.as_deref())
}

/// Whether `/api/stats` served a cached body or computed one, feeding the
/// `X-Stats-Cache` header exactly as Node's pre-`res.json` assignment did.
#[derive(Copy, Clone)]
enum CacheState {
    Hit,
    Miss,
}

/// statsCache.getOrCompute parity: probe the key, then on a miss run the
/// coalesced build (with the stale-while-revalidate branch). Node computes
/// (gen, rev) at request start; a bump racing the computation lands on the
/// NEXT request's key, exactly like Node's `cached()` wrapper.
async fn resolve_body(
    pool: Arc<DbPool>,
    cache: Arc<StatsCache>,
    user_id: i64,
) -> Result<(CacheState, Arc<StatsEntry>), String> {
    // Phase 1: resolve the cache key and probe.
    let (hit, key) = probe_cache(&pool, &cache, user_id).await?;
    if let Some(entry) = hit {
        return Ok((CacheState::Hit, entry));
    }
    // Phase 2: coalesced regeneration — every concurrent miss on this
    // key awaits ONE build_body via the shared OnceCell slot.
    rebuild_entry(pool, cache, key, user_id)
        .await
        .map(|entry| (CacheState::Miss, entry))
}

/// Phase 1 of `resolve_body`: the cheap hit leg.
async fn probe_cache(
    pool: &Arc<DbPool>,
    cache: &StatsCache,
    user_id: i64,
) -> Result<(Option<Arc<StatsEntry>>, String), String> {
    // REVIEW M5 (iter-82 follow-up): this ran `pool.get()` INLINE on
    // the runtime worker — under the ALL_mixed load the live cap
    // saturated and each cold /api/stats request parked a worker on the
    // pool Condvar, freezing the whole runtime (unrelated routes, incl.
    // the RMW storm, then timed out at 000). Async checkout: idle-only
    // pop on the worker, full get() on the blocking pool.
    let conn = pool
        .get_async()
        .await
        .map_err(|e| format!("read pool: {e}"))?;
    let gen = cache.touch(user_id);
    let rev = StatsCache::db_revision(&conn);
    let key = StatsCache::key_for(user_id, gen, rev.as_deref());
    Ok((cache.get(&key), key))
}

/// Phase 2 of `resolve_body`: the coalesced miss leg.
///
/// Stale-while-revalidate (iter 12): if the user has a body computed
/// within `STALE_GRACE` (the common case — a write just bumped the rev
/// counter), serve it immediately and rebuild this key in the background.
/// The ~0.6 s dashboard aggregate never lands on a request's critical
/// path again until the grace window expires or the cache is cold, at
/// which point we block and compute exactly as before. Nobody observes
/// data older than Node itself would have spent computing it;
/// steady-state (no writes) bodies are unchanged and byte-identical, and
/// the X-Stats-Cache header keeps Node's answer for this instant ('miss'
/// — Node had no entry either).
async fn rebuild_entry(
    pool: Arc<DbPool>,
    cache: Arc<StatsCache>,
    key: String,
    user_id: i64,
) -> Result<Arc<StatsEntry>, String> {
    let (slot, guard) = crate::flight::slot_guarded(&cache, &key);
    let init_cache = Arc::clone(&cache);
    let init_pool = Arc::clone(&pool);
    let init_key = key.clone();
    let init = move || async move {
        let c = Arc::clone(&init_cache);
        let p = Arc::clone(&init_pool);
        let k = init_key.clone();
        // Budget-gated compute (iter 25): covers BOTH users of this
        // init — the SWR background rebuild and the blocking cold
        // path. Waiters on the same slot never reach here.
        let _permit = c.build_permit().await;
        let r = tokio::task::spawn_blocking(move || compute_and_store(&c, &p, user_id, k))
            .await
            .map_err(|e| format!("stats task panicked: {e}"))?;
        Ok(r)
    };
    if let Some(stale) = cache.stale_for(user_id) {
        let bg_slot = Arc::clone(&slot);
        tokio::spawn(async move {
            match bg_slot.get_or_try_init(init).await {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => tracing::error!(error = %e, "stats background build failed"),
                Err(e) => tracing::error!(error = %e, "stats background build failed"),
            }
            drop(guard);
        });
        return Ok(stale);
    }
    let res: Result<&Result<Arc<StatsEntry>, String>, String> = slot.get_or_try_init(init).await;
    drop(guard);
    // get_or_try_init nests: outer Err carries a clone of the init error
    // (E: Clone), outer Ok wraps the stored Result<Arc<StatsEntry>, String>.
    match res {
        Ok(Ok(e)) => Ok(Arc::clone(e)),
        Ok(Err(e)) => Err(e.clone()),
        Err(e) => Err(e),
    }
}

/// The response half of the Node handler: cache-hit header, then the
/// Express freshness check (304 short-circuit), then conditional gzip.
fn serve(entry: &StatsEntry, origin: CacheState, inm: Option<&str>, ae: Option<&str>) -> Response {
    let cache_header: HeaderValue = HeaderValue::from_static(match origin {
        CacheState::Hit => "hit",
        CacheState::Miss => "miss",
    });

    // Express: res.json stamps the ETag, then the freshness check short-
    // circuits to 304 (X-Stats-Cache stays on the response — Node sets it
    // before res.json runs).
    if let Some(tag) = inm {
        if etag_matches(Some(tag), &entry.etag) {
            let parts = Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header(header::ETAG, entry.etag.as_str())
                .header("x-stats-cache", cache_header);
            // INFALLIBLE: static status/headers plus the hex-shaped body ETag
            // (visible ASCII); Builder::body never fails for a Body::empty().
            return parts.body(Body::empty()).expect("valid response parts");
        }
    }

    let raw_len = entry.raw.len();
    let use_gzip = entry.gz.is_some() && wants_encoding(ae, "gzip", raw_len);
    let body_bytes: Bytes = match (&entry.gz, use_gzip) {
        (Some(gz), true) => gz.clone(),
        _ => entry.raw.clone(),
    };

    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::ETAG, entry.etag.as_str())
        .header("x-stats-cache", cache_header);
    if use_gzip {
        resp = resp
            .header(header::CONTENT_ENCODING, "gzip")
            .header(header::VARY, "Accept-Encoding");
    }
    // INFALLIBLE: static status/headers (the etag is hex-shaped, visible ASCII);
    // Builder::body never fails for a body built from Bytes.
    resp.body(Body::from(body_bytes))
        .expect("valid response parts")
}
