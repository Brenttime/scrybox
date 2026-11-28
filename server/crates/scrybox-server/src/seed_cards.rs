//! Port of POST /api/admin/seed-cards — `backend/src/routes/admin.js:19`
//! (lane A iter-49, `RUST_ROUTES=seed_cards`; the last lane-A route).
//!
//! Middleware order mirrored from server.js + admin.js:17 (probe-pinned the
//! same way as the `admin_users` port, iter-40): the global `normalJson`
//! (server.js:205-211, 1 MiB, strict) runs ABOVE authenticateToken — a
//! malformed-JSON POST answers the global handler's 500 and an oversize one
//! its 413 with no token at all; then authenticateToken (POST kills the
//! api-key leg via `is_get=false`); then the router-level requireAdmin twin
//! (`settings::admin_gate`); then the handler. Node's statsCache
//! .invalidateOnWrite sits on the bare '/api' mount BELOW server.js's
//! '/api/admin' mount — it never sees admin-surface writes; the
//! `on_proxied_write` call inside authorize is Rust-side cache hygiene only.
//!
//! Handler twin (admin.js:19-119):
//! - `MTG_SEED_SETS = ['lea','mh3']`, each via `getCardsBySet`
//!   (scryfallApi.js:887): fetchFromScryfall(`set:${code}`) — ONE
//!   /cards/search page (pagination deliberately skipped), 3 attempts, only
//!   429 re-throws the loop, any other throw breaks it; getCardsBySet
//!   swallows the throw (logs, returns []). normalizeCard(raw) (no lang →
//!   languages.resolve(undefined) → English) then cacheCards when non-empty;
//!   a cacheCards throw is swallowed by the SAME catch → the set yields [].
//!   A 500 ms pause follows every set call (inside Node's try; the call
//!   never rejects, so it always runs).
//! - Empty pool fallback: `SELECT * FROM card_cache LIMIT 500` through the
//!   shared db client (connection failures throw past getCardsBySet's catch
//!   into the route catch → 500, matching Node); rows go through parseCardRow
//!   (a throw is a route-catch 500); zero rows → 502 verbatim message.
//! - `seedSetIds`: first-appearance-dedupe of `MOCK_POOL.map(c => c.set_id)`
//!   (JS Set preserves insertion order).
//! - withAllocationLock (collectionHelpers.js:14 — in-process FIFO; Rust
//!   additionally takes a real BEGIN IMMEDIATE like every other writer port)
//!   around db.withDedicatedTransaction: removals GROUP BY sqlCardKey →
//!   `logicalInventoryStatus` guard per group → `ALLOCATION_CONFLICT` aborts the
//!   whole transaction (409, verbatim message); DELETE by set membership;
//!   168 inserts priced ≤ $10 + 40 ≤ $5. addedCount sums qty, NEVER row
//!   count — qty is 1|2 so the response count is random by design (parity
//!   scrubs the number and asserts it equals SUM(quantity) via read-back).
//! - `Math.random` legs: `floor(rand*len)` picks; `purchase_price` =
//!   parseFloat((rand*max).toFixed(2)) — {:.2}+parse is exact (no double is
//!   an exact .005 tie, so JS toFixed's tie-to-larger and Rust's
//!   round-half-even agree on every reachable input).
//! - `res.json {message}` (`ETag` via `json_response`; POST never revalidates).
//! - Route catch: code `ALLOCATION_CONFLICT` → 409 `{error: message}`;
//!   anything else → 500 {error: 'Failed to seed test cards'}.
//! - Non-POST methods: router.use(auth, admin) runs but no route matches, so
//!   Node's own chain answers (401/403 as gated, then the final-handler
//!   404 HTML) — Rust proxies them verbatim instead of re-gating.

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value};

use crate::admin_users::authorize;
use crate::auth;
use crate::card_cache::cache_normalized_cards;
use crate::card_norm::normalize_card;
use crate::collection_writes::{
    alloc_lock, internal_error, json_error, json_response, parse_body, read_parts, rebuild,
    too_large, BodyOutcome, Tx,
};
use crate::db::{DbPool, PooledConn};
use crate::decks_reads::{parse_card_row, rows_map};
use crate::scryfall::ScryOpts;
use crate::AppState;

