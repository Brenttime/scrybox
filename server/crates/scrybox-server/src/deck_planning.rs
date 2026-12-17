//! `GET /api/deckplanning/catalog` — the Deck Planning feature's card
//! catalog.
//!
//! This is a thin adapter onto the existing `scope=internet` leg of
//! `/api/search` (`search::handle`), re-dispatched internally exactly the
//! way `standalone_search`'s own internal re-dispatch already works (same
//! `InternalSearch` marker, same `handle` entry point) — not a second
//! Scryfall/card-cache integration:
//!
//!   - Coverage: `scope=internet` answers from the live/local Scryfall
//!     engine, so a card doesn't need to already be in `card_cache` to show
//!     up here (unlike querying `card_cache` directly, which only ever
//!     holds cards some previous search/collection action warmed).
//!   - Printing grouping: Scryfall's default `unique` mode is "cards" (one
//!     row per oracle card) — this module deliberately never appends
//!     `unique:prints`, so every printing of a card collapses to one
//!     catalog row for free, with no grouping logic of our own.
//!   - Owned quantity: `search::sql::attach_owned_qty` already sums the
//!     requesting user's owned copies by name across every printing/
//!     language/finish and attaches `owned_qty` to each returned card, so
//!     this module computes none of that either.
//!
//! Query translation only: `name` (free text) and `filters` (a pre-compiled
//! Scryfall clause — the frontend's existing `compileSearchFilters`, the
//! same one Add Cards > Search already produces) are joined into `q`;
//! `page`/`limit` pass through. The response — status, body (a JSON array
//! of cards), and the `X-Total-Count` header — is returned to the caller
//! exactly as `search::handle` produced it.

use std::net::SocketAddr;

use axum::{
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{header, Method},
    response::Response,
};

use crate::cards_tags::query_param;
use crate::search::{self, InternalSearch};
use crate::AppState;

const DEFAULT_LIMIT: &str = "60";

/// A deliberately broad, valid Scryfall clause — not blank. `search::plan`
/// treats a genuinely empty query as "nothing to search" and short-circuits
/// to zero results without ever reaching the live engine (pre-existing
/// behavior, not specific to this module), so an unsearched catalog needs
/// *some* query to actually browse anything. `game:paper` is the standard
/// "every real paper-printable card" idiom.
const BROWSE_ALL_QUERY: &str = "game:paper";

/// The internal `/api/search` query string: `name`/`filters` join into `q`,
/// `page`/`limit` pass through, `scope`/`lang` are fixed.
fn internal_search_query(raw: Option<&str>) -> String {
    let name = query_param(raw, "name").unwrap_or_default();
    let filters = query_param(raw, "filters").unwrap_or_default();
    let q = [name.trim(), filters.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let q = if q.is_empty() { BROWSE_ALL_QUERY.to_string() } else { q };
    let page = query_param(raw, "page").unwrap_or_else(|| "1".to_string());
    let limit = query_param(raw, "limit").unwrap_or_else(|| DEFAULT_LIMIT.to_string());

    let mut ser = form_urlencoded::Serializer::new(String::new());
    ser.append_pair("scope", "internet");
    ser.append_pair("lang", "en");
    ser.append_pair("page", &page);
    ser.append_pair("limit", &limit);
    if !q.is_empty() {
        ser.append_pair("q", &q);
    }
    ser.finish()
}

pub async fn handle_catalog(State(st): State<AppState>, req: Request) -> Response {
    let auth_header = req.headers().get(header::AUTHORIZATION).cloned();
    // The frontend builds this query with URLSearchParams, which encodes a
    // space as `+` (application/x-www-form-urlencoded convention) — but
    // `query_param`/`decode_uri_component` (shared with other callers that
    // don't use that convention) only unescapes `%XX` and leaves a literal
    // `+` alone. Any `+` a sender actually meant is already escaped as `%2B`
    // by URLSearchParams, so rewriting the rest to `%20` here is exact: e.g.
    // a `filters` value of "usd>=1 usd<=10" arrives as "usd%3E%3D1+usd..."
    // and was being decoded with a literal `+` instead of a space, silently
    // mangling any query with more than one space-joined clause.
    let raw_query = req.uri().query().map(|q| q.replace('+', "%20"));
    let query = internal_search_query(raw_query.as_deref());

    let mut builder = axum::http::Request::builder()
        .method(Method::GET)
        .uri(format!("/api/search?{query}"));
    if let Some(v) = auth_header {
        builder = builder.header(header::AUTHORIZATION, v);
    }
    let internal_req = builder
        .extension(InternalSearch)
        .body(Body::empty())
        .unwrap_or_else(|_| Request::new(Body::empty()));

    // No real peer address: the only thing it feeds is IP-keyed rate
    // limiting, which `InternalSearch` already bypasses outright.
    let cc = ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 0)));
    search::handle(Method::GET, State(st), cc, internal_req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_name_and_filters_into_one_q() {
        let q = internal_search_query(Some("name=bolt&filters=t%3Acreature"));
        assert!(q.contains("q=bolt+t%3Acreature"), "got {q}");
    }

    #[test]
    fn name_only_has_no_trailing_space() {
        let q = internal_search_query(Some("name=bolt"));
        assert!(q.contains("q=bolt"), "got {q}");
        assert!(!q.contains("bolt+"), "no trailing joiner when filters is absent: {q}");
    }

    #[test]
    fn filters_only_still_produces_a_q() {
        let q = internal_search_query(Some("filters=r%3Arare"));
        assert!(q.contains("q=r%3Arare"), "got {q}");
    }

    #[test]
    fn neither_name_nor_filters_still_browses_everything() {
        // search::plan treats a genuinely blank q as "nothing to search" and
        // never reaches the live engine — an unsearched catalog needs a
        // real (if broad) query to show anything at all.
        let q = internal_search_query(Some("page=2"));
        assert!(q.contains("q=game%3Apaper"), "got {q}");
    }

    #[test]
    fn handle_catalogs_plus_normalization_treats_a_space_as_a_space() {
        // Regression: the frontend builds this query with URLSearchParams,
        // which encodes a space as `+` — decode_uri_component does NOT
        // unescape `+` back to a space on its own, so a two-clause filter
        // like "usd>=1 usd<=10" arrived as a literal "usd>=1+usd<=10" and
        // silently matched nothing. handle_catalog rewrites the incoming
        // `+` to `%20` before parsing (mirrored here); internal_search_query
        // then re-encodes the real space it decoded as `+` on the way back
        // out via form_urlencoded::Serializer (the same convention every
        // other test in this file already expects, e.g.
        // joins_name_and_filters_into_one_q's "q=bolt+t%3Acreature") —
        // search::handle's own form_urlencoded::parse treats that `+`
        // correctly as a space, unlike our own decode_uri_component.
        let raw = "filters=usd%3E%3D1+usd%3C%3D10".replace('+', "%20");
        let q = internal_search_query(Some(&raw));
        assert!(q.contains("q=usd%3E%3D1+usd%3C%3D10"), "got {q}");
    }

    #[test]
    fn always_forces_internet_scope_and_english() {
        let q = internal_search_query(None);
        assert!(q.contains("scope=internet"));
        assert!(q.contains("lang=en"));
    }

    #[test]
    fn page_and_limit_pass_through_with_defaults() {
        assert!(internal_search_query(None).contains("limit=60"), "default limit");
        let q = internal_search_query(Some("page=3&limit=100"));
        assert!(q.contains("page=3") && q.contains("limit=100"));
    }
}
