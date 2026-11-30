//! The collection-scope legs: field-filter (`serve_owned`), free-text q
//! (`serve_collq`), its Node-free outage fallback, and the local SQLite
//! answer legs (`serve_local`).

use std::sync::Arc;

use axum::{
    extract::{Request, State},
    http::StatusCode,
    response::Response,
};
use bytes::Bytes;

use crate::collection::{body_etag, gzip_bytes};
use crate::db::DbPool;
use crate::util::json_error;
use crate::{collq, AppState};

use super::super::cache::{CatalogMeta, SearchEntry};
use super::super::plan::CollectionOwned;
use super::super::sql::build_owned_body;
use super::{probe_revision, CondHeaders};

/// The collection field-filter leg for one planned request: rev-gated
/// response cache over (params, revision), one pure-SQL build. Nothing here
/// ever proxies: Node answers the same query from the same tables, and empty
/// rows are Node's `[]` too. A SQL failure mirrors Node's route-catch 500
/// 'Search failed'.
pub(super) async fn serve_owned(
    st: AppState,
    pool: Arc<DbPool>,
    o: Box<CollectionOwned>,
    cond: CondHeaders,
) -> Response {
    let rev_i = probe_revision(&pool).await.unwrap_or(-1);

    let key = o.cache_key();
    if let Some(e) = st.search_cache.get(&key, rev_i) {
        return cond.respond(&e, None);
    }

    // Single-flight like the other legs: the stampede on one cold key shares
    // one query. `Ok(None)` (never produced here) would mean "proxy".
    let cache = Arc::clone(&st.search_cache);
    let slot_key = format!("{key}\u{0}{rev_i}");
    let (slot, slot_guard) = crate::flight::slot_guarded(&cache, &slot_key);
    let init_cache = Arc::clone(&cache);
    let build_pool = Arc::clone(&pool);
    let build_o = (*o).clone();
    let res: Result<&Result<Option<Arc<SearchEntry>>, String>, String> = slot
        .get_or_try_init(move || async move {
            // Budget-gated compute (iter 25), twin of the collection cache.
            let _permit = init_cache.build_permit().await;
            let built =
                tokio::task::spawn_blocking(move || build_owned_body(&build_pool, &build_o))
                    .await
                    .unwrap_or_else(|e| {
                        Err(format!("collection-owned build task panicked: {e}"))
                    })?;
            let entry = plain_entry(Bytes::from(built), rev_i, "cache");
            Ok(Ok(Some(init_cache.insert(key, entry))))
        })
        .await;
    drop(slot_guard);
    match res {
        Ok(Ok(Some(e))) => cond.respond(e, None),
        // INFALLIBLE: the init above only ever yields Ok(Ok(Some(_))) or an outer Err
        Ok(Ok(None)) => unreachable!("collection-owned build never proxies"),
        Ok(Err(ref e)) | Err(ref e) => {
            tracing::error!(error = %e, "collection-owned build failed");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed")
        }
    }
}

/// A freshly built entry over `raw` (no total, no stale rows, no X-Source,
/// no catalog headers); callers override `x_source` / `catalog`.
fn plain_entry(raw: Bytes, rev: i64, source: &'static str) -> SearchEntry {
    let etag = body_etag(&raw);
    let gz = gzip_bytes(&raw);
    SearchEntry {
        rev,
        raw,
        gz,
        etag,
        total: None,
        source,
        x_source: false,
        catalog: None,
        stale: Arc::new(Vec::new()),
    }
}