/// `/api/admin/seed-cards` — POST only; every other method rides the
/// catch-all proxy verbatim (Node's router.use auth + final-handler 404).
pub async fn route_seed_cards(State(st): State<AppState>, req: Request) -> Response {
    if *req.method() != Method::POST {
        return crate::proxy(State(st), req).await;
    }
    handle_post(State(st), req).await
}

fn seed_error() -> Response {
    tracing::error!("SEEDING ERROR");
    json_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Failed to seed test cards",
    )
}

/// JS `x > 0` on the price columns (null/undefined → false; numeric strings
/// coerce; everything else NaN → false).
fn gt0(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f > 0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().is_ok_and(|f| f > 0.0),
        Some(Value::Bool(b)) => *b, // true → 1 > 0
        _ => false,
    }
}

/// JS `Number(v)` on SQL aggregates (always numeric here; null → 0).
fn num_of(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        Some(Value::Bool(b)) => f64::from(*b), // true → 1, false → 0
        _ => 0.0,
    }
}

/// Uniform [0,1) from the OS RNG (53-bit — same granularity as Math.random).
/// Unlike `Math.random`, the OS CSPRNG call is fallible: propagate the error
/// (parity: tls.rs propagates the same `getrandom::Error`).
fn js_random() -> Result<f64, getrandom::Error> {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b)?;
    let v = u64::from_be_bytes(b) >> 11;
    Ok((v as f64) / ((1u64 << 53) as f64))
}

/// `js_random` mapped to the route's ready-made 500, logging the CSPRNG error.
#[expect(clippy::result_large_err, reason = "Err is the route's ready-made HTTP reply")]
fn seed_random() -> Result<f64, Response> {
    js_random().map_err(|e| {
        tracing::error!(error = %e, "seed_cards: OS RNG unavailable");
        seed_error()
    })
}

