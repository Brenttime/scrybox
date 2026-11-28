//! Port of the MARKETPLACE group from `backend/src/routes/marketplaceOrders.js`
//! + `backend/src/utils/marketplaceOrders.js` (Lane A iter-41,
//! `RUST_ROUTES`=`marketplace`):
//!   GET  /api/marketplace/accounts        -> masked per-provider status
//!   PUT  /api/marketplace/accounts        -> save/clear one provider's credentials
//!   GET  /api/marketplace/recent/:source  -> picker list (`ManaPool`)
//!
//! POST /preview and POST /add (slice 2, iter-43): `orderFromRequest` (source
//! → shape → row → creds gate → provider fetch → `parseOrderPayload`) then
//! `previewOrder` / `addOrderToCollection` on shared legs (precons bulk
//! resolver, `card_cache`, `collection_writes` plan_add/execute_add). `Scryfall`
//! leg, `cacheCards` DB failure and plan_add `Forward` replay the WHOLE POST
//! to Node — the proxied answers are exact, nothing local was written.
//!
//! Middleware order mirrored from server.js (:475 mount): `express.json` above
//! the router (malformed-JSON PUT answers the generic 500 / oversize the 413
//! BEFORE any credential is touched), then the router-level
//! `router.use(authenticateToken)` twin (`settings::authenticate` — API keys
//! pass on GET only), then handler. There is NO admin gate on this router:
//! members manage their own credentials.
//!
//! Faithfulness notes:
//! - The live `ManaPool` API is probed-verified (utils header comment): the
//!   buyer list GET /buyer/orders IGNORES paging and returns the whole set
//!   oldest-first (so the SORT lives here), the detail is keyed by the row's
//!   UUID `id` not the human order_number (a human number resolves through
//!   the list first), and card counts must come from the detail's nested
//!   `order_seller_details[].items` — the list rows carry none.
//! - `MANAPOOL_API_BASE` is read PER CALL here (Node reads it once at
//!   require time). Only tests change it; a live process never does.
//! - The HTTP leg mimics `httpGet`: GET with User-Agent 'Scrybox' + Accept
//!   application/json, `validateStatus:true` (status never throws), JSON-or-
//!   {raw} body, `MARKETPLACE_TIMEOUT_MS` = `Number(process.env.X || 16000)`
//!   (0 = no timeout, matching axios). Deviations (documented, excluded from
//!   parity per the moxfield-leg ruling): axios follows up to 3 redirects,
//!   hyper does not (`ManaPool` API paths never redirect); axios network/
//!   timeout messages ("connect ECONNREFUSED …", "timeout of 16000ms
//!   exceeded") cannot be byte-matched from Rust — provider arms are proven
//!   here against the injected stub client, not against live manapool.com.
//! - `String()`/truthiness/`Number()` run through the shared js_to_string/
//!   js_falsy/js_number doubles; .slice/.length math is UTF-16 code-unit
//!   math, matching V8. `stampOf` ordering uses the shared root icu collator
//!   (Node localeCompare); Array#sort is stable on both sides.

mod client;
mod handlers;
mod orders;

pub use client::mask_email;
pub use client::mask_secret;
pub use client::map_condition;
pub use client::order_lines;
pub use client::Creds;
pub use client::fetch_manapool_order;
pub use client::fetch_manapool_order_list;
pub use client::manapool_recent_order_summaries;
pub use client::MpError;
pub use client::MpHttp;
pub use client::MpResponse;
pub use client::mp_client;
pub use client::order_number_shape_ok;
pub use client::order_lines::IncludeExtras;
pub use client::OrderLine;
pub use client::OrderLines;
pub use client::MP_RATE_LIMIT_MESSAGE;
pub use client::MP_UNAUTH_MESSAGE;
pub use client::RealHttp;
pub use orders::js_tofixed2_number;
pub use orders::parse_order_payload;
pub use orders::ParsedOrder;

use axum::extract::{Path, Request, State};
use axum::http::Method;
use axum::response::Response;

use crate::AppState;

pub async fn route_accounts(State(st): State<AppState>, req: Request) -> Response {
    match *req.method() {
        Method::GET => handlers::handle_accounts_get(State(st), req).await,
        Method::PUT => handlers::handle_accounts_put(State(st), req).await,
        _ => crate::proxy(State(st), req).await,
    }
}

pub async fn route_recent(
    State(st): State<AppState>,
    Path(source): Path<String>,
    req: Request,
) -> Response {
    if *req.method() == Method::GET {
        handlers::handle_recent(State(st), source, req).await
    } else {
        crate::proxy(State(st), req).await
    }
}

pub async fn route_preview(State(st): State<AppState>, req: Request) -> Response {
    if req.method() != Method::POST {
        return crate::proxy(State(st), req).await;
    }
    handlers::handle_preview(st, req).await
}

pub async fn route_add(State(st): State<AppState>, req: Request) -> Response {
    if req.method() != Method::POST {
        return crate::proxy(State(st), req).await;
    }
    handlers::handle_add(st, req).await
}
