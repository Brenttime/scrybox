//! Rust port of the Moxfield sync (Lane B unit 3a): `backend/src/moxfieldSync.js`
//! (engine), `backend/src/moxfieldScheduler.js` (20-second tick + boot
//! catch-up) and `backend/src/routes/moxfield.js` (the seven /api/moxfield
//! endpoints). Gated by `RUST_ROUTES=moxfield`.
//!
//! One row per tracked Moxfield author, one row per mirrored deck
//! (`moxfield_decks`), and a `decks` row carrying `moxfield_public_id` once a
//! deck is imported. The two cadences ride `app_settings`. Allocation-guarded
//! sections share the process-wide allocation mutex + a BEGIN IMMEDIATE
//! transaction, exactly like the collection writes — a mirror delete or
//! re-link that races a deck check-out must surface `ALLOCATION_CONFLICT`
//! instead of corrupting inventory.
//!
//! Every upstream call goes through the exec-curl client in `moxfield_api.rs`
//! and is GET-only; the Scryfall backfill leg rides the shared paced queue.

mod authors;
mod content;
mod decklist;
mod decks;
mod error;
mod mirror;
mod pull;
mod routes;
mod scheduler;
mod sql;

pub use authors::{add_author, get_status, remove_author};
pub use content::run_content_sync;
pub use decklist::sync_decklist;
pub use decks::{pull_deck_content_by_public_id, set_deck_enabled, DeckSwitch};
pub use error::{ErrKind, SyncError};
pub use pull::pull_deck_content;
pub use routes::{
    handle_add_author, handle_deck_sync, handle_deck_update, handle_delete_author, handle_status,
    handle_sync_contents, handle_sync_decklist,
};
pub use scheduler::{
    boot_catch_up, clamp_interval, spawn_scheduler, tick, try_in_flight, wait_in_flight,
    InFlightGuard,
};
