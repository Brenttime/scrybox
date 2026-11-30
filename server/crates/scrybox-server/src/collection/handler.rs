//! The route: auth, revision probe, ETag negotiation (route revision tag or
//! Express-default body tag), coalesced build, encoding negotiation, response.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header;
use axum::http::HeaderValue;
use axum::http::Method;
use axum::http::StatusCode;
use axum::response::Response;
use bytes::Bytes;

use crate::auth;
use crate::db::DbPool;
use crate::util::json_error;
use crate::AppState;

use super::cache::slot_key;
use super::cache::CacheEntry;
use super::cache::CollectionCache;
use super::cache::RevPair;
use super::etag::collection_etag;
use super::etag::etag_matches;
use super::etag::wants_encoding;
use super::params::parse_params;
use super::params::CollectionParams;


/// Revision probe: single indexed read; also the cache invalidator.
/// Alloc shapes (full, include_allocation=1) additionally probe the deck
/// counter on the SAME connection — their checked_out_qty comes from
/// decks/deck_cards, which bump deck_list_revision only (C1).
/// REVIEW M5: async checkout so the probe never parks the worker.
async fn probe_revisions(pool: &Arc<DbPool>, p: &CollectionParams) -> (Option<i64>, Option<i64>) {
    match pool.get_async().await {
        Ok(c) => (
            crate::db::current_revision(&c).ok().flatten(),
            p.needs_alloc()
                .then(|| crate::db::current_deck_revision(&c).ok().flatten())
                .flatten(),
        ),
        Err(_) => (None, None),
    }
}

/// Paginated non-alloc shapes carry the route's own revision ETag
/// (`utils/collectionEtag.js`); a match is answered 304 immediately. The
/// emitted headers are appended to `extra_headers` (consumed on 304).
fn route_revision_etag(
    p: &CollectionParams,
    rev: Option<i64>,
    user_id: i64,
    uri: &axum::http::Uri,
    raw_query: &Option<String>,
    inm: Option<&str>,
    extra_headers: &mut Vec<(header::HeaderName, HeaderValue)>,
) -> Option<Response> {
    if !p.paginated || p.alloc {
        return None;
    }
    let rev = rev?;
    let qh_input = match raw_query {
        Some(qs) => qs.clone(),
        None => uri.path().to_string(),
    };
    let tag = collection_etag(rev, user_id, &qh_input);
    // INFALLIBLE: tags are ASCII (`W/"col-..."` over base36/base64url only)
    extra_headers.push((header::ETAG, HeaderValue::from_str(&tag).expect("ascii etag")));
    // INFALLIBLE: static ASCII literal
    extra_headers.push((header::CACHE_CONTROL, HeaderValue::from_str("private, no-cache").expect("ascii literal")));
    if !etag_matches(inm, &tag) {
        return None;
    }
    let mut b = Response::builder().status(StatusCode::NOT_MODIFIED);
    for (k, v) in extra_headers.drain(..) {
        b = b.header(k, v);
    }
    // INFALLIBLE: empty body with static headers
    b.body(Body::empty()).ok()
}

/// Untagged paths still get Express's default body ETag, so a conditional
/// GET replays as a 304 from cache instead of resending (for the full
/// collection, ~27 MB). Node's `res.json()` does the same, minus the cost.
/// The tag is appended to `extra_headers` (consumed on 304).
fn body_etag_304(
    entry: &CacheEntry,
    inm: Option<&str>,
    extra_headers: &mut Vec<(header::HeaderName, HeaderValue)>,
) -> Option<Response> {
    let tag = entry.etag.clone();
    // INFALLIBLE: stored tags are ASCII (body_etag output)
    extra_headers.push((header::ETAG, HeaderValue::from_str(&tag).expect("ascii etag")));
    if !etag_matches(inm, &tag) {
        return None;
    }
    // INFALLIBLE: empty body with an ASCII static tag
    Response::builder()
        .status(StatusCode::NOT_MODIFIED)
        .header(header::ETAG, HeaderValue::from_str(&tag).expect("ascii etag"))
        .body(Body::empty())
        .ok()
}

/// Coalesced regeneration (stats.rs pattern): every concurrent miss on this
/// key awaits ONE build through a shared OnceCell slot, gated by the
/// cross-key build semaphore. Returns the entry, or the build error for the
/// route's 500.
async fn build_shared_entry(
    cache: &Arc<CollectionCache>,
    pool: &Arc<DbPool>,
    key: &str,
    p: &CollectionParams,
    rp: RevPair,
) -> Result<Arc<CacheEntry>, String> {
    let skey = slot_key(key, rp);
    let (slot, slot_guard) = crate::flight::slot_guarded(cache, &skey);
    let init_cache = Arc::clone(cache);
    let init_pool = Arc::clone(pool);
    let init_key = key.to_string();
    let init_p = p.clone();
    let res: Result<&Result<Arc<CacheEntry>, String>, String> = slot
        .get_or_try_init(move || async move {
            let _permit = init_cache.build_permit().await;
            let r = tokio::task::spawn_blocking(move || -> Result<Arc<CacheEntry>, String> {
                init_cache.build_and_store(&init_pool, &init_p, init_key, rp)
            })
            .await
            .map_err(|e| format!("collection build task panicked: {e}"))?;
            Ok(r)
        })
        .await;
    drop(slot_guard);
    // get_or_try_init nests: outer Err carries a clone of the init error,
    // outer Ok wraps the stored Result<Arc<CacheEntry>, String>.
    match res {
        Ok(Ok(e)) => Ok(Arc::clone(e)),
        Ok(Err(e)) => Err(e.clone()),
        Err(e) => Err(e),
    }
}

