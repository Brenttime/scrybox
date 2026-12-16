//! Native port of the deck READ routes from `backend/src/routes/decks.js`:
//! `GET /` (deck list), `GET /:id` (deck detail) and `GET /:id/locations`
//! (checkout coverage). Mounted as the `decks_reads` route group;
//! everything else on /api/decks (POSTs, checkout/return, combos, synergy,
//! register-collection) stays proxied to Node untouched. PUT/DELETE on the
//! shared shapes delegate to `decks_writes` when that group is owned
//! (`route_entry` in `lib.rs`, `handle_card` in `decks_writes`).
//!
//! Every status, body and message was written against the actual Node source
//! (routes/decks.js:85-156, 337-520, utils/deckPricing.js, deckCommander.js,
//! deckOwnership.js, deckListCache.js, deckDisplayPrintings.js, deckRules.js,
//! priceHelpers.js parseCardRow/applyProxyRarity) plus live byte-pinning
//! against the :3312 container (dk/dr parity cases in bench/parity.mjs).
//!
//! Key JS semantics reproduced deliberately:
//!   * `getOrBuild`'s per-user deck-list cache keyed on `deck_list_revision`
//!     (utils/deckListCache.js), incl. the X-Deck-List-Cache hit/miss header,
//!     the `DECK_LIST_CACHE=0` kill and the "only store if the revision did not
//!     move while building" rule. The store lives on `AppState` (per process,
//!     like Node's module-level Map).
//!   * `res.json`'s Express-default weak `ETag` + `If-None-Match`/304 with the
//!     `fresh@0.5.2` standalone-no-cache gate (same twin as `search_history`).
//!   * JSON key order is the object-literal/spread order of the Node code
//!     (`serde_json` `preserve_order` + first-position-stable re-insert).
//!   * `Number()`/`||`/falsy collapse rules on the price paths.
//!   * `String.prototype.localeCompare` (full-icu CLDR root) for the
//!     locations tie-break and the owned-printing pick, via `icu_collator`'s
//!     root collator — 0-diff vs the container's ICU 78.3 on the whole
//!     `card_cache` name corpus + 22k pairwise probes.
//!
//! Layout: `js.rs` (JS twins), `rows.rs` (DB row plumbing), `pricing.rs`,
//! `minimum_value.rs`, `printings.rs`, `cached.rs` (deck-list cache), `detail.rs`
//! (detail + locations); this file holds the route entries and the shared
//! read-response plumbing.

mod cached;
mod detail;
mod js;
mod minimum_value;
mod pricing;
mod printings;
mod rows;

use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::extract::{Path, State};
use axum::http::response::Builder;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;

use crate::auth::{bearer_token, AuthUser};
use crate::collection::{body_etag, etag_matches, gzip_bytes, wants_encoding};
use crate::collection_writes::{
    internal_error, is_json_ct, json_error, node_exact, parse_body, read_parts, too_large,
    BodyOutcome,
};
use crate::db::DbPool;
use crate::AppState;

use crate::decks_reads::detail::{build_deck_detail, build_deck_locations, DetailError};

// Public surface of the decks_reads group (paths kept stable for the rest of
// the crate while the implementation lives in submodules).
pub(crate) use self::detail::coverage_sql;
pub(crate) use self::js::{js_number, js_trim};
pub(crate) use self::minimum_value::{get_cheapest_prices, get_cheapest_printings};
pub(crate) use self::pricing::{
    current_printing_price, deck_current_print_values, empty_deck_minimum_value, round_cents,
};
pub(crate) use self::printings::root_collator;
pub(crate) use self::rows::{chunked, one_row, parse_card_row, rows_map, sql_card_key};

// ---------------------------------------------------------------------------
// Route entries
// ---------------------------------------------------------------------------