/// `getCardsBySet(setCode)` — scryfallApi.js:887. Never Errs: every failure
/// (fetch throw past the 429-only retry, cacheCards throw) lands in Node's
/// catch which returns [] for that set.
async fn get_cards_by_set(st: &AppState, pool: &DbPool, url: &str, set_code: &str) -> Vec<Value> {
    // fetchFromScryfall(q, undefined, retries=3): only 429 continues the
    // loop; any other throw exits with the error (Node rethrows → catch).
    let mut body: Option<Value> = None;
    for i in 0..3u32 {
        match st.scry.get(url, &ScryOpts::default()).await {
            Ok(Some(v)) => {
                body = Some(v);
                break;
            }
            // Ok(None) = 2xx without a JSON object — axios hands back
            // `undefined` data and `(resp.data && resp.data.data) || []`
            // lands on []. Treat it as the empty answer, not a throw.
            Ok(None) => {
                body = Some(Value::Null);
                break;
            }
            Err(e) => {
                if e.is_status(429) && i + 1 < 3 {
                    continue;
                }
                tracing::error!("Error fetching MTG set {set_code} from Scryfall: {e}");
                return Vec::new();
            }
        }
    }
    let raws: Vec<Value> = body
        .as_ref()
        .and_then(|b| b.get("data"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let cards: Vec<Value> = raws.iter().map(|r| normalize_card(r, None)).collect();
    if !cards.is_empty() && !cache_set_cards(pool, set_code, &cards) {
        return Vec::new();
    }
    cards
}

/// cacheCards (db.run on the shared client) — a throw lands in the SAME
/// catch as the fetch error, so the set yields [] even though the cards were
/// fetched (faithful: cards are lost). False = Node would have thrown.
fn cache_set_cards(pool: &DbPool, set_code: &str, cards: &[Value]) -> bool {
    let maps: Vec<Map<String, Value>> =
        cards.iter().filter_map(Value::as_object).cloned().collect();
    match pool.get() {
        Ok(conn) => match cache_normalized_cards(&conn, &maps) {
            Ok(()) => true,
            Err(e) => {
                tracing::error!("Error fetching MTG set {set_code} from Scryfall: {e}");
                false
            }
        },
        Err(e) => {
            tracing::error!("Error fetching MTG set {set_code} from Scryfall: {e}");
            false
        }
    }
}

async fn handle_post(State(st): State<AppState>, req: Request) -> Response {
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st), req).await;
    };
    // Global normalJson above auth: oversize → 413, malformed → generic 500,
    // both with NO token. The handler ignores the parsed body entirely
    // (arrays/objects included — Node never touches req.body here).
    let (parts, bytes, oversize) = read_parts(req, crate::collection_writes::BODY_NORMAL).await;
    if oversize && crate::collection_writes::is_json_ct(&parts.headers) {
        return too_large();
    }
    match parse_body(&parts.headers, &bytes) {
        BodyOutcome::TooLarge => return too_large(),
        BodyOutcome::Invalid => return internal_error(),
        BodyOutcome::Parsed(_) => {}
    }
    let headers = parts.headers.clone();
    let method = parts.method.clone();
    let _req2 = rebuild(parts, &bytes);
    let user: auth::AuthUser = match authorize(
        &st,
        &pool,
        &headers,
        &method,
        false,
        "/api/admin/seed-cards",
    )
    .await
    {
        Ok(u) => u,
        Err(res) => return res,
    };
    let user_id = user.id;

    // --- route try { } catch → 500 'Failed to seed test cards' ---
    let mut mock_pool = fetch_seed_pool(&st, &pool).await;

    let fallback_conn = pool.get().map_err(|e| {
        tracing::error!(error = %e, "seed_cards pool");
    });
    let Ok(conn) = fallback_conn else {
        return seed_error();
    };

    if mock_pool.is_empty() {
        mock_pool = match backfill_from_cache(&conn) {
            Ok(v) => v,
            Err(res) => return res,
        };
    }

    let added_count = match seed_collection(conn, user_id, &mock_pool).await {
        Ok(n) => n,
        Err(res) => return res,
    };

    json_response(
        StatusCode::OK,
        &Value::Object(Map::from_iter([(
            "message".to_string(),
            Value::String(format!(
                "Successfully seeded a large test collection: {added_count} cards for admin user."
            )),
        )])),
    )
}

