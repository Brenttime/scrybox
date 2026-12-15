//! PUT /api/decks/:id/checkout and PUT /api/decks/:id/return — the
//! checkout/return legs of the deck META write port (routes/decks.js:837
//! and the return twin). Split out of `decks_writes` (SB009 file length);
//! re-exported from the parent so `lib.rs` routing is unchanged.
//!
//! Every status, body and message was written against the actual Node
//! source plus live byte-pinning against the :3312 container — deliberate
//! deviations are documented on the functions.

use axum::extract::Request;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use rusqlite::types::Value as SqlValue;
use rusqlite::Connection;
use std::sync::Arc;

use crate::auth::{authenticate_async, bearer_token};
use crate::collection::truthy;
use crate::collection_writes::{
    alloc_lock, get_row_map, internal_error, is_basic_land, is_json_ct, js_to_string, json_error,
    json_response, node_exact, parse_body, read_parts, sql_is_basic_land_expr, too_large, tr,
    BodyOutcome, WriteError, BODY_NORMAL,
};
use crate::db::DbPool;
use crate::decks_reads::{coverage_sql, js_number, rows_map, sql_card_key};
use crate::AppState;
use serde_json::{json, Map, Value};

// ---------------------------------------------------------------------------
// PUT /api/decks/:id/checkout — routes/decks.js:837
// ---------------------------------------------------------------------------

pub async fn handle_checkout(
    Path(id): Path<String>,
    State(st): State<AppState>,
    req: Request,
) -> Response {
    if !st.owns("decks_writes") || req.method() != Method::PUT {
        return crate::proxy(State(st), req).await;
    }
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st), req).await;
    };
    let (parts, bytes, oversize) = read_parts(req, BODY_NORMAL).await;
    if oversize && is_json_ct(&parts.headers) {
        return too_large();
    }
    let headers: &HeaderMap = &parts.headers;
    match parse_body(headers, &bytes) {
        BodyOutcome::TooLarge => return too_large(),
        BodyOutcome::Invalid => return internal_error(),
        BodyOutcome::Parsed(_) => {}
    }
    let token = bearer_token(&parts.headers).map(str::to_string);
    let user = match authenticate_async(&pool, token.as_deref(), false).await {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    // statsCache.invalidateOnWrite twin: Node bumps the user's stats gen
    // after auth, before the handler body (REVIEW-writes L1).
    crate::stats::on_native_write(&st, user.id);
    checkout_deck(&pool, &id, user.id).await
}

// The checkout UPDATE: CTEs compute per-key owned and locked-elsewhere
// totals, then the guarded UPDATE flips checked_out only when every
// non-basic card key has coverage. {…} holes carry the same collation
// expression Node interpolates (LOWER(TRIM(name))).
const CHECKOUT_SQL_TEMPLATE: &str = "
      WITH target_keys AS (
        SELECT DISTINCT {key_t} AS card_key
        FROM deck_cards target_dc
        JOIN card_cache target_cc ON target_cc.id = target_dc.card_id
        WHERE target_dc.deck_id = ?1 AND target_dc.quantity > 0
      ),
      owned AS (
        SELECT {key_o} AS card_key, SUM(owned.quantity) AS owned_qty
        FROM card_cache owned_cc
        CROSS JOIN collection owned
        WHERE owned.card_id = owned_cc.id
          AND owned.user_id = ?2
          AND owned.quantity > 0
          AND {key_o} IN (SELECT card_key FROM target_keys)
        GROUP BY {key_o}
      ),
      locked AS (
        SELECT {key_l} AS card_key, SUM(locked_dc.quantity) AS locked_qty
        FROM deck_cards locked_dc
        JOIN card_cache locked_cc ON locked_cc.id = locked_dc.card_id
        JOIN decks locked_deck ON locked_deck.id = locked_dc.deck_id
        WHERE locked_deck.user_id = ?3
          AND locked_deck.checked_out = 1
          AND locked_dc.quantity > 0
          AND locked_deck.id != ?4
          AND {key_l} IN (SELECT card_key FROM target_keys)
        GROUP BY {key_l}
      )
      UPDATE decks AS target
      SET checked_out = 1, checked_out_at = CURRENT_TIMESTAMP
      WHERE target.id = ?5
        AND target.user_id = ?6
        AND target.checked_out = 0
        AND EXISTS (
          SELECT 1 FROM deck_cards present
          WHERE present.deck_id = target.id AND present.quantity > 0
        )
        AND NOT EXISTS (
          SELECT 1
          FROM deck_cards unresolved
          LEFT JOIN card_cache unresolved_cc ON unresolved_cc.id = unresolved.card_id
          WHERE unresolved.deck_id = target.id
            AND unresolved.quantity > 0
            AND unresolved_cc.id IS NULL
        )
        AND NOT EXISTS (
          SELECT 1
          FROM decks orphan_deck
          JOIN deck_cards orphan_dc ON orphan_dc.deck_id = orphan_deck.id
          LEFT JOIN card_cache orphan_cc ON orphan_cc.id = orphan_dc.card_id
          WHERE orphan_deck.user_id = target.user_id
            AND orphan_deck.checked_out = 1
            AND orphan_dc.quantity > 0
            AND orphan_cc.id IS NULL
        )
        AND NOT EXISTS (
          SELECT 1
          FROM (
            SELECT {key_n} AS card_key, SUM(needed_dc.quantity) AS needed_qty
            FROM deck_cards needed_dc
            JOIN card_cache needed_cc ON needed_cc.id = needed_dc.card_id
            WHERE needed_dc.deck_id = ?7
              AND needed_dc.quantity > 0
              AND NOT {basic}
            GROUP BY {key_n}
          ) needed
          LEFT JOIN owned ON owned.card_key = needed.card_key
          LEFT JOIN locked ON locked.card_key = needed.card_key
          WHERE needed.needed_qty >
            COALESCE(owned.owned_qty, 0) - COALESCE(locked.locked_qty, 0)
        )
      RETURNING id
    ";

