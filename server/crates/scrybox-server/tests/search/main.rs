//! Contract tests for the Rust `/api/search` — the native port of
//! `routes/searchCards.js`: bare JSON `parseCardRow` arrays with
//! `owned_qty`, X-Source: cache / X-Total-Count headers, the Express body
//! ETag replay, the POST parity leg, the name index, the sidecar walk, the
//! collection-scope q leg, the search limiter, the stale background refresh,
//! and the live merge.
//!
//! Test-only harness — panicking is the harness reporting a broken fixture,
//! funnelled through the shared `fixture` / `given` / `shared` helpers
//! (RUST-STANDARDS tests policy).

// The harness intentionally serves every test module from one place, so not
// every consumer uses every item, and the contract-pinning helpers return
// raw (status, headers, body) tuples on purpose.
#![expect(unused, reason = "shared harness items are consumed by only some of the test modules")]
#![expect(clippy::type_complexity, reason = "contract-pinning helpers return raw (status, headers, body) tuples")]

mod harness;
mod stubs;

#[path = "../mock_scryfall.rs"]
mod mock_scryfall;

mod collq;
mod collection_scope;
mod limiter;
mod live_merge;
mod name_index_leg;
mod native;
mod post_proxy;
mod sidecar_walk;
mod single_flight;
mod stale;
