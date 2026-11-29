//! Native port of the `backend/src/routes/collection.js` WRITE routes:
//! `GET /collection/cardlist`, `PUT /collection/:id`, `DELETE /collection/:id`
//! and `POST /collection/bulk`. Mounted under the `collection_writes` name in
//! `RUST_ROUTES`; anything on those paths the port does not own (methods, and
//! the PUT `card_id` branch when the target printing is not in `card_cache` —
//! Node would hydrate it from Scryfall, which Rust never does) is forwarded
//! to Node through the existing `crate::proxy` path so upstream stays
//! canonical there.
//!
//! Every status, body and message was written against the actual Node source
//! (`routes/collection.js`, `utils/collectionHelpers.js`, `utils/deckRules.js`,
//! `utils/splitPrice.js`, `utils/cardIdentity.js`, `shared/cardListText.js`) —
//! the brief's prose is secondary to that source wherever they disagree (see
//! the module tests; deliberate deviations are documented on the functions).
//!
//! The implementation is split across same-named submodules; everything the
//! rest of the crate consumes is re-exported here so `crate::collection_writes`
//! paths stay stable.

mod adds;
mod bulk;
mod cardlist;
mod entry;
mod helpers;

pub use adds::{handle_add, handle_bulk_add};
pub use bulk::handle_bulk;
pub use cardlist::handle_cardlist;
pub use entry::handle_entry;

pub(crate) use adds::{
    execute_add, js_falsy, plan_add, plan_add_standalone, record_price, AddPlan, StandalonePlan,
};
pub(crate) use bulk::{is_basic_land, validate_deck_addition};
pub(crate) use helpers::{
    alloc_lock, get_row_map, internal_error, is_json_ct, js_parse_int_v,
    js_to_string, json_error, json_response, json_to_sql_value, logical_inventory_status,
    node_exact, parse_body, read_parts, rebuild, sql_is_basic_land_expr, standalone_unmatched,
    too_large, tr, unowned, BodyOutcome, WriteError, Tx, BODY_BIG, BODY_MANABOX, BODY_NORMAL,
    BODY_TELEMETRY,
};