/// The collection-scope q leg for one planned request: rev-gated response
/// cache over (params, revision), names from the shared
/// `collectionQueryCache` (single-flight walk inside `collq::get_names`),
/// owned intersect + shaping in one pinned read transaction. Node-owned
/// outcomes proxy verbatim.
pub(super) async fn serve_collq(
    st: AppState,
    req: Request,
    pool: Arc<DbPool>,
    cq: Arc<collq::CollectionQ>,
) -> Response {
    let cond = CondHeaders::from_headers(req.headers());
    let rev_i = probe_revision(&pool).await.unwrap_or(-1);
    let key = cq.cache_key();

    // Match list FIRST: Node derives X-Catalog-Cache/X-Source from the match
    // list entry's age per request, so even cache replays need it fresh.
    // Shared in-flight walk, durable-row reuse, and the deterministic engine
    // verdicts (404 empty / 400-422 invalid) resolve here; anything Node
    // must answer itself comes back as Proxy.
    let (entry, resolved_now) = match collq::get_names(st.clone(), &cq).await {
        collq::NamesOutcome::Ready(e, r) => (e, r),
        collq::NamesOutcome::Proxy if st.cfg.node_upstream.is_empty() => {
            return standalone_walk_failed(st.clone(), pool, &cq, cond).await;
        }
        collq::NamesOutcome::Proxy => return crate::proxy(State(st.clone()), req).await,
        collq::NamesOutcome::InvalidQuery => {
            return json_error(StatusCode::BAD_REQUEST, "INVALID_QUERY")
        }
    };
    let status: &'static str = if resolved_now {
        "resolved"
    } else {
        collq::status_of(&entry)
    };
    // resolveCollectionQuery returns source: LIVE_SOURCE on every
    // sidecar-mode path (lines 1456/1489/1525) — age only drives
    // X-Catalog-Cache, never X-Source. 'local-fallback' belongs to Node.
    let source: &'static str = "sidecar";

    // readCatalogSnapshot's remote-mode check (iter-16): Node verifies the
    // caller-supplied snapshot AFTER the match list resolves (an engine 400
    // outranks the 409) and BEFORE answering, on a per-request pinned read
    // txn. The response cache never keys on the snapshot — every replay,
    // fresh or cached, passes this check against the current revision.
    if let Some(res) = snapshot_conflict(&pool, &cq, &entry) {
        return res;
    }

    if let Some(e) = st.search_cache.get(&key, rev_i) {
        return cond.respond(&e, Some((status, source)));
    }

    let job = CollqJob {
        st: &st,
        pool: &pool,
        cq: &cq,
        names: entry,
        key,
        rev_i,
        status,
    };
    match build_collq(job).await {
        CollqBuilt::Entry(e) => cond.respond(&e, Some((status, source))),
        CollqBuilt::Proxy => collq_proxy(st, req).await,
        CollqBuilt::Failed => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed"),
    }
}

/// The caller-supplied snapshot no longer matches: the route's 409.
fn snapshot_conflict(
    pool: &Arc<DbPool>,
    cq: &collq::CollectionQ,
    entry: &collq::QEntry,
) -> Option<Response> {
    let exp = cq.expected_snapshot.as_deref()?;
    let actual = collq::check_remote_snapshot(pool, &entry.names, exp).err()?;
    tracing::debug!(expected = %exp, actual = %actual, "catalog snapshot mismatch");
    Some(json_error(StatusCode::CONFLICT, "CATALOG_SNAPSHOT_CHANGED"))
}

/// A Node-owned collq build outcome: proxy, or (Node-free) the 500.
async fn collq_proxy(st: AppState, req: Request) -> Response {
    if st.cfg.node_upstream.is_empty() {
        tracing::error!("collq build: read transaction unavailable");
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed");
    }
    crate::proxy(State(st.clone()), req).await
}

/// One coalesced collq build: the resolved match list plus where to store it.
struct CollqJob<'a> {
    st: &'a AppState,
    pool: &'a Arc<DbPool>,
    cq: &'a collq::CollectionQ,
    names: Arc<collq::QEntry>,
    key: String,
    rev_i: i64,
    status: &'static str,
}

enum CollqBuilt {
    Entry(Arc<SearchEntry>),
    Proxy,
    /// Logged already; answers the route catch's 500.
    Failed,
}

