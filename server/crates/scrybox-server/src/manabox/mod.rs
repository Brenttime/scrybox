//! Rust port of the `ManaBox` sync (Lane B unit 3b): `backend/src/utils/manaboxSync.js`
//! (pure planning) and `backend/src/routes/manaboxSync.js` (the four
//! /api/manabox-sync endpoints). Gated by `RUST_ROUTES=manabox_backup`.
//!
//! Planning rules (docs/manabox-sync.md, mirrored in the Node comments):
//! - Owned = rows whose Binder Type is binder or deck. Lists are never owned;
//!   they become Scrybox lists instead.
//! - Identity = exact printing (mtg-<Scryfall ID>) + printing + condition +
//!   language. The CSV's set code, collector number and name must agree with
//!   the card Scryfall returns for that id, or the row is rejected.
//! - Only collection rows that came from `ManaBox` (collection.source =
//!   'manabox') can be removed. Cards added in Scrybox itself are never
//!   removed, and count as owned, so nothing is added twice.
//! - `ManaBox`'s "Added" date becomes the row's `added_at`.
//! - Re-running the same file is a no-op.
//!
//! Apply re-plans from the same CSV against the collection as it is now, so a
//! preview that went stale can never be applied blindly. All writes ride one
//! BEGIN IMMEDIATE transaction, exactly like Node's db.withTransaction.

mod export;
mod plan;
mod routes;

pub use export::{
    identity_mismatch, parse_csv, parse_manabox_export, CardRow, CsvTable, Expectation, ListEntry,
    OwnedRow, Parsed, Rejected,
};
pub use plan::{
    build_plan, cards_by_id, plan_collection, plan_lists, report, AddRow, BuildOutcome, CollPlan,
    CollRow, ExistingList, IncludeLists, ListsPlan, Plan, ReportMode, Summary,
};
pub use routes::{handle_apply, handle_preview, handle_report, handle_runs, js_number_pub};
