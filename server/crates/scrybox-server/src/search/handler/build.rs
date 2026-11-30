//! The native leg's cache-miss build: one coalesced build+walk per
//! (key, revision) slot — local cache rows first, then the sidecar walk,
//! then the live merge.

use std::sync::Arc;

use axum::response::Response;
use bytes::Bytes;
use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::collection::{body_etag, gzip_bytes};
use crate::db::DbPool;
use crate::name_index::{self, OwnedCache};
use crate::{sidecar, AppState};

use super::super::cache::SearchEntry;
use super::super::live::{
    live_merge, query_local_rows, LiveErr, LiveOutcome, LIVE_RATE_LIMIT, LIVE_UNAVAILABLE,
};
use super::super::plan::SearchQuery;
use super::super::prices::merge_search_prices;
use super::super::sql::{attach_owned_qty, build_body};
use super::{build_failed, probe_revision};

/// What one cache-miss build needs; owned so the slot init is `'static`.
struct BuildCtx {
    st: AppState,
    pool: Arc<DbPool>,
    p: SearchQuery,
    rev_i: i64,
}

/// One built answer, before it is stamped and stored as a `SearchEntry`.
struct Built {
    body: Bytes,
    gz: Bytes,
    etag: String,
    total: Option<u64>,
    source: &'static str,
    stale: Vec<Value>,
}

impl Built {
    fn from_body(body: Bytes, total: Option<u64>, source: &'static str) -> Self {
        let etag = body_etag(&body);
        let gz = gzip_bytes(&body);
        Self {
            body,
            gz,
            etag,
            total,
            source,
            stale: Vec::new(),
        }
    }

    fn into_entry(self, rev: i64) -> SearchEntry {
        SearchEntry {
            rev,
            raw: self.body,
            gz: self.gz,
            etag: self.etag,
            total: self.total,
            source: self.source,
            x_source: true,
            catalog: None,
            stale: Arc::new(self.stale),
        }
    }
}

/// Coalesced regeneration (`CollectionCache` iter-5 pattern): every
/// concurrent miss on this key awaits ONE build+walk through a shared
/// `OnceCell` slot. The revision rides in the slot key so a request that
/// observed a newer revision never shares a slot built under an older one;
/// the entry itself is still rev-gated in the cache.
///
/// Walk entries are stamped with the revision read AFTER the build: the 7c
/// leg's `card_cache` write fires Node's twin `collection_read_rev_*`
/// triggers, and stamping the pre-build rev would make every walk
/// invalidate its own entry (each repeat request re-walked the sidecar
/// forever — a regression Node does not have, since Node has no response
/// cache at all). A write from elsewhere during the build still bumps the
/// counter past the post-build read, so real invalidation is preserved.
///
/// The result of one coalesced native build.
pub(super) enum Coalesced {
    Entry(Arc<SearchEntry>),
    /// Node owns this answer: every waiter proxies.
    Proxy,
    /// The response for a failed build (sentinel 429/503 or the route
    /// catch's 500).
    Failed(Response),
}

pub(super) async fn coalesced(
    st: &AppState,
    pool: &Arc<DbPool>,
    key: String,
    p: SearchQuery,
    rev_i: i64,
) -> Coalesced {
    let cache = Arc::clone(&st.search_cache);
    let slot_key = format!("{key}\u{0}{rev_i}");
    let (slot, slot_guard) = crate::flight::slot_guarded(&cache, &slot_key);
    let ctx = BuildCtx {
        st: st.clone(),
        pool: Arc::clone(pool),
        p,
        rev_i,
    };
    let res: Result<&Result<Option<Arc<SearchEntry>>, String>, String> =
        slot.get_or_try_init(move || build_entry(ctx, key)).await;
    drop(slot_guard);
    // get_or_try_init nests: outer Err carries a clone of the init error,
    // outer Ok wraps the stored Result.
    match res {
        Ok(Ok(Some(e))) => Coalesced::Entry(Arc::clone(e)),
        Ok(Ok(None)) => Coalesced::Proxy,
        Ok(Err(ref e)) | Err(ref e) => Coalesced::Failed(build_failed(e)),
    }
}

