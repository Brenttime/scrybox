//! LANE B unit 6a — cardscan group (route switch `cardscan`).
//! Twin of `backend/src/routes/cardscan.js`: the reverse proxy onto the
//! OCR sidecar (`CARDSCAN_URL`, axios instance: timeout 20s,
//! `validateStatus`-always, 40MB caps) plus the `card_cache` hydration legs.
//!
//! Node order per route: auth (global mount) → bigJson outer parser (the
//! cardscan paths are in largeJsonPaths, so the OUTER express.json skips
//! non-JSON content-types) → route-level parser (`express.raw` image/jpeg|
//! octet-stream 15mb on detect/frame; `express.json` 512kb json|text/plain on
//! telemetry; the plain JSON arms read the outer-parsed req.body) → handler.
//!
//! Consequences reproduced here:
//!   - detect/frame with a JSON content-type never reaches the raw parser
//!     (the outer express.json already consumed the stream): 400
//!     {ok:false,error:'Missing image'} regardless of size;
//!   - telemetry only parses json/text/plain; any other type arrives with
//!     req.body = {} → 400 'No records' (env-gated 204 first if `SCAN_TELEMETRY`=0);
//!   - every upstream axios failure maps through upstreamError: `ECONNREFUSED`
//!     /`ENOTFOUND`/`EAI_AGAIN` → 503 {ok:false,unavailable:true,error:'Scanner
//!     service is not running'}, anything else (timeout, bad gateway JSON)
//!     → 502 {ok:false,unavailable:false,error:'Scanner service error'}.
//!
//! The frame leg's `AbortController`-on-client-close is a documented
//! divergence: axum gives no writable-side close signal here, so Rust lets
//! the sidecar finish the frame (bytes identical, only wasted sidecar work
//! on an abandoned phone differs).
//!
//! Hydration: `getCardById` is the shared `card_cache` read (mtg- prefixed
//! ids). A row the DB does not hold would send Node to the Scryfall fetch
//! lane, so the WHOLE request is forwarded to Node instead of half-answering
//! (Forward never touches the sidecar — the decision is made on the already-
//! fetched sidecar reply, and Node re-runs the leg itself).
//!
//! Layout: `upstream` (axios/`compression` twins), `body` (parser twins),
//! `js` (coercion primitives), `hydrate` (`card_cache` legs), `respond`
//! (`res.json`/`ETag`/time twins) and `routes` (the seven handlers).

mod body;
mod hydrate;
mod js;
mod respond;
mod routes;
mod upstream;

pub use routes::cards::{handle_cards, handle_choices};
pub use routes::detect::handle_detect;
pub use routes::scan::{handle_frame, handle_scan};
pub use routes::status::handle_status;
pub use routes::telemetry::handle_telemetry;

pub(crate) use upstream::compress;

// Internal twins kept reachable for cvscan / model_assets / catalog_build.
pub(crate) use body::parse_outer_json;
pub(crate) use respond::res_json;
pub use respond::cardscan_day;

/// Standalone (no Node upstream) twin of `hydrate()`'s fetch lane: run
/// `getCardById`'s `scryGet` + `cacheCards` for every id `hydrate()` would read, so
/// the caller can hydrate with `fetch_on_miss` = false (= Node's null arms)
/// instead of Forwarding to an upstream that does not exist.
pub(crate) fn standalone(st: &crate::AppState) -> bool {
    st.cfg.node_upstream.is_empty()
}

#[cfg(test)]
mod tests;