fn checkout_sql() -> String {
    // Named .replace() instead of format!(): format! needs a literal. Each
    // hole occurs verbatim above and the expansions contain no braces, so
    // the chain reproduces the template exactly.
    let play = format!("({})", crate::decks_reads::PLAY_CARDS_SQL);
    CHECKOUT_SQL_TEMPLATE
        .replace("FROM deck_cards ", &format!("FROM {play} "))
        .replace("JOIN deck_cards ", &format!("JOIN {play} "))
        .replace("{key_t}", &sql_card_key("target_cc"))
        .replace("{key_o}", &sql_card_key("owned_cc"))
        .replace("{key_l}", &sql_card_key("locked_cc"))
        .replace("{key_n}", &sql_card_key("needed_cc"))
        .replace("{basic}", &sql_is_basic_land_expr("needed_cc"))
}

/// The seven bind parameters of the guarded checkout UPDATE (?1..?7 are
/// id, user, user, id, id, user, id).
fn checkout_params(id: &str, user_id: i64) -> [SqlValue; 7] {
    [
        SqlValue::Text(id.to_string()),
        SqlValue::Integer(user_id),
        SqlValue::Integer(user_id),
        SqlValue::Text(id.to_string()),
        SqlValue::Text(id.to_string()),
        SqlValue::Integer(user_id),
        SqlValue::Text(id.to_string()),
    ]
}

async fn checkout_deck(pool: &Arc<DbPool>, id: &str, user_id: i64) -> Response {
    const FAILED: &str = "Failed to checkout deck";
    let fail = |e: &dyn std::fmt::Debug| {
        tracing::error!("decks checkout: {e:?}");
        json_error(StatusCode::INTERNAL_SERVER_ERROR, FAILED)
    };
    // H3/M3: no pool checkout is held while waiting on alloc_lock below.
    // The checkout query's connection is taken INSIDE the lock — pre-fix a
    // single connection was taken up front and held across the alloc_lock
    // wait, so under the pool's live cap queued writers could starve the
    // lock holder (deadlock).
    let checked_out = {
        let _guard = alloc_lock().lock().await;
        let conn = match pool.get_async().await {
            Ok(c) => c,
            Err(e) => return fail(&e),
        };
        rows_map(&conn, &checkout_sql(), &checkout_params(id, user_id))
    };
    let checked_out = match checked_out {
        Ok(v) => v,
        Err(e) => return fail(&e),
    };
    if !checked_out.is_empty() {
        return json_response(
            StatusCode::OK,
            &json!({ "message": "Deck checked out successfully" }),
        );
    }
    // Diagnostics + mutation run outside the lock, like Node's — this
    // checkout is taken only on the slow path, after every alloc_lock wait.
    let conn = match pool.get_async().await {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };
    checkout_conflict_response(&conn, id, user_id)
}