/// The slot init: build, walk or merge, then store under the post-build
/// revision.
async fn build_entry(
    ctx: BuildCtx,
    key: String,
) -> Result<Result<Option<Arc<SearchEntry>>, String>, String> {
    // scope=internet skips queryLocal entirely (Node's
    // `if (scope !== 'internet')` gate at scryfallApi.js:752) — the live
    // merge below is its first leg.
    let built = if ctx.p.internet {
        None
    } else {
        build_from_cache(&ctx).await?
    };
    let built = match built {
        Some(b) => b,
        // The local cache had nothing. Node's next leg is the sidecar walk;
        // for the branch we port, run it ourselves — anything else (or any
        // sidecar failure) falls to the live merge, whose Ok(None) makes
        // every waiter proxy so Node answers verbatim, upserts/503s and all.
        None => match walk_sidecar(&ctx).await {
            Some(outcome) => serve_walk(&ctx, outcome).await?,
            None => match live_leg(&ctx).await? {
                Some(b) => b,
                None => return Ok(Ok(None)),
            },
        },
    };
    // Stamp with the POST-build revision: the walk's own cacheCards upserts
    // bump the (unconditional, db.js:1252) collection_read_revision
    // mid-build, and stamping with the pre-build rev_i would self-invalidate
    // the entry — every later request would re-walk. Anything written by
    // someone else before this read still invalidates as intended; the
    // build itself performed no other writes.
    let store_rev = probe_revision(&ctx.pool).await.unwrap_or(ctx.rev_i);
    Ok(Ok(Some(
        ctx.st.search_cache.insert(key, built.into_entry(store_rev)),
    )))
}

/// The queryLocal leg. Budget-gated CPU leg (iter 25): the permit is held
/// across the blocking build+gzip and dropped before the walk leg so
/// sidecar walks never queue behind builds.
async fn build_from_cache(ctx: &BuildCtx) -> Result<Option<Built>, String> {
    let _permit = ctx.st.search_cache.build_permit().await;
    let pool = Arc::clone(&ctx.pool);
    let idx = Arc::clone(&ctx.st.name_index);
    let owned = Arc::clone(&ctx.st.owned_index);
    let p = ctx.p.clone();
    tokio::task::spawn_blocking(move || {
        let Some(cached) = build_body(&pool, &idx, &owned, &p)? else {
            return Ok::<_, String>(None);
        };
        let mut built = Built::from_body(Bytes::from(cached.body), None, "cache");
        built.stale = cached.stale;
        Ok(Some(built))
    })
    .await
    .unwrap_or_else(|e| Err(format!("build task panicked: {e}")))
}

/// The sidecar walk, when this query is walkable and the sidecar leg is
/// ours. Node's merge catch is the fall-through when a window throws; for
/// this branch the walk IS that merge, so a failed walk lands in the same
/// next leg (the live merge), not on the proxy.
async fn walk_sidecar(ctx: &BuildCtx) -> Option<sidecar::WalkOutcome> {
    let offset = (ctx.p.page - 1).saturating_mul(ctx.p.limit);
    let base = ctx
        .st
        .cfg
        .sidecar_url
        .as_deref()
        .filter(|_| ctx.p.walkable && ctx.st.owns("search_sidecar"))?;
    let req = sidecar::NameWalkRequest {
        base,
        clean_name: &ctx.p.name,
        lang_name: &ctx.p.lang_name,
        offset,
        limit: ctx.p.limit,
    };
    let walked = sidecar::walk_name(&ctx.st, &req).await;
    if walked.is_err() {
        tracing::debug!(name = %ctx.p.name, "sidecar walk failed → live merge");
    }
    walked.ok()
}

/// Shape a successful walk: cacheCards (unit 7c), owned attach, body.
async fn serve_walk(ctx: &BuildCtx, outcome: sidecar::WalkOutcome) -> Result<Built, String> {
    let attach = OwnedAttach::new(ctx);
    let (body, total, source) = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let mut cards = outcome.cards;
        let conn = attach.pool.get().map_err(|e| e.to_string())?;
        // Node's runSearch `await cacheCards(cards)` (unit 7c): a non-empty
        // walk upserts the normalized rows into the shared card_cache BEFORE
        // the answer is sent — that write is observable (F3-TC2 reads the
        // table right after the response) and it is what keeps the card
        // findable from the cache leg when upstream goes dark (F3-TC3).
        // Same cacheNormalizedCards twin every writer uses; failure logs and
        // continues, exactly like Node's awaited-but-tolerant call.
        if outcome.source == "scryfall" {
            write_card_cache(&conn, &cards, "walk");
        }
        attach.apply(&conn, &mut cards)?;
        let body = Bytes::from(serde_json::to_vec(&cards).map_err(|e| e.to_string())?);
        Ok::<_, String>((body, outcome.total, outcome.source))
    })
    .await
    .map_err(|e| format!("sidecar walk task panicked: {e}"))??;
    let built = Built::from_body(body, total, source);
    // Post-write rev read (kept for parity of the DB access sequence; the
    // stored stamp is re-read in build_entry after every leg).
    let _post_rev = probe_revision(&ctx.pool).await;
    Ok(built)
}

