//! Port of the local-cache fast path of `GET /api/search`
//! (`backend/src/routes/collection.js` `searchCards` → `scryfallApi.js`
//! `runSearch` field-filter branch → `cardSearchSql.js` `localCacheQuery` →
//! `priceHelpers.parseCardRow` + `collection.js` `attachOwnedQty`).
//!
//! Scope of the port (mirrors Node's own short-circuit exactly): only
//! requests Node itself would answer from `card_cache` are served natively —
//! empty raw query, scope not `collection`/`internet`, no `prints=1`, no scan
//! `image` — and only when the local query returns rows. Zero rows (or any
//! query error) means Node would fall through to the Scryfall/sidecar path,
//! so the request is proxied instead and Node answers it verbatim. That
//! keeps the parity contract intact: Rust never invents an answer Node would
//! not give from the cache.
//!
//! Response shape (verified against live Node): bare JSON array of
//! `parseCardRow`-shaped rows with `owned_qty` appended, plus the headers
//! `X-Source: cache` and
//! `Access-Control-Expose-Headers: X-Total-Count, X-Source`, and Express's
//! default body ETag (replays as 304).
//!
//! Cache: serialized raw+gzip keyed by (user, normalized params) x
//! `collection_read_revision`, whose triggers cover every `card_cache` and
//! collection write Node can make.

mod cache;
mod handler;
mod lang;
mod live;
mod plan;
mod prices;
mod sql;
#[cfg(test)]
mod tests;

/// JS `parseInt(x, 10)` (shared implementation in `crate::util`).
pub(crate) use crate::util::js_parse_int;

pub(crate) use cache::CatalogMeta;
pub(crate) use lang::{lang_codes, to_name};
pub(crate) use live::InternalSearch;
pub use cache::{SearchCache, SearchEntry, spawn_trim_timer};
pub use handler::handle;
pub use live::{LiveOutcome, RawQ, standalone_raw_q_plan};
pub use plan::{
    plan, plan_post, plan_standalone, CollectionOwned, Plan, ScryfallMode, SearchQuery,
};