async fn build_collq(job: CollqJob<'_>) -> CollqBuilt {
    let cache = Arc::clone(&job.st.search_cache);
    let slot_key = format!("{}\u{0}{}", job.key, job.rev_i);
    let (slot, slot_guard) = crate::flight::slot_guarded(&cache, &slot_key);
    let init_cache = Arc::clone(&cache);
    let build_pool = Arc::clone(job.pool);
    let build_cq = job.cq.clone();
    let CollqJob {
        names,
        key,
        rev_i,
        status,
        ..
    } = job;
    let res: Result<&Result<Option<Arc<SearchEntry>>, String>, String> = slot
        .get_or_try_init(move || async move {
            // Budget-gated compute (iter 25), twin of the collection cache.
            let _permit = init_cache.build_permit().await;
            let built =
                tokio::task::spawn_blocking(move || collq::build(&build_pool, &build_cq, &names))
                    .await
                    .unwrap_or_else(|e| {
                        collq::BuildOutcome::Failed(format!("collq build task panicked: {e}"))
                    });
            let built = match built {
                collq::BuildOutcome::Built(b) => b,
                collq::BuildOutcome::Proxy => return Ok(Ok(None)),
                collq::BuildOutcome::Failed(e) => return Err(e),
            };
            let catalog = CatalogMeta {
                total: built.total_header,
                complete: built.complete,
                upstream_total: built.upstream_total,
                status,
                snapshot: built.snapshot,
            };
            let entry = SearchEntry {
                x_source: true,
                catalog: Some(catalog),
                ..plain_entry(Bytes::from(built.raw), rev_i, "sidecar")
            };
            Ok(Ok(Some(init_cache.insert(key, entry))))
        })
        .await;
    drop(slot_guard);
    match res {
        Ok(Ok(Some(e))) => CollqBuilt::Entry(Arc::clone(e)),
        Ok(Ok(None)) => CollqBuilt::Proxy,
        Ok(Err(ref e)) | Err(ref e) => {
            tracing::error!(error = %e, "collq build failed");
            CollqBuilt::Failed
        }
    }
}

/// Node-free twin of resolveCollectionQuery's walk catch for a transport /
/// timeout failure (or no engine configured): `LOCAL_SCRYFALL && parsed &&
/// parsed.mode === 'local'` → answerLocally relabelled 'local-fallback';
/// anything else → `UPSTREAM_UNAVAILABLE` (503). `api.scryfall.com` is
/// never walked as a substitute engine (owner directive: local-scryfall is
/// the only query authority).
pub(super) async fn standalone_walk_failed(
    st: AppState,
    pool: Arc<DbPool>,
    cq: &collq::CollectionQ,
    cond: CondHeaders,
) -> Response {
    let Some(ast) = cq.fallback_ast.clone().filter(|_| st.local_scrayfall) else {
        tracing::error!("Scryfall collection query failed: engine unavailable");
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Card API is having trouble. Try again in a moment.",
        );
    };
    tracing::error!("sidecar collection walk failed; answering from local SQL");
    let lq = collq::LocalQ {
        user_id: cq.user_id,
        tag_leg: false,
        has_window: cq.has_window,
        page: cq.page,
        limit: cq.limit,
        include_total: cq.include_total,
        expected_snapshot: cq.expected_snapshot.clone(),
        ast,
        outage_fallback: true,
    };
    let outcome = match tokio::task::spawn_blocking(move || collq::build_local(&pool, &lq)).await {
        Ok(o) => o,
        Err(e) => collq::LocalOutcome::Failed(format!("local build task panicked: {e}")),
    };
    let (cards, total, snapshot) = match outcome {
        collq::LocalOutcome::Built {
            cards,
            total,
            snapshot,
        } => (cards, total, snapshot),
        collq::LocalOutcome::Mismatch { .. } => {
            return json_error(StatusCode::CONFLICT, "CATALOG_SNAPSHOT_CHANGED")
        }
        collq::LocalOutcome::NotReady | collq::LocalOutcome::Failed(_) => {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed")
        }
    };
    let Ok(raw) = serde_json::to_vec(&cards) else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed");
    };
    let catalog = CatalogMeta {
        total,
        complete: true,
        upstream_total: None,
        status: "local-fallback",
        snapshot,
    };
    let entry = Arc::new(SearchEntry {
        x_source: true,
        catalog: Some(catalog),
        ..plain_entry(Bytes::from(raw), 0, "local-fallback")
    });
    cond.respond(&entry, Some(("local-fallback", "local-fallback")))
}