/// `MTG_SEED_SETS` loop: one /cards/search page per set, 500 ms apart.
async fn fetch_seed_pool(st: &AppState, pool: &DbPool) -> Vec<Value> {
    let mut mock_pool: Vec<Value> = Vec::new();
    for set_code in ["lea", "mh3"] {
        let url = format!("/cards/search?q=set%3A{set_code}");
        mock_pool.extend(get_cards_by_set(st, pool, &url, set_code).await);
        // Scryfall strictly requires 50-100ms between requests.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    mock_pool
}

/// Empty-pool fallback: up to 500 `card_cache` rows through parseCardRow;
/// zero rows is the verbatim 502. Err carries the already-built response.
#[expect(clippy::result_large_err, reason = "Err is the route's ready-made HTTP reply")]
fn backfill_from_cache(conn: &rusqlite::Connection) -> Result<Vec<Value>, Response> {
    let cached = rows_map(conn, "SELECT * FROM card_cache LIMIT 500", &[]).map_err(|e| {
        tracing::error!(error = ?e, "seed_cards cache fallback");
        seed_error()
    })?;
    if cached.is_empty() {
        return Err(json_error(
            StatusCode::BAD_GATEWAY,
            "Could not fetch seed card data from the card APIs, and local cache is empty. Try again shortly.",
        ));
    }
    tracing::info!(
        "Seed: APIs failed, falling back to {} locally cached cards.",
        cached.len()
    );
    parse_cached_rows(&cached)
}

/// parseCardRow over the cache rows; a row-parse failure mirrors Node's
/// throw into the route catch (500 'Failed to seed test cards').
#[expect(clippy::result_large_err, reason = "Err is the route's ready-made HTTP reply")]
fn parse_cached_rows(cached: &[Map<String, Value>]) -> Result<Vec<Value>, Response> {
    let mut pool = Vec::with_capacity(cached.len());
    for r in cached {
        if let Ok(m) = parse_card_row(r) {
            pool.push(Value::Object(m));
        } else {
            tracing::error!("seed_cards parseCardRow");
            return Err(seed_error());
        }
    }
    Ok(pool)
}

/// `[...new Set(MOCK_POOL.map(c => c.set_id))]` — first-appearance order.
fn collect_seed_set_ids(mock_pool: &[Value]) -> Vec<String> {
    let mut seed_set_ids: Vec<String> = Vec::new();
    for c in mock_pool {
        let sid = match c.get("set_id") {
            Some(Value::String(s)) => s.clone(),
            other => crate::collection_writes::js_to_string(other),
        };
        if !seed_set_ids.contains(&sid) {
            seed_set_ids.push(sid);
        }
    }
    seed_set_ids
}

/// The two pick whitelists (admin.js seed insert loop).
const CONDITIONS: [&str; 4] = [
    "Near Mint",
    "Lightly Played",
    "Moderately Played",
    "Heavily Played",
];
const LANGS: [&str; 4] = ["English", "English", "English", "Japanese"];

/// withAllocationLock + BEGIN IMMEDIATE, removals guard, DELETE, the 208
/// random inserts, commit (admin.js:44-110). Ok carries addedCount; Err is
/// the already-built 409/500 reply (the transaction is rolled back first).
#[expect(clippy::result_large_err, reason = "Err is the route's ready-made HTTP reply")]
async fn seed_collection(
    conn: PooledConn<'_>,
    user_id: i64,
    mock_pool: &[Value],
) -> Result<i64, Response> {
    let seed_set_ids = collect_seed_set_ids(mock_pool);
    let placeholders = seed_set_ids
        .iter()
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(",");
    let mut set_params: Vec<SqlValue> = seed_set_ids
        .iter()
        .map(|s| SqlValue::Text(s.clone()))
        .collect();
    set_params.insert(0, SqlValue::Integer(user_id));

    let _guard = alloc_lock().lock().await;
    let mut tx = match Tx::begin(&conn) {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(error = ?e, "seed_cards begin");
            return Err(seed_error());
        }
    };

    if let Err(res) = assert_removals_free(&conn, user_id, &set_params, &placeholders) {
        tx.rollback();
        return Err(res);
    }
    if let Err(res) = delete_seed_rows(&conn, &set_params, &placeholders) {
        tx.rollback();
        return Err(res);
    }
    let added_count = match insert_seed_rows(&conn, user_id, mock_pool) {
        Ok(n) => n,
        Err(res) => {
            tx.rollback();
            return Err(res);
        }
    };
    if let Err(e) = tx.commit() {
        tracing::error!(error = ?e, "seed_cards commit");
        return Err(seed_error());
    }
    Ok(added_count)
}

/// Removals + allocation guard (admin.js:48-64): every removal group must
/// leave enough unlocked stock, else the whole seed aborts with 409.
#[expect(clippy::result_large_err, reason = "Err is the route's ready-made HTTP reply")]
fn assert_removals_free(
    conn: &rusqlite::Connection,
    user_id: i64,
    set_params: &[SqlValue],
    placeholders: &str,
) -> Result<(), Response> {
    let removals_sql = format!(
        "SELECT MIN(c.card_id) AS card_id, SUM(c.quantity) AS remove_qty\n         FROM collection c\n         JOIN card_cache removed_cc ON removed_cc.id = c.card_id\n         WHERE c.user_id = ? AND c.quantity > 0\n           AND removed_cc.set_id IN ({})\n         GROUP BY {}",
        placeholders,
        crate::card_cache::card_key_sql("removed_cc")
    );
    let removals = match rows_map(conn, &removals_sql, set_params) {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = ?e, "seed_cards removals");
            return Err(seed_error());
        }
    };
    for removal in &removals {
        let card_id = removal.get("card_id").cloned().unwrap_or(Value::Null);
        let status =
            match crate::collection_writes::logical_inventory_status(conn, user_id, &card_id) {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!(error = ?e, "seed_cards inventory status");
                    return Err(seed_error());
                }
            };
        let conflict = match &status {
            None => true,
            Some(s) => {
                num_of(s.get("owned_qty")) - num_of(removal.get("remove_qty"))
                    < num_of(s.get("locked_qty"))
            }
        };
        if conflict {
            return Err(json_error(
                StatusCode::CONFLICT,
                "Check in decks using these cards before replacing the seed collection.",
            ));
        }
    }
    Ok(())
}

