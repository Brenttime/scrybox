//! Contract tests for the Rust `/api/search` — the native port of
//! `routes/searchCards.js`: bare JSON `parseCardRow` arrays with
//! `owned_qty`, X-Source: cache / X-Total-Count headers, the Express body
//! `ETag` replay, the POST parity leg, the name index, the sidecar walk, the
//! collection-scope q leg, the search limiter, the stale background refresh,
//! and the live merge.
//!
//! Test-only harness — panicking is the harness reporting a broken fixture,
//! which is the RUST-STANDARDS tests policy for integration tests, allowed
//! once at the crate level below.

// The crate-wide unwrap/expect allowance is the honest, documented tests
// policy: in this integration-test crate unwrap/panic IS the assertion, and
// clippy's allow-*-in-tests heuristics do not reach the harness helpers.
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy; clippy allow-*-in-tests does not reach helpers)"
)]
mod harness;
mod stubs;

#[path = "../mock_scryfall.rs"]
mod mock_scryfall;

mod collection_scope;
mod collq;
mod collq_cross_user;
mod limiter;
mod live_merge;
mod name_index_leg;
mod native;
mod post_proxy;
mod sidecar_walk;
mod single_flight;
mod stale;