/// Body + encoding negotiation (compression@1.x behaviour): gzip when
/// `Accept-Encoding` offers it and the body clears the threshold, raw
/// otherwise; a gzip failure falls back to raw. `None` = even the raw body
/// failed (route 500).
async fn serve_body(st: &AppState, entry: &CacheEntry, ae: Option<&str>) -> Option<(Bytes, Option<&'static str>)> {
    let gz_attempted = wants_encoding(ae, "gzip", entry.raw_len);
    if gz_attempted {
        // Compressed on first demand (small shapes), then shared by every
        // later hit; large shapes already hold the stored gz copy (M4).
        // Members compress in parallel (see gzip_members).
        match entry.gz_body().await {
            Ok(gz) => {
                st.collection_cache.account_encoded();
                return Some((gz, Some("gzip")));
            }
            Err(e) => tracing::error!(error = %e, "collection gzip failed; serving raw"),
        }
    }
    match entry.raw_body().await {
        Ok(raw) => Some((raw, None)),
        Err(e) => {
            if gz_attempted {
                tracing::error!(error = %e, "collection raw fallback failed");
            } else {
                tracing::error!(error = %e, "collection identity inflate failed");
            }
            None
        }
    }
}

pub async fn handle(method: Method, State(st): State<AppState>, req: Request) -> Response {
    // The port only owns GET; POST/PUT/DELETE keep their Node home.
    if method != Method::GET {
        return crate::proxy(State(st.clone()), req).await;
    }
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st.clone()), req).await;
    };
    let headers = req.headers();
    let uri = req.uri().clone();

    // authenticate (REVIEW M5: async checkout — idle pop on the worker,
    // blocking-pool hop when none is idle; never pins the worker).
    let token = auth::bearer_token(headers).map(|s| s.to_string());
    let user = match auth::authenticate_async(&pool, token.as_deref(), true).await {
        Ok(u) => u,
        Err(res) => return res,
    };

    let raw_query = uri.query().map(|s| s.to_string());
    let p = parse_params(user.id, raw_query.as_deref());
    let inm = headers.get("if-none-match").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
    let ae = headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).map(|s| s.to_string());

    let (rev, deck_rev) = probe_revisions(&pool, &p).await;

    let mut extra_headers: Vec<(header::HeaderName, HeaderValue)> = Vec::new();
    // True when the route's own revision tag was emitted; Express's default
    // body tag must not shadow it (Node sets ETag once, route-first).
    let route_tagged = p.paginated && !p.alloc && rev.is_some();
    if let Some(not_mod) = route_revision_etag(&p, rev, user.id, &uri, &raw_query, inm.as_deref(), &mut extra_headers) {
        return not_mod;
    }

    let key = p.cache_key();
    // Refresher candidate bookkeeping (see `spawn_refresher`).
    st.collection_cache.touch(&p);
    let rp = RevPair::for_shape(&p, rev, deck_rev);
    let entry: Arc<CacheEntry> = match st.collection_cache.get(&key, rp) {
        Some(e) => e,
        None => match build_shared_entry(&st.collection_cache, &pool, &key, &p, rp).await {
            Ok(e) => e,
            Err(e) => {
                tracing::error!(error = %e, "collection build failed");
                return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to fetch collection");
            }
        },
    };

    if !route_tagged {
        if let Some(not_mod) = body_etag_304(&entry, inm.as_deref(), &mut extra_headers) {
            return not_mod;
        }
    }

    let Some((body, encoding)) = serve_body(&st, &entry, ae.as_deref()).await else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to fetch collection");
    };

    let mut b = Response::builder().status(StatusCode::OK).header(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    if let Some(enc) = encoding {
        b = b.header(header::CONTENT_ENCODING, HeaderValue::from_static(enc))
            .header(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    for (k, v) in extra_headers {
        b = b.header(k, v);
    }
    if p.paginated && !p.count_zero {
        if let Some(total) = entry.total {
            b = b
                // INFALLIBLE: decimal digits are a valid header value
                .header("x-total-count", HeaderValue::from_str(&total.to_string()).expect("decimal total"))
                .header("access-control-expose-headers", HeaderValue::from_static("X-Total-Count"));
        }
    }
    // INFALLIBLE: Body::from(Vec<u8>/Bytes) never fails to build
    b.body(Body::from(body)).expect("infallible response body")
}