/// DELETE the seeded sets' collection rows (admin.js replacement step).
#[expect(clippy::result_large_err, reason = "Err is the route's ready-made HTTP reply")]
fn delete_seed_rows(
    conn: &rusqlite::Connection,
    set_params: &[SqlValue],
    placeholders: &str,
) -> Result<(), Response> {
    match conn.execute(
        &format!(
            "DELETE FROM collection WHERE user_id = ? AND card_id IN (\n           SELECT id FROM card_cache WHERE set_id IN ({placeholders})\n         )"
        ),
        rusqlite::params_from_iter(set_params.iter()),
    ) {
        Ok(_) => Ok(()),
        Err(e) => {
            tracing::error!(error = %e, "seed_cards delete");
            Err(seed_error())
        }
    }
}

/// printsForCard: USD-gated printing options, default `['Normal']`.
fn prints_for_card(card: &Value) -> Vec<&'static str> {
    let mut p = Vec::new();
    if gt0(card.get("price_normal")) {
        p.push("Normal");
    }
    if gt0(card.get("price_holofoil")) {
        p.push("Holofoil");
    }
    if p.is_empty() {
        p.push("Normal");
    }
    p
}

/// The 168 + 40 random inserts (admin.js:88-104). Ok carries addedCount
/// (sums qty, NEVER row count); Err mirrors Node's insert throw → route 500.
#[expect(clippy::result_large_err, reason = "Err is the route's ready-made HTTP reply")]
fn insert_seed_rows(
    conn: &rusqlite::Connection,
    user_id: i64,
    mock_pool: &[Value],
) -> Result<i64, Response> {
    let pool_len = mock_pool.len();
    let mut added_count: i64 = 0;
    for max_price in (0..168).map(|_| 10.0f64).chain((0..40).map(|_| 5.0f64)) {
        let card = &mock_pool[(seed_random()? * pool_len as f64).floor() as usize % pool_len];
        let card_id = card.get("id").cloned().unwrap_or(Value::Null);
        let card_id_s = match &card_id {
            Value::String(s) => s.clone(),
            other => crate::collection_writes::js_to_string(Some(other)),
        };
        let prints = prints_for_card(card);
        let print = prints[(seed_random()? * prints.len() as f64).floor() as usize % prints.len()];
        let condition = CONDITIONS[(seed_random()? * 4.0).floor() as usize % 4];
        let language = LANGS[(seed_random()? * 4.0).floor() as usize % 4];
        let qty = (seed_random()? * 2.0).floor() as i64 + 1;
        let purchase_price = format!("{:.2}", seed_random()? * max_price)
            .parse::<f64>()
            .unwrap_or(0.0);
        match conn.execute(
            "INSERT INTO collection (card_id, quantity, condition, printing, language, purchase_price, user_id)\n          VALUES (?, ?, ?, ?, ?, ?, ?)",
            rusqlite::params![card_id_s, qty, condition, print, language, purchase_price, user_id],
        ) {
            Ok(_) => added_count += qty,
            Err(e) => {
                tracing::error!(error = %e, "seed_cards insert");
                return Err(seed_error());
            }
        }
    }
    Ok(added_count)
}