/// ---- live merge leg (iter-10) ----
/// Node's runSearch specific/broad/fallback merge: database scope arrives
/// here with an EMPTY queryLocal, internet scope skipped queryLocal
/// entirely. Upstream errors that Node answers itself (503/429) keep
/// proxying (`Ok(None)`); the one catch outcome Rust can reproduce exactly
/// — scope=internet served from queryLocal rows — is served natively.
async fn live_leg(ctx: &BuildCtx) -> Result<Option<Built>, String> {
    let mut meta: Option<u64> = None;
    let outcome = match live_merge(&ctx.st, &ctx.p, &mut meta).await {
        Ok(o) => o,
        Err(LiveErr(rate_limited)) => {
            let sentinel = if rate_limited {
                LIVE_RATE_LIMIT
            } else {
                LIVE_UNAVAILABLE
            };
            match live_fallback(ctx, sentinel, meta).await? {
                Some(o) => o,
                None => return Ok(None),
            }
        }
    };
    let LiveOutcome {
        cards,
        total,
        source,
        cache: do_cache,
    } = outcome;
    let attach = OwnedAttach::new(ctx);
    let mut cards = tokio::task::spawn_blocking(move || -> Result<Vec<Value>, String> {
        let mut cards = cards;
        let conn = attach.pool.get().map_err(|e| e.to_string())?;
        if do_cache {
            // Node's runSearch awaits cacheCards(cards) before the merge
            // block returns — the same twin every writer uses.
            write_card_cache(&conn, &cards, "merge");
        }
        // The route attaches owned_qty to every non-collection answer.
        attach.apply(&conn, &mut cards)?;
        Ok(cards)
    })
    .await
    .map_err(|e| format!("merge attach task panicked: {e}"))??;
    // The route mergeSearchPrices on scope=internet: the sidecar answers
    // price-less, card_cache holds the last real quote, upstream (mocked in
    // tests) fills printings never priced.
    if ctx.p.internet {
        merge_search_prices(&ctx.st, &ctx.pool, &mut cards).await;
    }
    let body = Bytes::from(serde_json::to_vec(&cards).map_err(|e| e.to_string())?);
    let built = Built::from_body(body, total, source);
    // Post-write rev read (see serve_walk).
    let _post_rev = probe_revision(&ctx.pool).await;
    Ok(Some(built))
}

/// The live merge's catch: Node-free answers the route's own sentinel when
/// nothing cached answers; upstream mode proxies; scope=internet first
/// tries the queryLocal rows.
async fn live_fallback(
    ctx: &BuildCtx,
    sentinel: &'static str,
    meta: Option<u64>,
) -> Result<Option<LiveOutcome>, String> {
    if !ctx.p.internet {
        return proxy_or_sentinel(ctx, sentinel, "live merge upstream error → proxy");
    }
    let pool = Arc::clone(&ctx.pool);
    let p = ctx.p.clone();
    let rows = tokio::task::spawn_blocking(move || query_local_rows(&pool, &p))
        .await
        .map_err(|e| format!("local rows task panicked: {e}"))??;
    if rows.is_empty() {
        return proxy_or_sentinel(ctx, sentinel, "live merge failed, no cache rows → proxy");
    }
    Ok(Some(LiveOutcome {
        cards: rows,
        total: meta,
        source: "cache",
        cache: false,
    }))
}

fn proxy_or_sentinel(
    ctx: &BuildCtx,
    sentinel: &str,
    why: &'static str,
) -> Result<Option<LiveOutcome>, String> {
    if ctx.st.cfg.node_upstream.is_empty() {
        return Err(sentinel.to_string());
    }
    tracing::debug!(name = %ctx.p.name, "{why}");
    Ok(None)
}

/// cacheNormalizedCards over the answer rows; failure logs and continues.
fn write_card_cache(conn: &Connection, cards: &[Value], leg: &str) {
    let maps: Vec<Map<String, Value>> = cards
        .iter()
        .filter_map(|c| c.as_object().cloned())
        .collect();
    if let Err(e) = crate::card_cache::cache_normalized_cards(conn, &maps) {
        tracing::error!("search {leg} cache write failed: {e}");
    }
}

/// The owned-qty attach: the per-user snapshot when one is current for
/// this revision, else the SQL attach.
struct OwnedAttach {
    pool: Arc<DbPool>,
    owned: Arc<OwnedCache>,
    user_id: i64,
    rev_i: i64,
}

impl OwnedAttach {
    fn new(ctx: &BuildCtx) -> Self {
        Self {
            pool: Arc::clone(&ctx.pool),
            owned: Arc::clone(&ctx.st.owned_index),
            user_id: ctx.p.user_id,
            rev_i: ctx.rev_i,
        }
    }

    fn apply(&self, conn: &Connection, cards: &mut [Value]) -> Result<(), String> {
        let snapshot = if self.rev_i >= 0 {
            self.owned.owned_map(&self.pool, self.user_id, self.rev_i)
        } else {
            None
        };
        let attached =
            snapshot.is_some_and(|map| name_index::attach_owned_from_snapshot(cards, &map));
        if !attached {
            attach_owned_qty(conn, cards, self.user_id)?;
        }
        Ok(())
    }
}
