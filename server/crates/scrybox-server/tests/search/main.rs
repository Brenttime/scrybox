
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
// Clippy's suggested empty-literal form (`[] as [u8; 0]`) for the
// `assert!(x.is_empty())` sites trips trivial_casts; the is_empty! assert is
// the canonical shape here, so the lint is silenced once for the crate.
#![expect(
    clippy::assert_is_empty,
    reason = "clippy's suggested empty-literal form (`[] as [u8; 0]`) trips trivial_casts; the is_empty! assert is the canonical shape here"
)]

#[expect(
    dead_code,
    reason = "shared harness items are consumed by only some of the test modules"
)]
mod harness;
#[expect(
    dead_code,
    reason = "shared stub helpers are consumed by only some of the test modules"
)]
mod stubs;

#[path = "../mock_scryfall.rs"]
mod mock_scryfall;

mod collection_scope;
mod collq;
mod limiter;
mod live_merge;
mod name_index_leg;
mod native;
mod post_proxy;
mod sidecar_walk;
mod single_flight;
mod stale;