/// Why the guarded UPDATE wrote nothing: missing/checked-out deck, empty or
/// unresolved deck, per-card coverage shortfalls, or a lost race.
fn checkout_conflict_response(conn: &Connection, id: &str, user_id: i64) -> Response {
    const FAILED: &str = "Failed to checkout deck";
    let fail = |e: &dyn std::fmt::Debug| {
        tracing::error!("decks checkout: {e:?}");
        json_error(StatusCode::INTERNAL_SERVER_ERROR, FAILED)
    };
    let deck = match get_row_map(
        conn,
        "SELECT id, checked_out FROM decks WHERE id = ?1 AND user_id = ?2",
        &[SqlValue::Text(id.to_string()), SqlValue::Integer(user_id)],
    ) {
        Ok(d) => d,
        Err(e) => return fail(&e),
    };
    let Some(deck) = deck else {
        return json_error(StatusCode::NOT_FOUND, "Deck not found or unauthorized");
    };
    if tr(deck.get("checked_out")) {
        return json_error(
            StatusCode::CONFLICT,
            "This deck is already checked out for play.",
        );
    }
    let source_sql = format!(
        "SELECT COUNT(*) AS card_types,
          COALESCE(SUM(CASE WHEN cc.id IS NULL THEN 1 ELSE 0 END), 0) AS unresolved
        FROM ({}) dc LEFT JOIN card_cache cc ON cc.id = dc.card_id
        WHERE dc.deck_id = ?1 AND dc.quantity > 0",
        crate::decks_reads::PLAY_CARDS_SQL,
    );
    let source_state = match get_row_map(
        conn,
        &source_sql,
        &[SqlValue::Text(id.to_string())],
    ) {
        Ok(r) => r,
        Err(e) => return fail(&e),
    };
    let ss = source_state.unwrap_or_default();
    if !tr(ss.get("card_types")) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "This deck has no cards to check out.",
        );
    }
    if tr(ss.get("unresolved")) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "This deck contains cards whose details are unavailable. Refresh or re-import it before checkout.",
        );
    }
    checkout_shortfall_response(conn, id, user_id)
}

/// The coverage-diagnostics leg of the conflict explanation: per-card
/// shortfall details (400) or the lost-race conflict (409).
fn checkout_shortfall_response(conn: &Connection, id: &str, user_id: i64) -> Response {
    const FAILED: &str = "Failed to checkout deck";
    let fail = |e: &dyn std::fmt::Debug| {
        tracing::error!("decks checkout: {e:?}");
        json_error(StatusCode::INTERNAL_SERVER_ERROR, FAILED)
    };
    let details = match coverage_shortfall_details(conn, id, user_id) {
        Ok(v) => v,
        Err(e) => return fail(&e),
    };
    if !details.is_empty() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Not enough cards available to check out this deck.", "details": details }),
        );
    }
    json_response(
        StatusCode::CONFLICT,
        &json!({ "error": "Card availability changed before checkout completed. Refresh and try again." }),
    )
}

/// Per-key ownership shortfalls (owned minus locked-elsewhere vs required),
/// skipping basic lands, as the Node diagnostics' "Missing Nx Name
/// (Owned: a, In Use: b)" strings.
fn coverage_shortfall_details(
    conn: &Connection,
    id: &str,
    user_id: i64,
) -> Result<Vec<Value>, WriteError> {
    let cards = rows_map(
        conn,
        &coverage_sql(),
        &[
            SqlValue::Text(id.to_string()),
            SqlValue::Integer(user_id),
            SqlValue::Integer(user_id),
            SqlValue::Text(id.to_string()),
        ],
    )?;
    let mut details: Vec<Value> = Vec::new();
    for card in &cards {
        let mut probe = Map::new();
        probe.insert(
            "name".into(),
            card.get("name").cloned().unwrap_or(Value::Null),
        );
        probe.insert(
            "supertype".into(),
            card.get("supertype").cloned().unwrap_or(Value::Null),
        );
        probe.insert(
            "subtypes".into(),
            card.get("subtypes").cloned().unwrap_or(Value::Null),
        );
        if is_basic_land(&probe) {
            continue;
        }
        let available = js_or_number(card.get("owned_qty")) - js_or_number(card.get("locked_qty"));
        if js_or_number(card.get("required_qty")) > available {
            let deficit = js_number(card.get("required_qty")) - available;
            details.push(Value::String(format!(
                "Missing {}x {} (Owned: {}, In Use: {})",
                js_to_string(Some(&crate::collection::json_num(deficit))),
                js_to_string(card.get("name")),
                js_to_string(card.get("owned_qty")),
                js_to_string(card.get("locked_qty")),
            )));
        }
    }
    Ok(details)
}

/// `Number(x || 0)` — the diagnostics' falsy-collapse before `Number()`.
fn js_or_number(v: Option<&Value>) -> f64 {
    match v {
        Some(x) if truthy(x) => js_number(Some(x)),
        _ => 0.0,
    }
}

// ---------------------------------------------------------------------------
// PUT /api/decks/:id/return — routes/decks.js:987
// ---------------------------------------------------------------------------

