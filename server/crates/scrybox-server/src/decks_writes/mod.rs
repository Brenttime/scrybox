//! Native port of the deck META WRITE routes from
//! `backend/src/routes/decks.js`: `PUT /:id`, `DELETE /:id` and
//! `DELETE /:id/cards/:card_id`, `POST /` (create + decklist import),
//! `POST /:id/cards`, `POST /:id/register-collection`, `PUT /:id/checkout`
//! and `PUT /:id/return`. Mounted under the `decks_writes` name in
//! route group; everything else on /api/decks (combos, synergy, and the
//! POST /:id/cards Scryfall-hydration leg, which forwards the whole request
//! to Node) stays proxied. Reads delegate to `decks_reads` when
//! that group is owned (`route_entry`/`route_collection` in lib.rs).
//! GET list / detail / locations stay with `decks_reads`; combos/synergy
//! (external Spellbook client) stay proxied to Node untouched.
//!
//! Every status, body and message was written against the actual Node
//! source (routes/decks.js lines 522-570 and 677-727, db.js sqlite3
//! bindings, utils/cardIdentity.js) plus live byte-pinning against the
//! :3312 container — deliberate deviations are documented on the functions.

use axum::extract::Request;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::auth::{authenticate_async, bearer_token};
use crate::collection::{sqlite_value, truthy};
use crate::collection_writes::{
    alloc_lock, get_row_map, internal_error, is_json_ct, js_falsy, js_parse_int_v, js_to_string,
    json_error, json_response, json_to_sql_value, node_exact, parse_body, read_parts, rebuild,
    record_price, too_large, tr, validate_deck_addition, BodyOutcome, Tx, WriteError, BODY_NORMAL,
};
use crate::db::DbPool;
use crate::decks_reads::{js_number, js_trim, rows_map, sql_card_key};
use crate::AppState;
use serde_json::{json, Map, Value};

struct BoardCard {
    card_id: String,
    quantity: i32,
}

struct Boards {
    main: Vec<BoardCard>,
    sideboard: Vec<BoardCard>,
    maybeboard: Vec<BoardCard>,
    sideboard_enabled: bool,
    maybeboard_enabled: bool,
}

pub async fn handle_boards(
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
    let body = match parse_body(&parts.headers, &bytes) {
        BodyOutcome::TooLarge => return too_large(),
        BodyOutcome::Invalid => return json_error(StatusCode::BAD_REQUEST, "Invalid boards payload"),
        BodyOutcome::Parsed(body) => body,
    };
    let token = bearer_token(&parts.headers).map(ToOwned::to_owned);
    let user = match authenticate_async(&pool, token.as_deref(), false).await {
        Ok(user) => user,
        Err(res) => return node_exact(res).await,
    };
    let Some(boards) = parse_boards(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid boards payload");
    };
    for board in [&boards.main, &boards.sideboard, &boards.maybeboard] {
        let mut ids = HashSet::new();
        if board.iter().any(|card| {
            card.card_id.trim().is_empty() || card.quantity <= 0 || !ids.insert(&card.card_id)
        }) {
            return json_error(StatusCode::BAD_REQUEST, "Invalid or duplicate board card");
        }
    }
    let _guard = alloc_lock().lock().await;
    let Ok(conn) = pool.get_async().await else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to update boards");
    };
    match replace_boards(&conn, &id, user.id, &boards) {
        Ok(()) => {
            crate::stats::on_native_write(&st, user.id);
            json_response(StatusCode::OK, &json!({"message": "Boards updated successfully"}))
        }
        Err((status, msg)) => json_error(status, &msg),
    }
}

fn parse_boards(body: &Value) -> Option<Boards> {
    let obj = body.as_object()?;
    if obj.len() != 5 {
        return None;
    }
    let board = |name: &str| -> Option<Vec<BoardCard>> {
        obj.get(name)?.as_array()?.iter().map(|value| {
            let card = value.as_object()?;
            if card.len() != 2 {
                return None;
            }
            Some(BoardCard {
                card_id: card.get("card_id")?.as_str()?.to_owned(),
                quantity: i32::try_from(card.get("quantity")?.as_i64()?).ok()?,
            })
        }).collect()
    };
    Some(Boards {
        main: board("main")?,
        sideboard: board("sideboard")?,
        maybeboard: board("maybeboard")?,
        sideboard_enabled: obj.get("sideboard_enabled")?.as_bool()?,
        maybeboard_enabled: obj.get("maybeboard_enabled")?.as_bool()?,
    })
}

fn replace_boards(
    conn: &Connection,
    id: &str,
    user_id: i64,
    boards: &Boards,
) -> Result<(), (StatusCode, String)> {
    let mut tx = Tx::begin(conn).map_err(boards_failure)?;
    let deck: Option<(i64, String)> = conn.query_row(
        "SELECT COALESCE(checked_out, 0), COALESCE(source, 'manual') FROM decks WHERE id = ?1 AND user_id = ?2",
        rusqlite::params![id, user_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional().map_err(boards_failure)?;
    let Some((checked_out, source)) = deck else {
        return Err((StatusCode::NOT_FOUND, "Deck not found or unauthorized".into()));
    };
    if checked_out != 0 || source == "moxfield" {
        return Err((StatusCode::CONFLICT, "Built and Moxfield decks cannot be edited".into()));
    }
    for board in [&boards.main, &boards.sideboard, &boards.maybeboard] {
        for card in board {
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM card_cache WHERE id = ?1)",
                [&card.card_id], |r| r.get(0),
            ).map_err(boards_failure)?;
            if !exists {
                return Err((StatusCode::BAD_REQUEST, "Unknown card ID".into()));
            }
        }
    }
    validate_mainboard_changes(conn, id, user_id, &boards.main)?;
    // Keep existing mainboard rows in place so their non-quantity metadata survives.
    let existing: Vec<String> = {
        let mut stmt = conn.prepare("SELECT card_id FROM deck_cards WHERE deck_id = ?1").map_err(boards_failure)?;
        let rows = stmt.query_map([id], |r| r.get(0)).map_err(boards_failure)?;
        rows.collect::<Result<_, _>>().map_err(boards_failure)?
    };
    let keep: HashSet<&str> = boards.main.iter().map(|c| c.card_id.as_str()).collect();
    for card_id in existing {
        if !keep.contains(card_id.as_str()) {
            conn.execute("DELETE FROM deck_cards WHERE deck_id = ?1 AND card_id = ?2", rusqlite::params![id, card_id]).map_err(boards_failure)?;
        }
    }
    for card in &boards.main {
        conn.execute(
            "INSERT INTO deck_cards (deck_id, card_id, quantity) VALUES (?1, ?2, ?3)
             ON CONFLICT(deck_id, card_id) DO UPDATE SET quantity = excluded.quantity",
            rusqlite::params![id, card.card_id, card.quantity],
        ).map_err(boards_failure)?;
    }
    for (table, board) in [
        ("deck_sideboard_cards", &boards.sideboard),
        ("deck_maybe_cards", &boards.maybeboard),
    ] {
        conn.execute(&format!("DELETE FROM {table} WHERE deck_id = ?1"), [id]).map_err(boards_failure)?;
        for card in board {
            conn.execute(
                &format!("INSERT INTO {table} (deck_id, card_id, quantity) VALUES (?1, ?2, ?3)"),
                rusqlite::params![id, card.card_id, card.quantity],
            ).map_err(boards_failure)?;
        }
    }
    conn.execute(
        "UPDATE decks SET sideboard_enabled = ?1, maybeboard_enabled = ?2 WHERE id = ?3 AND user_id = ?4",
        rusqlite::params![boards.sideboard_enabled, boards.maybeboard_enabled, id, user_id],
    ).map_err(boards_failure)?;
    tx.commit().map_err(boards_failure)?;
    Ok(())
}