/// One local SQLite answer request. `fallback` carries the rebuilt request +
/// walk plan for the tag leg's `isReady` fall-through (Node's
/// `if (local) return local;` else walk).
pub(super) struct LocalLeg {
    pub(super) st: AppState,
    pub(super) pool: Arc<DbPool>,
    pub(super) lq: Arc<collq::LocalQ>,
    pub(super) cond: CondHeaders,
    pub(super) fallback: Option<(Request, Arc<collq::CollectionQ>)>,
}

/// One of Node's two SQLite answer legs (`collq::build_local`), served per
/// request without touching the response cache: Node runs a dedicated read
/// transaction every time, so snapshot/pinning semantics are per-request
/// there.
pub(super) async fn serve_local(leg: LocalLeg) -> Response {
    let LocalLeg {
        st,
        pool,
        lq,
        cond,
        fallback,
    } = leg;
    let outcome = {
        let pool = Arc::clone(&pool);
        let lq = Arc::clone(&lq);
        match tokio::task::spawn_blocking(move || collq::build_local(&pool, &lq)).await {
            Ok(o) => o,
            Err(e) => collq::LocalOutcome::Failed(format!("local build task panicked: {e}")),
        }
    };
    match outcome {
        collq::LocalOutcome::Built {
            cards,
            total,
            snapshot,
        } => local_answer(&lq, &cond, &cards, CatalogParts { total, snapshot }),
        // supportsLocalCollectionQuery passed but isReady failed — Node
        // continues to the walk below resolveCollectionQuery's local branch
        // and pays for the engine. The walk leg carries its own snapshot
        // check (serve_collq → collq::check_remote_snapshot, iter-16): a
        // snapshot-carrying request is answered natively — rows or 409 —
        // instead of proxying.
        collq::LocalOutcome::NotReady => {
            if let Some((req, cq)) = fallback {
                return serve_collq(st, req, pool, cq).await;
            }
            tracing::error!("local tag leg NotReady without a walk fallback");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed")
        }
        collq::LocalOutcome::Mismatch { actual } => local_mismatch(&lq, &actual),
        collq::LocalOutcome::Failed(e) => {
            tracing::error!(error = %e, "local answer build failed");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed")
        }
    }
}

/// readCatalogSnapshot throw → route 409 twin (Node logs the
/// expected/actual pair on the error object, not the body).
fn local_mismatch(lq: &collq::LocalQ, actual: &str) -> Response {
    tracing::debug!(expected = %lq.expected_snapshot.as_deref().unwrap_or(""), actual = %actual, "catalog snapshot mismatch");
    json_error(StatusCode::CONFLICT, "CATALOG_SNAPSHOT_CHANGED")
}

/// The catalog fields a local build reports alongside its rows.
struct CatalogParts {
    total: Option<String>,
    snapshot: String,
}

/// `res.json(cards)`: compact JSON body, `ETag` over it, the catalog header
/// set with `cacheStatus` 'local' and no `X-Source` (route line 158 only adds it
/// for 'sidecar'/'local-fallback').
fn local_answer(
    lq: &collq::LocalQ,
    cond: &CondHeaders,
    cards: &[serde_json::Value],
    parts: CatalogParts,
) -> Response {
    let raw = match serde_json::to_vec(cards) {
        Ok(v) => Bytes::from(v),
        Err(e) => {
            tracing::error!(error = %e, "local answer serialize failed");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed");
        }
    };
    let label: &'static str = if lq.outage_fallback {
        "local-fallback"
    } else {
        "local"
    };
    let catalog = CatalogMeta {
        total: parts.total,
        complete: true,
        upstream_total: None,
        status: label,
        snapshot: parts.snapshot,
    };
    let entry = Arc::new(SearchEntry {
        x_source: lq.outage_fallback,
        catalog: Some(catalog),
        ..plain_entry(raw, 0, label)
    });
    cond.respond(&entry, Some((label, label)))
}
