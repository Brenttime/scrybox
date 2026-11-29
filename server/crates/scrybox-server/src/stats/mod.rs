//! Port of `GET /api/stats` from `backend/src/routes/stats.js` (the
//! `router.get('/stats', cached(() => 'stats', ...))` handler — the other
//! /stats/* routes stay on Node).
//!
//! Parity contract (BRIEF rule 1): byte-identical body for the same DB
//! state, so the Express default ETag matches and If-None-Match replays 304.
//! The body is assembled as an insertion-ordered serde_json Map mirroring
//! stats.js's object-literal key order, and every JS numeric step
//! (`Number.prototype.toFixed` → `parseFloat`, `Math.round`, `Math.min`,
//! integer-valued serialization) is reproduced with JS semantics, not Rust's
//! (Rust's `{:.2}` is half-to-even; V8 rounds the exact binary value half
//! away from zero — see the node-generated vectors in tests/stats.rs).
//!
//! Cache (utils/statsCache.js twin): per-user entries keyed
//! `{uid}|{gen}|{rev}|stats`, 5-minute TTL, 500 entries max evicting the
//! oldest inserted, `gen` bumped by `on_proxied_write` for authenticated
//! non-GET /api traffic (invalidateOnWrite's job, since Rust — not Node —
//! sees the request first). `rev` is the three trigger-maintained counters
//! rendered exactly like statsCache.dbRevision.

mod cache;
mod handler;
mod jsnum;
mod query;
mod sql;
mod time;
mod warm;

use std::sync::Arc;
use std::time::Duration;

use axum::http::header;
use axum::http::HeaderMap;
use axum::http::Method;

use crate::AppState;

pub use cache::StatsCache;
pub(crate) use cache::StatsEntry;
pub use handler::handle;
pub(crate) use jsnum::js_fixed_parsed;
pub(crate) use jsnum::js_math_round;
pub(crate) use jsnum::js_to_num;
pub use query::QueryRows;
pub use query::fetch_all;
pub(crate) use sql::apply_proxy_rarity;
pub(crate) use sql::row_to_object;
pub(crate) use time::iso_utc_ms;
pub use time::parse_sqlite_utc;
pub use warm::BootWarmMode;
pub use warm::boot_warm_mode;
pub use warm::boot_warm_requested;
pub use warm::spawn_boot_warm;
pub use warm::spawn_refresher;
pub(crate) use crate::util::now_ms;

/// Background refresher (iter 13, owner ruling #1): poll the revision
/// counter and pre-build the post-bump body for recently-active users so a
/// request never rides the blocking compute path after an invalidation.
/// Pre-building only ever makes the served body FRESHER — the 5 s SWR bound
/// and the request-path semantics are untouched.
pub(super) const REFRESH_TICK: Duration = Duration::from_millis(250);
/// Only users who requested stats within this window are pre-built; a user
/// who stopped asking must not cost background query work (Node does no
/// unrequested work either).
pub(super) const REFRESH_ACTIVE: Duration = Duration::from_secs(30);
/// Debounce: a (gen, rev) must be observed stable across two consecutive
/// ticks before it is pre-built. Keeps the write itself in flight (edit +
/// revert pairs bump twice) out of the build fan-out, and keeps the
/// post-write first-request still a deterministic `miss` — the same window
/// Node's own cache would answer `miss` in.
pub(super) const REFRESH_DEBOUNCE_TICKS: u8 = 2;
/// After a failed pre-build, back off per user instead of retrying per tick.
pub(super) const REFRESH_COOLDOWN: Duration = Duration::from_secs(5);
pub(super) const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// statsCache.invalidateOnWrite twin: Node bumps a user's generation on any
/// authenticated non-GET /api request *after* auth. Rust fronts those writes
/// and proxies them on, so it runs the same auth lookup here and bumps on
/// success. API-key writes never bump (auth rejects them before Node's
/// invalidateOnWrite would ever run), and HEAD is excluded exactly like Node.
pub fn on_proxied_write(st: &AppState, method: &Method, path: &str, headers: &HeaderMap) {
    // stats_subs shares the very same gens map (Node keeps ONE gen map across
    // all cached names), so it needs the bump too when it owns the sub-routes.
    if !(st.owns("stats") || st.owns("stats_subs")) {
        return;
    }
    if *method == Method::GET || *method == Method::HEAD || !path.starts_with("/api/") {
        return;
    }
    let Some(pool) = st.db.clone() else { return };
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.trim().to_string());
    let cache = Arc::clone(&st.stats_cache);
    // Fire-and-forget: the proxied response must not wait on our bookkeeping.
    tokio::spawn(async move {
        // REVIEW M5: async checkout — this task runs on a runtime worker,
        // so the lookup must never park it (idle pop / blocking-pool hop).
        match crate::auth::authenticate_async(&pool, token.as_deref(), false).await {
            Ok(user) => cache.bump(user.id),
            Err(_) => {} // unauth / API-key write: Node never bumps either
        }
    });
}

/// statsCache.invalidateOnWrite twin for NATIVE write handlers (REVIEW
/// writes L1 / concurrency-jobs L2). Node bumps the authenticated user's
/// stats generation in the `/api` middleware — after authenticateToken,
/// BEFORE the handler body — on every non-GET. Native handlers that own
/// their auth call this right after their authenticate Ok-arm, which is the
/// same moment: a client that reads /api/stats back after its write response
/// lands always sees fresh numbers, closing the read-your-writes race the
/// fire-and-forget proxied bump above cannot guarantee.
pub fn on_native_write(st: &AppState, user_id: i64) {
    // Same ownership guard as on_proxied_write: while the stats routes are
    // Node's, this cache is never read and the bump is pointless work.
    if !(st.owns("stats") || st.owns("stats_subs")) {
        return;
    }
    st.stats_cache.bump(user_id);
}