fn boards_failure<E: std::fmt::Debug>(err: E) -> (StatusCode, String) {
    tracing::error!(error = ?err, "deck boards update failed");
    (StatusCode::INTERNAL_SERVER_ERROR, "Failed to update boards".into())
}

fn validate_mainboard_changes(
    conn: &Connection,
    deck_id: &str,
    user_id: i64,
    main: &[BoardCard],
) -> Result<(), (StatusCode, String)> {
    let mut desired: HashMap<String, (&str, i64)> = HashMap::new();
    for card in main {
        let key: String = conn.query_row(
            "SELECT LOWER(TRIM(COALESCE(name, ''))) FROM card_cache WHERE id = ?1",
            [&card.card_id],
            |r| r.get(0),
        ).map_err(boards_failure)?;
        let entry = desired.entry(key).or_insert((&card.card_id, 0));
        entry.1 += i64::from(card.quantity);
    }
    let mut current = HashMap::<String, f64>::new();
    {
        let mut stmt = conn.prepare(
            "SELECT LOWER(TRIM(COALESCE(cc.name, ''))), SUM(dc.quantity)
             FROM deck_cards dc JOIN card_cache cc ON cc.id = dc.card_id
             WHERE dc.deck_id = ?1 GROUP BY LOWER(TRIM(COALESCE(cc.name, '')))",
        ).map_err(boards_failure)?;
        let rows = stmt.query_map([deck_id], |r| Ok((r.get(0)?, r.get(1)?))).map_err(boards_failure)?;
        for row in rows {
            let (key, quantity) = row.map_err(boards_failure)?;
            current.insert(key, quantity);
        }
    }
    for (key, (card_id, quantity)) in desired {
        if (quantity as f64) <= current.get(&key).copied().unwrap_or(0.0) {
            continue;
        }
        match validate_deck_addition(conn, user_id, &Value::String(card_id.to_string()), quantity as f64)
            .map_err(boards_failure)? {
            Ok(()) => {}
            Err(message) => return Err((StatusCode::BAD_REQUEST, message)),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Binding semantics — verified live against Node :3312 (PUT /api/decks/931001
// with each JSON shape; stored value read back from the DB copy):
//   true -> '1' (node-sqlite3 binds bool as INTEGER 1/0, TEXT affinity renders it)
//   42   -> '42'        1e400 -> 'Inf'   (REAL affinity rendering)
//   {}   -> '[object Object]'   [1,2] and [] -> '[object Object]'
// (the sqlite3 driver's generic-value path, not JS String(): String([1,2])
// would be '1,2', which the live probe disproved).
// ---------------------------------------------------------------------------

fn js_bind(v: &Value) -> SqlValue {
    match v {
        Value::Null => SqlValue::Null,
        Value::Bool(b) => SqlValue::Integer(i64::from(*b)),
        Value::Number(n) => match n.as_i64() {
            Some(i) => SqlValue::Integer(i),
            None => SqlValue::Real(n.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(s) => SqlValue::Text(s.clone()),
        _ => SqlValue::Text("[object Object]".to_string()),
    }
}

/// JS `description || ''` over a body value.
fn desc_or_empty(v: Option<&Value>) -> SqlValue {
    match v {
        Some(x) if !js_falsy(Some(x)) => js_bind(x),
        _ => SqlValue::Text(String::new()),
    }
}

fn get_col(
    conn: &Connection,
    sql: &str,
    params: &[SqlValue],
    idx: usize,
) -> Result<Option<Value>, rusqlite::Error> {
    let mut stmt = conn.prepare_cached(sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(params.iter()))?;
    match rows.next()? {
        None => Ok(None),
        Some(row) => Ok(Some(sqlite_value(row, idx)?)),
    }
}

// ---------------------------------------------------------------------------
// PUT /api/decks/:id — routes/decks.js:522.
// ---------------------------------------------------------------------------

/// Optional Edit Deck fields for `PUT /:id`, each NULL unless valid:
/// `format`/`category` are non-blank strings, `accent_color` is a `#` hex
/// colour (it lands in inline CSS), `target_size` is an integer in 1..=300.
fn profile_binds(body: &Value) -> (SqlValue, SqlValue, SqlValue, SqlValue) {
    let text = |key: &str| match body.get(key).and_then(Value::as_str).map(str::trim) {
        Some(s) if !s.is_empty() => SqlValue::Text(s.to_string()),
        _ => SqlValue::Null,
    };
    let accent = match body.get("accent_color").and_then(Value::as_str) {
        Some(s) if is_hex_color(s) => SqlValue::Text(s.to_string()),
        _ => SqlValue::Null,
    };
    let size = match js_parse_int_v(body.get("target_size")) {
        Some(n) if (1..=300).contains(&n) => SqlValue::Integer(n),
        _ => SqlValue::Null,
    };
    (text("format"), text("category"), accent, size)
}

fn is_hex_color(s: &str) -> bool {
    let hex = s.strip_prefix('#').unwrap_or("");
    matches!(hex.len(), 3 | 4 | 6 | 8) && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

async fn put_deck(pool: &Arc<DbPool>, id: &str, user_id: i64, body: &Value) -> Response {
    // `const { name, description } = req.body` then `if (!name)`. parse_body
    // has already reduced non-object JSON to {} (arrays) or 500 (primitives),
    // matching Node's strict-mode + error-handler answers (live-verified).
    let name = body.get("name");
    if js_falsy(name) {
        return json_error(StatusCode::BAD_REQUEST, "Deck name is required");
    }
    // js_falsy(None) is true — the 400 above already ran; let-else drops the
    // checked-then-unwrapped bind below (errors-maint L1).
    let Some(name_v) = name else {
        return json_error(StatusCode::BAD_REQUEST, "Deck name is required");
    };
    // The profile fields are optional: a missing, blank or invalid value binds
    // NULL and `COALESCE(?, column)` keeps the stored value, so name-only
    // callers keep working and a bad value never overwrites a good one.
    let (format, category, accent_color, target_size) = profile_binds(body);
    let Ok(conn) = pool.get_async().await else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to update deck");
    };
    let changes = conn.execute(
        "UPDATE decks SET
           name = ?1,
           description = ?2,
           format = COALESCE(?3, format),
           category = COALESCE(?4, category),
           accent_color = COALESCE(?5, accent_color),
           target_size = COALESCE(?6, target_size)
         WHERE id = ?7 AND user_id = ?8",
        rusqlite::params_from_iter(
            [
                js_bind(name_v),
                desc_or_empty(body.get("description")),
                format,
                category,
                accent_color,
                target_size,
                SqlValue::Text(id.to_string()),
                SqlValue::Integer(user_id),
            ]
            .iter(),
        ),
    );
    match changes {
        Ok(0) => json_error(StatusCode::NOT_FOUND, "Deck not found or unauthorized"),
        Ok(_) => json_response(
            StatusCode::OK,
            &json!({ "message": "Deck updated successfully" }),
        ),
        Err(e) => {
            tracing::error!(error = ?e, "deck put failed");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to update deck")
        }
    }
}

// ---------------------------------------------------------------------------
// DELETE /api/decks/:id — routes/decks.js:548. Node wraps the whole flow in
// withAllocationLock + withDedicatedTransaction (BEGIN IMMEDIATE); the
// in-process lock serialises same-process writers, BEGIN IMMEDIATE
// serialises against Node's own writes on the shared WAL file. The DB
// triggers on decks/deck_cards bump deck_list_revision, so Node's deck-list
// cache invalidates without any HTTP-side hook.
// ---------------------------------------------------------------------------

async fn delete_deck(pool: &Arc<DbPool>, id: &str, user_id: i64) -> Response {
    const FAILED: &str = "Failed to delete deck";
    let fail = || json_error(StatusCode::INTERNAL_SERVER_ERROR, FAILED);
    let _guard = alloc_lock().lock().await;
    let Ok(conn) = pool.get_async().await else {
        return fail();
    };
    if conn.execute_batch("BEGIN IMMEDIATE").is_err() {
        return fail();
    }
    let idp = SqlValue::Text(id.to_string());
    let uid = SqlValue::Integer(user_id);
    let outcome = delete_deck_tx(&conn, &idp, &uid);
    let rollback = || {
        // The rollback error itself is ignored, like Node's
        // `res.rollback(err => res.status(500)...)` which drops it too;
        // logged for ops instead of discarded.
        if let Err(e) = conn.execute_batch("ROLLBACK") {
            tracing::debug!("decks delete: rollback after failed tx: {e:?}");
        }
    };
    // Every guarded early return (404/409/500) still rolls the tx back,
    // exactly like Node's withDedicatedTransaction catch.
    if let Err(res) = outcome {
        rollback();
        return *res;
    }
    if conn.execute_batch("COMMIT").is_err() {
        rollback();
        return fail();
    }
    json_response(
        StatusCode::OK,
        &json!({ "message": "Deck deleted successfully" }),
    )
}

/// The delete transaction body: guard the deck row (404/409), clear the card
/// and maybe-card rows, then remove the deck itself. DB errors propagate so
/// the caller can ROLLBACK and 500. The `Response` is boxed to keep the
/// `Result` word small (clippy `result_large_err`).
fn delete_deck_tx(conn: &Connection, idp: &SqlValue, uid: &SqlValue) -> Result<(), Box<Response>> {
    const FAILED: &str = "Failed to delete deck";
    let fail = || Box::new(json_error(StatusCode::INTERNAL_SERVER_ERROR, FAILED));
    let Ok(deck) = get_col(
        conn,
        "SELECT id, checked_out FROM decks WHERE id = ?1 AND user_id = ?2",
        &[idp.clone(), uid.clone()],
        1,
    ) else {
        return Err(fail());
    };
    let Some(deck) = deck else {
        return Err(Box::new(json_error(
            StatusCode::NOT_FOUND,
            "Deck not found or unauthorized",
        )));
    };
    if truthy(&deck) {
        return Err(Box::new(json_error(
            StatusCode::CONFLICT,
            "Check this deck in before changing its cards.",
        )));
    }
    for sql in [
        "DELETE FROM deck_cards WHERE deck_id = ?1",
        "DELETE FROM deck_maybe_cards WHERE deck_id = ?1",
        "DELETE FROM deck_sideboard_cards WHERE deck_id = ?1",
    ] {
        if conn
            .execute(sql, rusqlite::params_from_iter([idp.clone()].iter()))
            .is_err()
        {
            return Err(fail());
        }
    }
    let deleted = conn.execute(
        "DELETE FROM decks WHERE id = ?1 AND user_id = ?2",
        rusqlite::params_from_iter([idp.clone(), uid.clone()].iter()),
    );
    // Node throws 'Deck disappeared during deletion' (-> catch -> 500) unless
    // exactly one row went away.
    if !matches!(deleted, Ok(1)) {
        return Err(fail());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// DELETE /api/decks/:id/cards/:card_id — routes/decks.js:677. No allocation
// lock and no transaction in Node (plain db.get + db.run autocommit). The
// guarded DELETE removes every printing of the same logical card (cardIdentity
// sqlCardKey) but only while the deck is checked-in.
// ---------------------------------------------------------------------------

async fn delete_deck_card(pool: &Arc<DbPool>, id: &str, card_id: &str, user_id: i64) -> Response {
    const FAILED: &str = "Failed to remove card from deck";
    const REMOVED: &str = "Card removed from deck successfully";
    let Ok(conn) = pool.get_async().await else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, FAILED);
    };
    let idp = SqlValue::Text(id.to_string());
    let uid = SqlValue::Integer(user_id);
    let cid = SqlValue::Text(card_id.to_string());
    let Ok(deck) = get_col(
        &conn,
        "SELECT id, checked_out FROM decks WHERE id = ?1 AND user_id = ?2",
        &[idp.clone(), uid.clone()],
        1,
    ) else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, FAILED);
    };
    let Some(deck) = deck else {
        return json_error(StatusCode::NOT_FOUND, "Deck not found or unauthorized");
    };
    if truthy(&deck) {
        return json_error(
            StatusCode::CONFLICT,
            "Check this deck in before changing its cards.",
        );
    }
    match guarded_card_removal(&conn, idp.clone(), uid.clone(), cid) {
        Ok(0) => {
            // Node's checked-out race re-check: only when a deck still exists
            // and is checked out does the 0-change DELETE become a 409.
            if deck_still_checked_out(&conn, &idp, &uid) {
                return json_error(
                    StatusCode::CONFLICT,
                    "The deck was checked out before the card could be removed.",
                );
            }
            json_response(StatusCode::OK, &json!({ "message": REMOVED }))
        }
        Ok(_) => json_response(StatusCode::OK, &json!({ "message": REMOVED })),
        Err(e) => {
            tracing::error!(error = ?e, "deck card delete failed");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, FAILED)
        }
    }
}

/// The guarded DELETE: removes every printing of the same logical card
/// (cardIdentity sqlCardKey) but only while the deck is checked in; returns
/// the affected row count (0 = guarded away or nothing matched).
fn guarded_card_removal(
    conn: &Connection,
    idp: SqlValue,
    uid: SqlValue,
    cid: SqlValue,
) -> Result<usize, rusqlite::Error> {
    conn.execute(
        "DELETE FROM deck_cards
         WHERE deck_id = ?1
           AND EXISTS (
             SELECT 1 FROM decks guarded_deck
             WHERE guarded_deck.id = deck_cards.deck_id
               AND guarded_deck.user_id = ?2
               AND guarded_deck.checked_out = 0
           )
           AND (
             card_id = ?3
             OR card_id IN (
               SELECT existing_cc.id
               FROM card_cache existing_cc
               JOIN card_cache target_cc ON target_cc.id = ?3
               WHERE LOWER(TRIM(COALESCE(existing_cc.name, ''))) = LOWER(TRIM(COALESCE(target_cc.name, '')))
             )
           )",
        rusqlite::params_from_iter([idp, uid, cid].iter()),
    )
}

/// Post-0-change re-check behind the guarded DELETE's race window.
fn deck_still_checked_out(conn: &Connection, idp: &SqlValue, uid: &SqlValue) -> bool {
    matches!(
        get_col(
            conn,
            "SELECT checked_out FROM decks WHERE id = ?1 AND user_id = ?2",
            &[idp.clone(), uid.clone()],
            0,
        ),
        Ok(Some(v)) if truthy(&v)
    )
}

// ---------------------------------------------------------------------------
// Router entries — methods/shapes the port does not own proxy untouched, so
// /api/decks/5/combos etc. never 405 through this router.
// ---------------------------------------------------------------------------

pub async fn handle_entry(
    Path(id): Path<String>,
    State(st): State<AppState>,
    req: Request,
) -> Response {
    let method = req.method().clone();
    if method != Method::PUT && method != Method::DELETE {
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

    // express.json runs globally ahead of the auth gate: parse failures
    // outrank auth errors (live-verified: bad JSON with no token -> 500).
    let body = match parse_body(headers, &bytes) {
        BodyOutcome::TooLarge => return too_large(),
        BodyOutcome::Invalid => return internal_error(),
        BodyOutcome::Parsed(b) => b,
    };

    let token = bearer_token(&parts.headers).map(str::to_string);
    let user = match authenticate_async(&pool, token.as_deref(), false).await {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    // statsCache.invalidateOnWrite twin: Node bumps the user's stats gen
    // after auth, before the handler body (REVIEW-writes L1).
    crate::stats::on_native_write(&st, user.id);

    if method == Method::PUT {
        put_deck(&pool, &id, user.id, &body).await
    } else {
        delete_deck(&pool, &id, user.id).await
    }
}

pub async fn handle_card(
    Path((id, card_id)): Path<(String, String)>,
    State(st): State<AppState>,
    req: Request,
) -> Response {
    if req.method() != Method::DELETE {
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

    // The route ignores the parsed body; parsing only mirrors error order.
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

    delete_deck_card(&pool, &id, &card_id, user.id).await
}

// ---------------------------------------------------------------------------
// POST /api/decks — routes/decks.js:159 (create + optional decklist import)
// ---------------------------------------------------------------------------

/// `/api/decks` dispatcher used when BOTH `decks_reads` and `decks_writes`
/// are on (one axum route per path): GET -> `decks_reads` list, POST ->
/// create, anything else -> Node (never 405; Express falls through to its
/// JSON 404).
pub async fn route_collection(State(st): State<AppState>, req: Request) -> Response {
    let req = crate::decks_reads::head_as_get(&st, req);
    if req.method() == Method::GET && st.owns("decks_reads") {
        crate::decks_reads::handle_list(State(st), req).await
    } else if req.method() == Method::POST && st.owns("decks_writes") {
        handle_create(State(st), req).await
    } else {
        crate::proxy(State(st), req).await
    }
}

/// POST /api/decks. express.json runs before the auth gate, so a malformed
/// body outranks 401 (parse -> auth, same twin as `handle_entry`).
pub async fn handle_create(State(st): State<AppState>, req: Request) -> Response {
    if !st.owns("decks_writes") || req.method() != Method::POST {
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
    let body = match parse_body(headers, &bytes) {
        BodyOutcome::TooLarge => return too_large(),
        BodyOutcome::Invalid => return internal_error(),
        BodyOutcome::Parsed(b) => b,
    };
    let token = bearer_token(&parts.headers).map(str::to_string);
    let user = match authenticate_async(&pool, token.as_deref(), false).await {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    // statsCache.invalidateOnWrite twin: Node bumps the user's stats gen
    // after auth, before the handler body (REVIEW-writes L1).
    crate::stats::on_native_write(&st, user.id);
    create_deck(&pool, user.id, &body).await
}

async fn create_deck(pool: &Arc<DbPool>, user_id: i64, body: &Value) -> Response {
    const FAILED: &str = "Failed to create deck";
    let fail = |e: &dyn std::fmt::Debug| deck_write_fail("create", FAILED, e);
    let name = body.get("name");
    if js_falsy(name) {
        return json_error(StatusCode::BAD_REQUEST, "Deck name is required");
    }
    // js_falsy(None) is true — the 400 above already ran; let-else drops the
    // checked-then-unwrapped bind below (errors-maint L1).
    let Some(name_v) = name else {
        return json_error(StatusCode::BAD_REQUEST, "Deck name is required");
    };
    let conn = match pool.get_async().await {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };
    // Destructuring defaults apply only to `undefined` (missing key); a
    // present-but-null value binds NULL through the driver.
    let field = |key: &str, default: &str| -> SqlValue {
        match body.get(key) {
            None => SqlValue::Text(default.to_string()),
            Some(v) => js_bind(v),
        }
    };
    // const targetSizeNum = parseInt(target_size, 10) || 60;
    let target_size = match js_parse_int_v(body.get("target_size")) {
        Some(q) if q != 0 => q,
        _ => 60,
    };
    if let Err(e) = conn.execute(
        "INSERT INTO decks (name, description, format, category, accent_color, target_size, user_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            js_bind(name_v),
            field("description", ""),
            field("format", "Standard"),
            field("category", "Competitive"),
            field("accent_color", "#eab308"),
            target_size,
            user_id,
        ],
    ) {
        return fail(&e);
    }
    let new_deck_id = conn.last_insert_rowid();

    // if (decklist_text && typeof decklist_text === 'string') — empty and
    // non-string values skip the import entirely.
    if let Some(Value::String(text)) = body.get("decklist_text") {
        if !text.is_empty() {
            if let Err(e) = import_decklist(&conn, new_deck_id, text) {
                return fail(&e);
            }
        }
    }
    json_response(
        StatusCode::CREATED,
        &json!({ "message": "Deck created successfully", "id": new_deck_id }),
    )
}

/// The `decklist_text` import: one autocommitted upsert per matched line.
/// Node autocommits every line, so a mid-import failure 500s with the deck
/// (and earlier lines) already written — no rollback, matching the Node
/// driver's half-applied state.
fn import_decklist(conn: &Connection, new_deck_id: i64, text: &str) -> Result<(), WriteError> {
    let mut table = "deck_cards";
    for line in text.split('\n') {
        let trimmed = js_trim(line);
        if trimmed.is_empty() {
            continue;
        }
        let header = trimmed.trim_end_matches(':').trim().to_ascii_lowercase();
        match header.as_str() {
            "deck" | "main" | "mainboard" | "main deck" => {
                table = "deck_cards";
                continue;
            }
            "sideboard" => {
                table = "deck_sideboard_cards";
                conn.execute("UPDATE decks SET sideboard_enabled = 1 WHERE id = ?1", [new_deck_id])?;
                continue;
            }
            "maybeboard" => {
                table = "deck_maybe_cards";
                conn.execute("UPDATE decks SET maybeboard_enabled = 1 WHERE id = ?1", [new_deck_id])?;
                continue;
            }
            _ => {}
        }
        let Some((qty, name_part)) = decklist_line_match(trimmed) else {
            continue;
        };
        let card_name = js_trim(&name_part);
        let card = get_row_map(
            conn,
            "SELECT id FROM card_cache WHERE LOWER(name) = LOWER(?1) LIMIT 1",
            &[SqlValue::Text(card_name.to_string())],
        )?;
        if let Some(row) = card {
            let card_id = row.get("id").cloned().unwrap_or(Value::Null);
            conn.execute(
                &format!("INSERT INTO {table} (deck_id, card_id, quantity) VALUES (?1, ?2, ?3) ON CONFLICT(deck_id, card_id) DO UPDATE SET quantity = quantity + EXCLUDED.quantity"),
                rusqlite::params![new_deck_id, json_to_sql_value(&card_id), qty],
            )?;
        }
    }
    Ok(())
}

/// `/^(\d+)x?\s+(.+)$/i` over the JS-trimmed line. JS `\s` is the exact
/// `js_trim` set; `.` excludes \n\r\u2028\u2029 and `$` anchors at the end of
/// input, so a line-terminator anywhere in the tail kills the match. The
/// greedy digit run and `x?` never backtrack to a successful alternative
/// (a shortened run leaves a digit before \s+; refusing an available x
/// leaves that x before \s+), so a single deterministic scan is exact.
fn decklist_line_match(line: &str) -> Option<(SqlValue, String)> {
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0usize;
    while i < chars.len() && chars[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 {
        return None;
    }
    let digits: String = chars[..i].iter().collect();
    let mut p = i;
    if matches!(chars.get(p), Some('x' | 'X')) {
        p += 1;
    }
    let ws_start = p;
    while p < chars.len() && js_regex_ws(chars[p]) {
        p += 1;
    }
    if p == ws_start {
        return None;
    }
    let rest: Vec<char> = chars[p..].to_vec();
    if rest.is_empty()
        || rest
            .iter()
            .any(|c| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
    {
        return None;
    }
    let qty = digits.parse::<i64>().map_or_else(
        |_| SqlValue::Real(digits.parse::<f64>().unwrap_or(f64::INFINITY)),
        SqlValue::Integer,
    );
    Some((qty, rest.into_iter().collect()))
}

/// JS regex `\s` class (identical set to `decks_reads::js_trim`).
fn js_regex_ws(c: char) -> bool {
    matches!(
        c,
        ' ' | '\t'
            | '\u{000b}'
            | '\u{000c}'
            | '\r'
            | '\n'
            | '\u{00a0}'
            | '\u{feff}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
    )
}

// ---------------------------------------------------------------------------
// POST /api/decks/:id/cards — routes/decks.js:571
// ---------------------------------------------------------------------------

enum AddCard {
    Response(Response),
    /// `card_cache` miss: Node would run `cardApi.getCardById` -> Scryfall
    /// (lane B's territory), so the untouched request goes to Node, exactly
    /// like the `collection_adds` Forward policy.
    Forward,
}

/// Whether the `card_id` handed to `add_card` has already been hydrated from
/// Scryfall. Node's `add_card(req, res, { fetched })` option twin: on the
/// normal route a `card_cache` miss forwards to Node (which fetches the
/// card); after `add_card`'s own decklist-import fetch a still-missing id
/// takes the plain-400 path instead.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CardHydration {
    /// Route entry: a `card_cache` miss forwards to Node.
    Lookup,
    /// Scryfall hydration already attempted for this id: miss is a 400.
    Fetched,
}

pub async fn handle_add_card(
    Path(id): Path<String>,
    State(st): State<AppState>,
    req: Request,
) -> Response {
    if !st.owns("decks_writes") || req.method() != Method::POST {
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
    let body = match parse_body(headers, &bytes) {
        BodyOutcome::TooLarge => return too_large(),
        BodyOutcome::Invalid => return internal_error(),
        BodyOutcome::Parsed(b) => b,
    };
    let token = bearer_token(&parts.headers).map(str::to_string);
    let user = match authenticate_async(&pool, token.as_deref(), false).await {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    // statsCache.invalidateOnWrite twin: Node bumps the user's stats gen
    // after auth, before the handler body (REVIEW-writes L1).
    crate::stats::on_native_write(&st, user.id);
    match add_card(&pool, &id, user.id, &body, CardHydration::Lookup).await {
        AddCard::Response(res) => res,
        AddCard::Forward if !crate::lists_body_writes::standalone(&st) => {
            crate::proxy(State(st), rebuild(parts, &bytes)).await
        }
        // Node-free: getCardById fetch leg natively; null -> route 404.
        AddCard::Forward => {
            let cid = js_to_string(body.get("card_id"));
            if !crate::lists_body_writes::standalone_fetch(&st, &cid).await {
                return crate::lists_body_writes::not_on_provider(&cid);
            }
            match add_card(&pool, &id, user.id, &body, CardHydration::Fetched).await {
                AddCard::Response(res) => res,
                AddCard::Forward => crate::lists_body_writes::not_on_provider(&cid),
            }
        }
    }
}

async fn add_card(
    pool: &Arc<DbPool>,
    id: &str,
    user_id: i64,
    body: &Value,
    hydration: CardHydration,
) -> AddCard {
    const FAILED: &str = "Failed to add card to deck";
    let fail = |e: &dyn std::fmt::Debug| deck_write_fail("add-card", FAILED, e);
    let card_id_v = body.get("card_id");
    if js_falsy(card_id_v) {
        return AddCard::Response(json_error(StatusCode::BAD_REQUEST, "card_id is required"));
    }
    // js_falsy(None) is true — the 400 above already ran; let-else drops the
    // two checked-then-unwrapped binds below (errors-maint L1).
    let Some(card_id) = card_id_v else {
        return AddCard::Response(json_error(StatusCode::BAD_REQUEST, "card_id is required"));
    };
    let conn = match pool.get_async().await {
        Ok(c) => c,
        Err(e) => return AddCard::Response(fail(&e)),
    };
    if let Err(res) = ensure_deck_writable(&conn, id, user_id) {
        return AddCard::Response(*res);
    }
    let card_probe = js_bind(card_id);
    let resolved = match resolve_added_card(&ResolveAddedCard {
        conn: &conn,
        card_probe: &card_probe,
        card_id_v,
        card_id,
        deck_id: id,
        hydration,
    }) {
        Ok(resolved) => resolved,
        Err(add) => return *add,
    };
    let ResolvedAddedCard {
        effective,
        collapsed,
    } = resolved;
    // const { card_id, quantity = 1 } = req.body — destructuring default.
    let quantity = body.get("quantity").cloned().unwrap_or(Value::from(1));
    let parsed_quantity = match gate_added_quantity(&conn, user_id, &effective, &quantity) {
        Ok(q) => q,
        Err(res) => return AddCard::Response(*res),
    };
    let eff_sql = json_to_sql_value(&effective);
    let quantity_request = CardQuantityRequest {
        conn: &conn,
        mode: if collapsed {
            CardQuantityWrite::CollapseIntoEquivalent
        } else {
            CardQuantityWrite::GuardedInsert
        },
        eff_sql: &eff_sql,
        parsed_quantity,
        deck_id: id,
        user_id,
    };
    if let Err(res) = write_card_quantity(&quantity_request) {
        return AddCard::Response(*res);
    }
    // Unlike register-collection this throw is NOT swallowed — Node's
    // outer catch turns it into the plain 500.
    if let Err(e) = record_added_card_price(&conn, &eff_sql) {
        return AddCard::Response(fail(&e));
    }
    AddCard::Response(json_response(
        StatusCode::OK,
        &json!({ "message": "Card added/updated in deck successfully" }),
    ))
}

/// The quantity parse + `validateDeckAddition` gate with its route responses
/// attached: 400 with the rejection message, plain 500 on SQL error (log line
/// and body identical to the inline code). Returns the parsed quantity that
/// `apply_card_quantity` binds. The `Response` is boxed to keep the `Result`
/// word small (clippy `result_large_err`).
fn gate_added_quantity(
    conn: &Connection,
    user_id: i64,
    effective: &Value,
    quantity: &Value,
) -> Result<i64, Box<Response>> {
    match validate_added_quantity(conn, user_id, effective, quantity) {
        Ok(AddedQuantity::Ok) => {}
        Ok(AddedQuantity::Invalid(msg)) => {
            return Err(Box::new(json_error(StatusCode::BAD_REQUEST, &msg)));
        }
        Err(e) => {
            return Err(Box::new(deck_write_fail(
                "add-card",
                "Failed to add card to deck",
                &e,
            )))
        }
    }
    Ok(js_parse_int_v(Some(quantity)).unwrap_or(1))
}

/// Shared 500-with-log fold for the deck write routes: logs the driver error
/// under `decks {context}` and answers the plain 500 `body` — the exact log
/// text and bodies the per-route `fail` closures produced.
fn deck_write_fail(context: &str, body: &str, e: &dyn std::fmt::Debug) -> Response {
    tracing::error!("decks {context}: {e:?}");
    json_error(StatusCode::INTERNAL_SERVER_ERROR, body)
}

/// The guarded quantity write with its route responses attached: 409 with
/// the collapse/add-specific message on a lost checkout race, plain 500 on
/// SQL error (log line and body identical to the inline code). The
/// `Response` is boxed to keep the `Result` word small (clippy
/// `result_large_err`).
fn write_card_quantity(req: &CardQuantityRequest<'_>) -> Result<(), Box<Response>> {
    let collapsed = matches!(req.mode, CardQuantityWrite::CollapseIntoEquivalent);
    match apply_card_quantity(req) {
        Ok(CardQuantityApplied::Applied) => Ok(()),
        Ok(CardQuantityApplied::CheckedOut) => {
            let message = if collapsed {
                "The deck was checked out before the card update could be saved."
            } else {
                "The deck was checked out before the card could be added."
            };
            Err(Box::new(json_error(StatusCode::CONFLICT, message)))
        }
        Err(e) => {
            tracing::error!("decks add-card: {e:?}");
            Err(Box::new(json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to add card to deck",
            )))
        }
    }
}

/// Outcome of the quantity parse + validateDeckAddition gate.
enum AddedQuantity {
    /// Validation passed.
    Ok,
    /// validateDeckAddition rejected the quantity — route 400 with `msg`.
    Invalid(String),
}

/// `const { quantity = 1 }` parse followed by validateDeckAddition over the
/// same raw value: a NaN/negative input must flow through its 'Invalid
/// quantity' branch (ordering preserved).
fn validate_added_quantity(
    conn: &Connection,
    user_id: i64,
    effective: &Value,
    quantity: &Value,
) -> Result<AddedQuantity, WriteError> {
    let qty_opt = js_parse_int_v(Some(quantity));
    let new_qty = qty_opt.map_or(f64::NAN, |q| q as f64);
    match validate_deck_addition(conn, user_id, effective, new_qty) {
        Ok(Ok(())) => Ok(AddedQuantity::Ok),
        Ok(Err(msg)) => Ok(AddedQuantity::Invalid(msg)),
        Err(e) => Err(e),
    }
}

/// Outcome of the ownership/checkout guard read for a deck write route.
enum DeckLoad {
    /// Row exists, is owned, and is checked in.
    Writable,
    /// No row for (id, `user_id`) — route 404.
    NotFound,
    /// `checked_out` truthy — route 409.
    CheckedOut,
}

/// The decks guard read shared by write routes: one row, user-scoped, with
/// the checkout flag already classified.
fn load_deck_for_write(conn: &Connection, id: &str, user_id: i64) -> Result<DeckLoad, WriteError> {
    let deck = get_row_map(
        conn,
        "SELECT id, checked_out FROM decks WHERE id = ?1 AND user_id = ?2",
        &[SqlValue::Text(id.to_string()), SqlValue::Integer(user_id)],
    )?;
    let Some(deck) = deck else {
        return Ok(DeckLoad::NotFound);
    };
    if tr(deck.get("checked_out")) {
        return Ok(DeckLoad::CheckedOut);
    }
    Ok(DeckLoad::Writable)
}

/// `add_card`'s deck guard as a ready-made route response: Ok(()) when the
/// deck exists, is owned, and is checked in; otherwise the 404/409/500 the
/// inline code produced (the 500 keeps the same log line and body). The
/// `Response` is boxed to keep the `Result` word small (clippy
/// `result_large_err`).
fn ensure_deck_writable(conn: &Connection, id: &str, user_id: i64) -> Result<(), Box<Response>> {
    match load_deck_for_write(conn, id, user_id) {
        Ok(DeckLoad::Writable) => Ok(()),
        Ok(DeckLoad::NotFound) => Err(Box::new(json_error(
            StatusCode::NOT_FOUND,
            "Deck not found or unauthorized",
        ))),
        Ok(DeckLoad::CheckedOut) => Err(Box::new(json_error(
            StatusCode::CONFLICT,
            "Check this deck in before changing its cards.",
        ))),
        Err(e) => Err(Box::new(deck_write_fail(
            "add-card",
            "Failed to add card to deck",
            &e,
        ))),
    }
}

/// Outcome of the `card_cache` probe + equivalent-printing resolution that
/// `add_card` performs before validating the quantity.
struct ResolvedAddedCard {
    /// The equivalent deck row's `card_id` when one exists, else the raw body
    /// `card_id` (Node binds the raw value in the else branch — driver
    /// coercion happens at bind time via `json_to_sql_value`).
    effective: Value,
    /// True when an equivalent-printing row was found (the collapse path).
    collapsed: bool,
}

/// Parameters for `resolve_added_card` (SB010: one struct, not a positional
/// list).
struct ResolveAddedCard<'a> {
    conn: &'a Connection,
    card_probe: &'a SqlValue,
    /// Raw body value, for the `getCardById` `TypeError` / String check.
    card_id_v: Option<&'a Value>,
    /// Raw body `card_id`, bound when no equivalent row exists.
    card_id: &'a Value,
    deck_id: &'a str,
    hydration: CardHydration,
}

/// `card_cache` existence probe (with the Node `getCardById` hydration
/// fallbacks), then the equivalent-printing lookup. Error paths mirror
/// `add_card`'s `fail` closure so the 500 body and log line are unchanged;
/// a `card_cache` miss on the `CardHydration::Lookup` entry returns
/// `AddCard::Forward` (`TypeError` 500 for non-string ids) exactly like the
/// inline code did. The `AddCard` is boxed to keep the `Result` word small
/// (clippy `result_large_err`).
fn resolve_added_card(args: &ResolveAddedCard<'_>) -> Result<ResolvedAddedCard, Box<AddCard>> {
    let ResolveAddedCard {
        conn,
        card_probe,
        card_id_v,
        card_id,
        deck_id,
        hydration,
    } = *args;
    let fail = |e: &dyn std::fmt::Debug| -> Box<AddCard> {
        Box::new(AddCard::Response(deck_write_fail(
            "add-card",
            "Failed to add card to deck",
            e,
        )))
    };
    let cached = match get_row_map(
        conn,
        "SELECT id FROM card_cache WHERE id = ?1",
        std::slice::from_ref(card_probe),
    ) {
        Ok(c) => c,
        Err(e) => return Err(fail(&e)),
    };
    if cached.is_none() && hydration == CardHydration::Lookup {
        if !matches!(card_id_v, Some(Value::String(_))) {
            // Node reaches cardApi.getCardById, whose `cardId.startsWith`
            // throws TypeError on a non-string -> the route's generic 500.
            return Err(fail(&"card_id hydration TypeError (non-string)"));
        }
        return Err(Box::new(AddCard::Forward));
    }
    let equivalent = match equivalent_deck_card(conn, card_probe, deck_id) {
        Ok(r) => r,
        Err(e) => return Err(fail(&e)),
    };
    let effective = equivalent
        .as_ref()
        .and_then(|r| r.get("card_id").cloned())
        .unwrap_or_else(|| card_id.clone());
    Ok(ResolvedAddedCard {
        effective,
        collapsed: equivalent.is_some(),
    })
}

/// The deck row whose cached name key equals the target card's — Node's
/// "collapse alt printings into one representative" lookup, preferring the
/// target row itself (ORDER BY `card_id` = target DESC).
fn equivalent_deck_card(
    conn: &Connection,
    card_probe: &SqlValue,
    deck_id: &str,
) -> Result<Option<Map<String, Value>>, WriteError> {
    let ek = sql_card_key("existing_cc");
    let tk = sql_card_key("target_cc");
    get_row_map(
        conn,
        &format!(
            "SELECT dc.card_id
             FROM deck_cards dc
             JOIN card_cache existing_cc ON existing_cc.id = dc.card_id
             JOIN card_cache target_cc ON target_cc.id = ?1
             WHERE dc.deck_id = ?2
               AND {ek} = {tk}
             ORDER BY (dc.card_id = ?3) DESC, dc.card_id
             LIMIT 1"
        ),
        &[
            card_probe.clone(),
            SqlValue::Text(deck_id.to_string()),
            card_probe.clone(),
        ],
    )
}

/// Outcome of the guarded quantity write.
enum CardQuantityApplied {
    Applied,
    /// A competing checkout won between the guard read and the write.
    CheckedOut,
}

/// Which guarded write shape `apply_card_quantity` performs — enum over the
/// old `collapsed: bool` (SB011).
enum CardQuantityWrite {
    /// An equivalent-printing row was found: CASE-zero the other rows into
    /// one representative, then delete the zeros.
    CollapseIntoEquivalent,
    /// No equivalent row: guarded INSERT of the (deck, card, quantity) row.
    GuardedInsert,
}

/// Everything the guarded quantity write binds, kept together so the writer
/// takes one parameter object instead of a positional list (SB010).
struct CardQuantityRequest<'a> {
    conn: &'a Connection,
    mode: CardQuantityWrite,
    eff_sql: &'a SqlValue,
    parsed_quantity: i64,
    deck_id: &'a str,
    user_id: i64,
}

/// The equivalent-printing collapse (CASE-zero the other rows, then delete
/// the zeros) or the guarded insert — autocommit statements like the Node
/// driver, never a tx. Both are guarded on `checked_out` = 0 so a racing
/// checkout surfaces as `CardQuantityApplied::CheckedOut`.
fn apply_card_quantity(
    req: &CardQuantityRequest<'_>,
) -> Result<CardQuantityApplied, rusqlite::Error> {
    match req.mode {
        CardQuantityWrite::CollapseIntoEquivalent => apply_card_collapse(req),
        CardQuantityWrite::GuardedInsert => apply_card_insert(req),
    }
}

/// The collapse branch of [`apply_card_quantity`]: collapse alt-printing rows
/// into one representative, then drop the zeros — two autocommit statements
/// like the Node driver, never a tx.
fn apply_card_collapse(
    req: &CardQuantityRequest<'_>,
) -> Result<CardQuantityApplied, rusqlite::Error> {
    let conn = req.conn;
    let id_sql = SqlValue::Text(req.deck_id.to_string());
    let uid = SqlValue::Integer(req.user_id);
    let eff_sql = req.eff_sql;
    let parsed_quantity = req.parsed_quantity;
    let ek = sql_card_key("existing_cc");
    let tk = sql_card_key("target_cc");
    let updated = conn.execute(
        &format!(
            "UPDATE deck_cards
             SET quantity = CASE WHEN card_id = ?1 THEN ?2 ELSE 0 END
             WHERE deck_id = ?3
               AND EXISTS (
                 SELECT 1 FROM decks guarded_deck
                 WHERE guarded_deck.id = deck_cards.deck_id
                   AND guarded_deck.user_id = ?4
                   AND guarded_deck.checked_out = 0
               )
               AND card_id IN (
                 SELECT existing_cc.id
                 FROM card_cache existing_cc
                 JOIN card_cache target_cc ON target_cc.id = ?5
                 WHERE {ek} = {tk}
               )"
        ),
        rusqlite::params![
            eff_sql.clone(),
            parsed_quantity,
            id_sql,
            uid,
            eff_sql.clone()
        ],
    )?;
    if updated == 0 {
        return Ok(CardQuantityApplied::CheckedOut);
    }
    conn.execute(
        "DELETE FROM deck_cards WHERE deck_id = ?1 AND quantity <= 0",
        rusqlite::params![id_sql],
    )?;
    Ok(CardQuantityApplied::Applied)
}

/// The guarded-insert branch of [`apply_card_quantity`]: insert the row only
/// while the deck exists, is owned, and is checked in.
fn apply_card_insert(
    req: &CardQuantityRequest<'_>,
) -> Result<CardQuantityApplied, rusqlite::Error> {
    let conn = req.conn;
    let id_sql = SqlValue::Text(req.deck_id.to_string());
    let uid = SqlValue::Integer(req.user_id);
    let eff_sql = req.eff_sql;
    let parsed_quantity = req.parsed_quantity;
    let inserted = conn.execute(
        "INSERT INTO deck_cards (deck_id, card_id, quantity)
         SELECT ?1, ?2, ?3
         WHERE EXISTS (
           SELECT 1 FROM decks guarded_deck
           WHERE guarded_deck.id = ?4
             AND guarded_deck.user_id = ?5
             AND guarded_deck.checked_out = 0
         )",
        rusqlite::params![id_sql, eff_sql.clone(), parsed_quantity, id_sql, uid],
    )?;
    if inserted == 0 {
        return Ok(CardQuantityApplied::CheckedOut);
    }
    Ok(CardQuantityApplied::Applied)
}

/// `recordPrice` for the effective card after an add, using its cached
/// `price_trend` (Node reads the cache row again — a missing row is a no-op).
fn record_added_card_price(conn: &Connection, eff_sql: &SqlValue) -> Result<(), WriteError> {
    let cache_card = get_row_map(
        conn,
        "SELECT price_trend FROM card_cache WHERE id = ?1",
        std::slice::from_ref(eff_sql),
    )?;
    if let Some(row) = cache_card {
        let price = row.get("price_trend").cloned().unwrap_or(Value::Null);
        record_price(conn, eff_sql, &price)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// POST /api/decks/:id/register-collection — routes/decks.js:728
// ---------------------------------------------------------------------------

pub async fn handle_register(
    Path(id): Path<String>,
    State(st): State<AppState>,
    req: Request,
) -> Response {
    if !st.owns("decks_writes") || req.method() != Method::POST {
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
    // The route ignores the body but express.json parsed it ahead of auth,
    // so a malformed one still 500s before the 401.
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
    register_deck(&pool, &id, user.id).await
}

/// The register-vs-checkout linearizable INSERT: one statement that copies
/// the deck's card rows into the collection only while the deck is checked
/// in and fully resolved, returning what it wrote.
const REGISTER_COLLECTION_SQL: &str = "INSERT INTO collection (
            card_id, user_id, quantity, condition, printing, language,
            purchase_price, is_trade
          )
          SELECT
            dc.card_id,
            d.user_id,
            dc.quantity,
            'Near Mint',
            'Normal',
            COALESCE(NULLIF(cc.language, ''), 'English'),
            0,
            0
          FROM decks d
          JOIN deck_cards dc ON dc.deck_id = d.id
          JOIN card_cache cc ON cc.id = dc.card_id
          WHERE d.id = ?1
            AND d.user_id = ?2
            AND d.checked_out = 0
            AND dc.quantity > 0
            AND NOT EXISTS (
              SELECT 1
              FROM deck_cards unresolved
              LEFT JOIN card_cache cached ON cached.id = unresolved.card_id
              WHERE unresolved.deck_id = d.id
                AND unresolved.quantity > 0
                AND cached.id IS NULL
            )
          ORDER BY dc.card_id
          RETURNING card_id, quantity";

async fn register_deck(pool: &Arc<DbPool>, id: &str, user_id: i64) -> Response {
    const FAILED: &str = "Failed to register deck in collection";
    let fail = |e: &dyn std::fmt::Debug| deck_write_fail("register", FAILED, e);
    let conn = match pool.get_async().await {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };
    let deck = match get_row_map(
        &conn,
        "SELECT id, name FROM decks WHERE id = ?1 AND user_id = ?2",
        &[SqlValue::Text(id.to_string()), SqlValue::Integer(user_id)],
    ) {
        Ok(d) => d,
        Err(e) => return fail(&e),
    };
    let Some(deck) = deck else {
        return json_error(StatusCode::NOT_FOUND, "Deck not found or unauthorized");
    };
    // One statement (register-vs-checkout linearizable), returning the rows.
    let inserted = match rows_map(
        &conn,
        REGISTER_COLLECTION_SQL,
        &[SqlValue::Text(id.to_string()), SqlValue::Integer(user_id)],
    ) {
        Ok(v) => v,
        Err(e) => return fail(&e),
    };
    if inserted.is_empty() {
        return register_conflict_response(&conn, id, user_id);
    }
    // Price history is auxiliary: Node console.errors and continues.
    if let Err(e) = sweep_registered_prices(&conn, &inserted) {
        return fail(&e);
    }
    // const total = inserted.reduce((s, c) => s + Number(c.quantity || 0), 0)
    let total: f64 = inserted
        .iter()
        .map(|r| {
            r.get("quantity")
                .filter(|q| truthy(q))
                .map_or(0.0, |q| js_number(Some(q)))
        })
        .sum();
    let name = js_to_string(deck.get("name"));
    json_response(
        StatusCode::CREATED,
        &json!({
            "message": format!("Added {} cards from {name} to your collection.", js_to_string(Some(&crate::collection::json_num(total)))),
            "added": crate::collection::json_num(total),
            "card_types": inserted.len(),
        }),
    )
}

/// The no-rows branch of register: re-read state to explain why the guarded
/// INSERT wrote nothing, mirroring Node's post-check diagnostics.
fn register_conflict_response(conn: &Connection, id: &str, user_id: i64) -> Response {
    const FAILED: &str = "Failed to register deck in collection";
    let fail = |e: &dyn std::fmt::Debug| deck_write_fail("register", FAILED, e);
    let current = match get_row_map(
        conn,
        "SELECT checked_out FROM decks WHERE id = ?1 AND user_id = ?2",
        &[SqlValue::Text(id.to_string()), SqlValue::Integer(user_id)],
    ) {
        Ok(r) => r,
        Err(e) => return fail(&e),
    };
    let Some(current) = current else {
        return json_error(StatusCode::NOT_FOUND, "Deck not found or unauthorized");
    };
    if tr(current.get("checked_out")) {
        return json_error(
            StatusCode::CONFLICT,
            "This deck is already checked out for play.",
        );
    }
    let source_state = match get_row_map(
        conn,
        "SELECT
          COUNT(*) AS card_types,
          COALESCE(SUM(CASE WHEN cc.id IS NULL THEN 1 ELSE 0 END), 0) AS unresolved
        FROM deck_cards dc
        LEFT JOIN card_cache cc ON cc.id = dc.card_id
        WHERE dc.deck_id = ?1 AND dc.quantity > 0",
        &[SqlValue::Text(id.to_string())],
    ) {
        Ok(r) => r,
        Err(e) => return fail(&e),
    };
    let ss = source_state.unwrap_or_default();
    if !tr(ss.get("card_types")) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "This deck has no cards to register.",
        );
    }
    if tr(ss.get("unresolved")) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "This deck contains cards whose details are unavailable. Refresh or re-import it before registering.",
        );
    }
    json_error(
        StatusCode::CONFLICT,
        "The deck changed before it could be registered. Refresh and try again.",
    )
}

/// The auxiliary price-history sweep after a successful register. Per-card
/// recordPrice errors are console.error'd and swallowed (Node); the sweep
/// SELECT itself is NOT guarded individually — its error 500s the request.
fn sweep_registered_prices(
    conn: &Connection,
    inserted: &[Map<String, Value>],
) -> Result<(), WriteError> {
    let price_ids: Vec<SqlValue> = inserted
        .iter()
        .map(|r| {
            r.get("card_id")
                .cloned()
                .map_or(SqlValue::Null, |v| json_to_sql_value(&v))
        })
        .collect();
    if price_ids.is_empty() {
        return Ok(());
    }
    let placeholders: Vec<String> = (1..=price_ids.len()).map(|i| format!("?{i}")).collect();
    let rows = rows_map(
        conn,
        &format!(
            "SELECT id, price_trend FROM card_cache WHERE id IN ({})",
            placeholders.join(", ")
        ),
        &price_ids,
    )?;
    for row in rows {
        let cid = row
            .get("id")
            .cloned()
            .map_or(SqlValue::Null, |v| json_to_sql_value(&v));
        let price = row.get("price_trend").cloned().unwrap_or(Value::Null);
        if let Err(e) = record_price(conn, &cid, &price) {
            tracing::error!("decks register price for {cid:?}: {e:?}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_bind_matches_node_driver() {
        assert!(matches!(js_bind(&json!(true)), SqlValue::Integer(1)));
        assert!(matches!(js_bind(&json!(false)), SqlValue::Integer(0)));
        assert!(matches!(js_bind(&json!(42)), SqlValue::Integer(42)));
        assert!(matches!(js_bind(&json!("x")), SqlValue::Text(s) if s == "x"));
        assert!(matches!(js_bind(&json!(null)), SqlValue::Null));
        assert!(matches!(js_bind(&json!({})), SqlValue::Text(s) if s == "[object Object]"));
        assert!(matches!(js_bind(&json!([1, 2])), SqlValue::Text(s) if s == "[object Object]"));
        if let SqlValue::Real(f) = js_bind(&json!(1.5)) {
            assert_eq!(f, 1.5);
        } else {
            panic!("real expected");
        }
    }

    #[test]
    fn desc_or_empty_falsy_contract() {
        // undefined, null, false, 0, NaN, "" all collapse to ''.
        assert!(matches!(desc_or_empty(None), SqlValue::Text(s) if s.is_empty()));
        assert!(matches!(desc_or_empty(Some(&json!(null))), SqlValue::Text(s) if s.is_empty()));
        assert!(matches!(desc_or_empty(Some(&json!(0))), SqlValue::Text(s) if s.is_empty()));
        assert!(matches!(desc_or_empty(Some(&json!(""))), SqlValue::Text(s) if s.is_empty()));
        assert!(matches!(desc_or_empty(Some(&json!("d"))), SqlValue::Text(s) if s == "d"));
        assert!(matches!(
            desc_or_empty(Some(&json!(true))),
            SqlValue::Integer(1)
        ));
    }
}

mod checkout;

pub use checkout::{handle_checkout, handle_return};