/// GET /api/decks. Non-GET shapes never mount here (POST /api/decks stays
/// fully proxied); defensive proxy anyway.
pub async fn handle_list(State(st): State<AppState>, req: Request) -> Response {
    let req = head_as_get(&st, req);
    if !st.owns("decks_reads") || st.db.is_none() || req.method() != Method::GET {
        return crate::proxy(State(st), req).await;
    }
    // INFALLIBLE: st.db.is_none() is checked (and proxied) just above
    let pool = st.db.clone().expect("db checked above");
    let (parts, bytes, oversize) = read_parts(req, crate::collection_writes::BODY_NORMAL).await;
    if oversize && is_json_ct(&parts.headers) {
        return too_large();
    }
    // express.json runs globally ahead of the auth gate (iter-28 live pin):
    // a GET carrying an unparseable JSON body answers 500 before auth.
    match parse_body(&parts.headers, &bytes) {
        BodyOutcome::TooLarge => return too_large(),
        BodyOutcome::Invalid => return internal_error(),
        BodyOutcome::Parsed(_) => {}
    }
    let token = bearer_token(&parts.headers).map(str::to_string);
    let user = match crate::auth::authenticate_async(&pool, token.as_deref(), true).await {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };

    let headers = parts.headers;
    let store = Arc::clone(&st.deck_list_cache);
    let outcome = tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| {
            tracing::error!(error = %e, "decks_reads: pool");
        })?;
        cached::build_deck_list_cached(&conn, user.id, &store).map_err(|e| {
            tracing::error!(error = %e, "decks_reads: list build");
        })
    })
    .await;
    let Ok(Ok((raw, hit))) = outcome else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to retrieve decks",
        );
    };
    json_read_response(
        &headers,
        raw,
        [("x-deck-list-cache", if hit { "hit" } else { "miss" })],
    )
}

pub async fn handle_detail(
    Path(id): Path<String>,
    State(st): State<AppState>,
    req: Request,
) -> Response {
    guard_get(st, req, "decks_reads", |pool, headers, user| async move {
        let id2 = id.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            let conn = pool.get().map_err(|e| {
                tracing::error!(error = %e, "decks_reads: pool");
                DetailError::Db
            })?;
            build_deck_detail(&conn, &id2, user.id)
        })
        .await;
        match outcome {
            Ok(Ok(raw)) => json_read_response(&headers, raw, Vec::<(String, String)>::new()),
            Ok(Err(DetailError::NotFound)) => json_error(StatusCode::NOT_FOUND, "Deck not found"),
            Ok(Err(DetailError::Unresolved)) => json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "This deck contains cards whose details are unavailable. Remove or re-import them before continuing.",
            ),
            Ok(Err(DetailError::Db)) | Err(_) => {
                json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to retrieve deck details")
            }
        }
    })
    .await
}

pub async fn handle_locations(
    Path(id): Path<String>,
    State(st): State<AppState>,
    req: Request,
) -> Response {
    guard_get(st, req, "decks_reads", |pool, headers, user| async move {
        let id2 = id.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            let conn = pool.get().map_err(|e| {
                tracing::error!(error = %e, "decks_reads: pool");
                DetailError::Db
            })?;
            build_deck_locations(&conn, &id2, user.id)
        })
        .await;
        match outcome {
            Ok(Ok(raw)) => json_read_response(&headers, raw, Vec::<(String, String)>::new()),
            Ok(Err(DetailError::NotFound)) => json_error(StatusCode::NOT_FOUND, "Deck not found"),
            Ok(Err(DetailError::Unresolved)) => json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Deck contains cards with missing metadata",
            ),
            Ok(Err(DetailError::Db)) | Err(_) => json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to retrieve checkout coverage",
            ),
        }
    })
    .await
}

/// Dispatcher for the /api/decks/{id} shape shared by the two decks groups.
/// Method and route ownership decide; anything this pair does not own proxies.
pub async fn route_entry(
    Path(id): Path<String>,
    State(st): State<AppState>,
    req: Request,
) -> Response {
    let req = head_as_get(&st, req);
    if req.method() == Method::GET && st.owns("decks_reads") {
        return handle_detail(Path(id), State(st), req).await;
    }
    if st.owns("decks_writes") {
        return crate::decks_writes::handle_entry(Path(id), State(st), req).await;
    }
    crate::proxy(State(st), req).await
}