pub async fn handle_return(
    Path(id): Path<String>,
    State(st): State<AppState>,
    req: Request,
) -> Response {
    if !st.owns("decks_writes") || req.method() != Method::PUT {
        return crate::proxy(State(st), req).await;
    }
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st), req).await;
    };
    let (parts, bytes, oversize) = read_parts(req, BODY_NORMAL).await;
    if oversize && is_json_ct(&parts.headers) {
        return too_large();
    }
    let headers: &HeaderMap = &parts.headers;
    match parse_body(headers, &bytes) {
        BodyOutcome::TooLarge => return too_large(),
        BodyOutcome::Invalid => return internal_error(),
        BodyOutcome::Parsed(_) => {}
    }
    let token = bearer_token(&parts.headers).map(str::to_string);
    let user = match authenticate_async(&pool, token.as_deref(), false).await {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    // statsCache.invalidateOnWrite twin: Node bumps the user's stats gen
    // after auth, before the handler body (REVIEW-writes L1).
    crate::stats::on_native_write(&st, user.id);
    return_deck(&pool, &id, user.id).await
}

async fn return_deck(pool: &Arc<DbPool>, id: &str, user_id: i64) -> Response {
    const FAILED: &str = "Failed to return deck";
    let fail = |e: &dyn std::fmt::Debug| {
        tracing::error!("decks return: {e:?}");
        json_error(StatusCode::INTERNAL_SERVER_ERROR, FAILED)
    };
    let conn = match pool.get_async().await {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };
    let deck = match get_row_map(
        &conn,
        "SELECT id FROM decks WHERE id = ?1 AND user_id = ?2",
        &[SqlValue::Text(id.to_string()), SqlValue::Integer(user_id)],
    ) {
        Ok(d) => d,
        Err(e) => return fail(&e),
    };
    if deck.is_none() {
        return json_error(StatusCode::NOT_FOUND, "Deck not found or unauthorized");
    }
    // Ownership was proven by the SELECT; the UPDATE itself is id-scoped
    // only — and returns 200 even when it changes 0 rows.
    if let Err(e) = conn.execute(
        "UPDATE decks SET checked_out = 0, checked_out_at = NULL WHERE id = ?1",
        rusqlite::params![SqlValue::Text(id.to_string())],
    ) {
        return fail(&e);
    }
    json_response(
        StatusCode::OK,
        &json!({ "message": "Deck returned to collection successfully" }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::PoolConfig;
    use rusqlite::Connection;
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn checkout_deck_never_holds_a_checkout_across_alloc_lock() {
        // H3/M3 (REVIEW-writes): pre-fix, checkout_deck took the pool's
        // only connection BEFORE awaiting alloc_lock. A lock holder that
        // then needed a connection (the bulk_delete/delete_inner lock-then-
        // get shape) starved forever — deadlock under the pool's live cap.
        // Red-before-fix: with the get-before-lock pattern the holder join
        // below times out. Positive control: pre-fix (and post-fix) a
        // writer with no competing lock holder completes normally — see
        // tests/decks_writes.rs checkout coverage.
        let dir = std::env::temp_dir().join(format!("scrybox-checkout-cap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.db");
        {
            let setup = Connection::open(&path).unwrap();
            setup
                .execute_batch(include_str!("../../tests/schema_fixture.sql"))
                .unwrap();
        }
        // Exactly one connection may be LIVE.
        let pool = Arc::new(
            DbPool::open_with(
                &path,
                PoolConfig {
                    max: 1,
                    cache_kb: 2048,
                    mmap_kb: 0,
                    live_max: 1,
                },
            )
            .unwrap(),
        );

        // Lock holder: takes alloc_lock, waits until the writer is queued,
        // THEN needs a connection (lock-then-get, like bulk_delete).
        let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
        let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
        let hp = Arc::clone(&pool);
        let holder = tokio::spawn(async move {
            let _g = alloc_lock().lock().await;
            let _sent = held_tx.send(());
            // Wait until the queued writer has had time to reach its
            // (pre-fix) get-before-lock block, then demand a connection.
            let _received = go_rx.await;
            let c = hp.get().unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            drop(c);
        });
        held_rx.await.unwrap();

        // Queued writer: must not be holding a checkout while it waits on
        // the lock. Deck 999 does not exist → 404 after the lock section.
        let cp = Arc::clone(&pool);
        let writer = tokio::spawn(async move { checkout_deck(&cp, "999", 1).await });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let _sent = go_tx.send(());

        tokio::time::timeout(std::time::Duration::from_secs(5), holder)
            .await
            .expect("M3: alloc_lock holder starved — checkout held across the lock wait")
            .unwrap();
        let resp = tokio::time::timeout(std::time::Duration::from_secs(5), writer)
            .await
            .expect("M3: checkout_deck deadlocked behind the pool cap")
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(pool.live_count(), 0);
    }
}