/// Express routes HEAD through the matching GET handler (router.get also
/// answers HEAD; Node's http layer drops the body, headers incl.
/// Content-Length/ETag stay). With no Node upstream the method-mismatch
/// proxy leg would answer finalhandler's 404 instead, so standalone serves
/// HEAD as GET — hyper strips the body on the wire for a HEAD request.
/// Hybrid keeps forwarding HEAD to Node untouched.
pub(crate) fn head_as_get(st: &AppState, mut req: Request) -> Request {
    if req.method() == Method::HEAD && st.cfg.node_upstream.is_empty() {
        *req.method_mut() = Method::GET;
    }
    req
}

/// Shared prologue: route ownership, body-parse-before-auth, auth gate.
pub(crate) async fn guard_get<F, Fut>(st: AppState, req: Request, group: &str, f: F) -> Response
where
    F: FnOnce(Arc<DbPool>, HeaderMap, AuthUser) -> Fut,
    Fut: std::future::Future<Output = Response>,
{
    let req = head_as_get(&st, req);
    if !st.owns(group) || st.db.is_none() || req.method() != Method::GET {
        return crate::proxy(State(st), req).await;
    }
    // INFALLIBLE: st.db.is_none() is checked (and proxied) just above
    let pool = st.db.clone().expect("db checked above");
    let (parts, bytes, oversize) = read_parts(req, crate::collection_writes::BODY_NORMAL).await;
    if oversize && is_json_ct(&parts.headers) {
        return too_large();
    }
    match parse_body(&parts.headers, &bytes) {
        BodyOutcome::TooLarge => return too_large(),
        BodyOutcome::Invalid => return internal_error(),
        BodyOutcome::Parsed(_) => {}
    }
    let token = bearer_token(&parts.headers).map(str::to_string);
    let user = match crate::auth::authenticate_async(&pool, token.as_deref(), true).await {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    f(pool, parts.headers, user).await
}

/// Append the validated extra headers to a response builder, silently
/// skipping pairs that are not valid header names/values (the original
/// `if let (Ok, Ok)` filter).
fn builder_with_extras(builder: Builder, extras: &[(String, String)]) -> Builder {
    let mut b = builder;
    for (k, v) in extras {
        if let (Ok(k), Ok(v)) = (k.parse::<header::HeaderName>(), v.parse::<HeaderValue>()) {
            b = b.header(k, v);
        }
    }
    b
}

/// Express-default-body-ETag JSON read: If-None-Match + fresh -> 304 with the
/// tag and no body (Content-Type is removed on 304 by res.send), else 200 with
/// content-type/etag (+ optional extra headers, compression like the shared
/// module's res.json-through-compression path).
pub(crate) fn json_read_response<I, T>(headers: &HeaderMap, raw: Vec<u8>, extras: I) -> Response
where
    I: IntoIterator<Item = (T, T)>,
    T: Into<String>,
{
    let tag = body_etag(&raw);
    let extras: Vec<(String, String)> = extras
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
    if fresh_allows_304(headers) {
        if let Some(inm) = headers.get("if-none-match").and_then(|v| v.to_str().ok()) {
            if etag_matches(Some(inm), &tag) {
                let b = builder_with_extras(
                    Response::builder()
                        .status(StatusCode::NOT_MODIFIED)
                        .header(header::ETAG, &tag),
                    &extras,
                );
                // INFALLIBLE: constant status + visible-ASCII header values (ETag/static strings); Response::builder cannot fail
                return b.body(Body::empty()).expect("valid response parts");
            }
        }
    }
    let ae = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok());
    let use_gzip = wants_encoding(ae, "gzip", raw.len());
    let bytes = if use_gzip {
        Body::from(gzip_bytes(&raw))
    } else {
        Body::from(raw)
    };
    let mut resp = builder_with_extras(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
            .header(header::ETAG, tag),
        &extras,
    );
    if use_gzip {
        resp = resp
            .header(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"))
            .header(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    // INFALLIBLE: constant status + visible-ASCII header values (ETag/static strings); Response::builder cannot fail
    resp.body(bytes).expect("valid response parts")
}

/// npm `fresh` (Express `req.fresh`): a request `Cache-Control` carrying the
/// standalone `no-cache` directive disables the `ETag` 304 entirely —
/// live-pinned vs the container's `fresh@0.5.2` (iter-27).
pub(crate) fn fresh_allows_304(headers: &HeaderMap) -> bool {
    match headers
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
    {
        Some(cc) => !cc.split(',').any(|d| d.trim() == "no-cache"),
        None => true,
    }
}

// ---------------------------------------------------------------------------
// Unit tests (integration contract lives in tests/decks_reads.rs; live
// byte-parity in bench/parity.mjs dr_* cases)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decks_reads::cached::{build_deck_list_cached_with, current_revision};
    use crate::decks_reads::js::{js_math_round, js_or};
    use crate::decks_reads::pricing::cheapest_eligible_price;
    use crate::poison::LockExt;
    use rusqlite::Connection;
    use serde_json::{json, Map, Value};
    use std::collections::HashMap;

    #[test]
    fn js_number_matches_node_number() {
        assert!(js_number(None).is_nan());
        assert_eq!(js_number(Some(&json!(null))), 0.0);
        assert_eq!(js_number(Some(&json!(true))), 1.0);
        assert_eq!(js_number(Some(&json!(42))), 42.0);
        assert_eq!(js_number(Some(&json!(" 007 "))), 7.0);
        assert_eq!(js_number(Some(&json!(""))), 0.0);
        assert_eq!(js_number(Some(&json!("1e3"))), 1000.0);
        assert_eq!(js_number(Some(&json!(".5"))), 0.5);
        assert_eq!(js_number(Some(&json!("0x10"))), 16.0);
        assert!(js_number(Some(&json!("abc"))).is_nan());
        assert!(js_number(Some(&json!("inf"))).is_nan()); // JS Number('inf') === NaN
        assert_eq!(js_number(Some(&json!("Infinity"))), f64::INFINITY);
        assert_eq!(js_number(Some(&json!([5]))), 5.0); // ToPrimitive join
        assert!(js_number(Some(&json!([1, 2]))).is_nan());
        assert!(js_number(Some(&json!({}))).is_nan());
    }

    #[test]
    fn js_math_round_matches_node() {
        assert_eq!(js_math_round(2.5), 3.0);
        assert_eq!(js_math_round(-2.5), -2.0);
        assert_eq!(js_math_round(2.499_999_9), 2.0);
        assert_eq!(js_math_round(-0.5), -0.0);
    }

    #[test]
    fn round_cents_cents_math() {
        // 0.1+0.2 floor artifact must round to 0.3 like Node.
        assert_eq!(round_cents(0.1 + 0.2), json!(0.3));
        assert_eq!(round_cents(0.0), json!(0));
        assert_eq!(round_cents(12.0), json!(12));
    }

    #[test]
    fn cheapest_eligible_and_current_printing() {
        let row = json!({
            "price_normal": 0.5, "price_holofoil": 0.9, "price_etched": 0,
            "price_trend": 0.4, "price_currency": null
        })
        .as_object()
        .unwrap()
        .clone();
        assert_eq!(cheapest_eligible_price(&row), Some(0.4));
        assert_eq!(current_printing_price(&row), Some(0.4));
        let eur = json!({"price_normal": 0.5, "price_currency": "eur"})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(current_printing_price(&eur), None);
        let allnull = json!({"price_currency": "USD"})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(current_printing_price(&allnull), None);
    }

    #[test]
    fn deck_current_print_values_math() {
        let rows: Vec<Map<String, Value>> = [
            json!({"quantity": 2, "current_price": 0.3, "price_estimated": 0}),
            json!({"quantity": 1, "current_price": null, "price_estimated": 0}),
            json!({"quantity": 2, "current_price": 0.6, "price_estimated": 1}),
            json!({"quantity": 0, "current_price": 1.0, "price_estimated": 0}),
        ]
        .into_iter()
        .map(|v| v.as_object().unwrap().clone())
        .collect();
        let out = deck_current_print_values(&rows);
        assert_eq!(out.get("current_printing_value"), Some(&json!(1.8)));
        assert_eq!(out.get("current_unpriced_cards"), Some(&json!(1)));
        assert_eq!(out.get("current_estimated_cards"), Some(&json!(2)));
    }

    /// H2 (review/REVIEW-concurrency-jobs.md): getOrBuild must capture the
    /// revision BEFORE the build and only store if it is still current
    /// afterwards (Node deckListCache.js:19-24). Pre-fix, the store decision
    /// re-read the revision twice AFTER the build, so a build that raced a
    /// revision-bumping write cached its mixed body under the new revision.
    #[test]
    fn deck_list_store_requires_revision_unchanged_across_build() {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open(dir.path().join("h2.db")).unwrap();
        conn.execute_batch(include_str!("../../tests/schema_fixture.sql"))
            .unwrap();
        conn.execute_batch(
            "INSERT INTO users (id, username, password_hash, role, share_token) VALUES (1,'u1','x','member','tok-h2');
             INSERT INTO decks (id, user_id, name, created_at) VALUES (101, 1, 'D', '2026-01-01 00:00:00');
             INSERT OR IGNORE INTO deck_list_revision (id, revision) VALUES (1, 0);",
        )
        .unwrap();
        let store: std::sync::Mutex<HashMap<i64, (i64, Vec<u8>)>> =
            std::sync::Mutex::new(HashMap::new());

        // 1) Quiet build: stored under the current revision; second call hits
        //    without running the builder.
        let quiet = |_: &Connection| Ok(b"body-A".to_vec());
        let (b1, hit1) = build_deck_list_cached_with(&conn, 1, &store, quiet).unwrap();
        assert!(!hit1 && b1 == b"body-A");
        let rev1 = current_revision(&conn).unwrap().unwrap();
        assert_eq!(store.guard().get(&1), Some(&(rev1, b"body-A".to_vec())));
        let (b2, hit2) = build_deck_list_cached_with(
            &conn,
            1,
            &store,
            |_: &Connection| -> Result<Vec<u8>, rusqlite::Error> { unreachable!() },
        )
        .unwrap();
        assert!(hit2 && b2 == b"body-A");

        // 2) The race: builder bumps deck_list_revision mid-build (simulates
        //    the concurrent deck write the body never fully observed). Node
        //    drops such a body; pre-fix Rust stored it under the NEW revision.
        let racy = |c: &Connection| -> Result<Vec<u8>, rusqlite::Error> {
            c.execute_batch(
                "INSERT INTO deck_cards (deck_id, card_id, quantity) VALUES (101, 'z-etali', 1);",
            )
            .unwrap(); // deck_list_rev_deck_cards_insert fires
            Ok(b"body-B-mixed".to_vec())
        };
        let (b3, hit3) = build_deck_list_cached_with(&conn, 2, &store, racy).unwrap();
        assert!(!hit3 && b3 == b"body-B-mixed"); // fresh body is still served once
        let after = current_revision(&conn).unwrap().unwrap();
        assert!(after > rev1, "builder must have bumped the revision");
        assert!(
            !store.guard().contains_key(&2),
            "H1/H2: body built while the revision moved must NOT be cached (would serve stale until the next bump)"
        );

        // 3) After the dropped build, a clean build stores under the new revision.
        let (b4, hit4) =
            build_deck_list_cached_with(&conn, 2, &store, |_: &Connection| Ok(b"body-C".to_vec()))
                .unwrap();
        assert!(!hit4 && b4 == b"body-C");
        assert_eq!(store.guard().get(&2), Some(&(after, b"body-C".to_vec())));
    }

    #[test]
    fn key_order_is_first_position_stable() {
        // Mirrors the V8 property semantics rows_map relies on.
        let mut m = Map::new();
        m.insert("a".into(), json!(1));
        m.insert("b".into(), json!(2));
        m.insert("a".into(), json!(3));
        assert_eq!(m.keys().collect::<Vec<_>>(), vec!["a", "b"]);
    }

    #[test]
    fn collator_matches_pinned_node_icu_vectors() {
        // Vectors generated with the container's Node 22.23.4 (full-icu 78.3):
        // a.localeCompare(b) signs.
        let coll = root_collator();
        let sign = |a: &str, b: &str| coll.compare(a, b) as i8;
        // ICU expands Æ→AE at primary: 'Æther' sorts WITH 'Aether' names.
        assert_eq!(sign("Æther Snap", "Aether Vial"), -1);
        // Lowercase before uppercase at tertiary (opposite of code units).
        assert_eq!(sign("giant Slug", "Gibbering Descent"), -1);
        assert_eq!(sign("apple", "Apple"), -1);
        // Underscore names sort before quote-led names (CLDR primary order).
        assert_eq!(sign("_____", "\"Ach! Hans, Run!\""), -1);
        // Pinned from the container: Node says -1 (CLDR sorts '+' before '1').
        assert_eq!(sign("+2 Mace", "17-Year Cicadas"), -1);
        // Equal primary but case-distinguishing → not 0 (auto sensitivity).
        assert_ne!(sign("Ab", "ab"), 0);
    }

    #[test]
    fn js_or_matches_falsy_collapse() {
        let name = json!("Name");
        assert_eq!(js_or(Some(&json!(null)), &name), &name);
        assert_eq!(js_or(Some(&json!("")), &name), &name);
        assert_eq!(js_or(Some(&json!(0)), &name), &name);
        assert_eq!(js_or(Some(&json!("P")), &name), &json!("P"));
        assert_eq!(js_or(None, &name), &name);
    }
}

#[cfg(test)]
mod poison_m2 {
    //! REVIEW-errors-maint M2 (lane-A remainder): the deck-list body store
    //! locks through `crate::poison::LockExt`; one panic under the guard
    //! must not turn every later deck-list read into a permanent 500.
    use crate::decks_reads::cached::{build_deck_list_cached_with, current_revision};
    use crate::poison::LockExt;
    use rusqlite::Connection;
    use std::collections::HashMap;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    #[test]
    fn deck_list_store_survives_a_poisoning_panic() {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open(dir.path().join("m2.db")).unwrap();
        conn.execute_batch(include_str!("../../tests/schema_fixture.sql"))
            .unwrap();
        conn.execute_batch(
            "INSERT OR IGNORE INTO deck_list_revision (id, revision) VALUES (1, 0);",
        )
        .unwrap();
        let store: std::sync::Mutex<HashMap<i64, (i64, Vec<u8>)>> =
            std::sync::Mutex::new(HashMap::new());
        let poisoned = catch_unwind(AssertUnwindSafe(|| {
            std::thread::scope(|s| {
                s.spawn(|| {
                    let _g = store.lock().unwrap();
                    panic!("simulated panic under the deck-list store guard");
                });
            });
        }));
        assert!(
            poisoned.is_err(),
            "precondition: the poisoning thread must panic"
        );
        // Pre-fix (`.lock().unwrap()`) this panicked with "mutex is poisoned".
        let (body, hit) =
            build_deck_list_cached_with(&conn, 1, &store, |_: &Connection| Ok(b"body-M2".to_vec()))
                .unwrap();
        assert!(
            !hit && body == b"body-M2",
            "cold build must survive poisoning"
        );
        let rev = current_revision(&conn).unwrap().unwrap();
        assert_eq!(
            store.guard().get(&1),
            Some(&(rev, b"body-M2".to_vec())),
            "store write survives"
        );
        let (_, hit2) = build_deck_list_cached_with(
            &conn,
            1,
            &store,
            |_: &Connection| -> Result<Vec<u8>, rusqlite::Error> {
                unreachable!("second call must hit the poisoned-but-recovered store")
            },
        )
        .unwrap();
        assert!(hit2, "cache hit must survive a poisoned store");
    }
}
pub(crate) const PLAY_CARDS_SQL: &str = "SELECT deck_id, card_id, quantity FROM deck_cards
    UNION ALL
    SELECT s.deck_id, s.card_id, s.quantity FROM deck_sideboard_cards s
    JOIN decks d ON d.id = s.deck_id WHERE COALESCE(d.sideboard_enabled, 0) = 1";
