use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::Method;
use axum::response::Response;
use rusqlite::types::Value as SqlValue;
use rusqlite::Connection;
use serde_json::{json, Map, Value};

use crate::auth::authenticate_async;
use crate::auth::bearer_token;
use crate::db::DbPool;
use crate::stats;
use crate::AppState;

use super::helpers::alloc_lock;
use super::helpers::defined;
use super::helpers::dv;
use super::helpers::get_row_map;
use super::helpers::get_rows_map;
use super::helpers::internal_error;
use super::helpers::is_json_ct;
use super::helpers::js_parse_int_v;
use super::helpers::js_to_number;
use super::helpers::js_to_string;
use super::helpers::json_error;
use super::helpers::json_response;
use super::helpers::json_to_sql;
use super::helpers::json_to_sql_value;
use super::helpers::logical_inventory_status;
use super::helpers::node_exact;
use super::helpers::parse_body;
use super::helpers::read_parts;
use super::helpers::rebuild;
use super::helpers::too_large;
use super::helpers::tr;
use super::helpers::unowned;
use super::helpers::BodyOutcome;
use super::helpers::Tx;
use super::helpers::WriteError;
use super::helpers::PRINTING_VALUES;
use super::BODY_NORMAL;
use axum::http::StatusCode;

/// routes/collection.js:695/816/834/840 — PUT and DELETE share it.
const ENTRY_NOT_FOUND: &str = "Collection entry not found";
/// routes/collection.js:820 — `ALLOCATION_CONFLICT`.
const ALLOCATION_CONFLICT: &str =
    "Check in the deck using this card before reducing the owned quantity.";

/// `PUT`/`DELETE` `/collection/:id` — routes/collection.js:686 / :829.
pub async fn handle_entry(
    Path(id): Path<String>,
    State(st): State<AppState>,
    req: Request,
) -> Response {
    let method = req.method().clone();
    if method != Method::PUT && method != Method::DELETE {
        return unowned(st, req).await;
    }
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st), req).await;
    };
    let (parts, bytes, oversize) = read_parts(req, BODY_NORMAL).await;
    if oversize && is_json_ct(&parts.headers) {
        return too_large();
    }
    let headers = parts.headers.clone();

    let body = match parse_body(&headers, &bytes) {
        BodyOutcome::TooLarge => return too_large(),
        BodyOutcome::Invalid => return internal_error(),
        BodyOutcome::Parsed(b) => b,
    };

    let token = bearer_token(&headers).map(ToString::to_string);
    let user = match authenticate_async(&pool, token.as_deref(), false).await {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };

    let resp = if method == Method::PUT {
        match put_entry(&pool, &id, user.id, &body).await {
            PutOutcome::Response(r) => r,
            // Rust does not port Node's Scryfall hydration (cardApi.js): hand
            // the untouched original request to Node so its own
            // getCardById/cache-retry path answers (and performs the write).
            PutOutcome::Forward(_) if !st.cfg.node_upstream.is_empty() => {
                return crate::proxy(State(st), rebuild(parts, &bytes)).await;
            }
            // Standalone: run Node's own fetch leg (cardApi.getCardById →
            // scryGet + cacheCards), then re-run the port; a still-missing
            // target is Node's `Card ID ${newCardId} not found.` 404.
            PutOutcome::Forward(nc) => {
                let fetch = crate::cvscan::fetch_card_by_id(&st.scry, &pool, &nc).await;
                drop(fetch);
                match put_entry(&pool, &id, user.id, &body).await {
                    PutOutcome::Response(r) => r,
                    PutOutcome::Forward(nc) => {
                        json_error(StatusCode::NOT_FOUND, &format!("Card ID {nc} not found."))
                    }
                }
            }
        }
    } else {
        delete_entry(&pool, &id, user.id).await
    };

    // Node bumps the user's stats generation via the invalidateOnWrite
    // middleware on every authenticated write; mirror it for the native
    // success responses (400/404/409 skips are documented deviations).
    if resp.status().is_success() {
        stats::on_proxied_write(
            &st,
            &method,
            format!("/api/collection/{id}").as_str(),
            &headers,
        );
    }
    resp
}
// ---------------------------------------------------------------------------
// PUT /collection/:id
// ---------------------------------------------------------------------------

enum PutOutcome {
    Response(Response),
    /// Target printing (`newCardId`) missing from `card_cache`.
    Forward(String),
}

async fn put_entry(pool: &Arc<DbPool>, id: &str, user_id: i64, body: &Value) -> PutOutcome {
    match put_inner(pool, id, user_id, body).await {
        Ok(PutOutcome::Response(r)) => PutOutcome::Response(r),
        Ok(PutOutcome::Forward(nc)) => PutOutcome::Forward(nc),
        Err(e) => {
            tracing::error!(error = ?e, "Failed to update entry");
            PutOutcome::Response(json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to update entry",
            ))
        }
    }
}

/// `body.card_id !== undefined && !null` and different from the entry's
/// current `card_id` — Node's `newCardId` derivation.
fn requested_new_card_id(body: &Value, entry: &Map<String, Value>) -> Option<String> {
    match defined(body, "card_id") {
        Some(v) if !v.is_null() => {
            let s = js_to_string(Some(v));
            if s == js_to_string(entry.get("card_id")) {
                None
            } else {
                Some(s)
            }
        }
        _ => None,
    }
}

/// Outcome of validating a printing change against `card_cache` (Node runs this
/// BEFORE the body-printing validation, exactly at collection.js:699-720).
enum PrintingCheck {
    /// Target row exists and is the same canonical card; apply the change.
    Valid,
    /// Target printing missing from `card_cache` — Node would hydrate it.
    Forward(String),
    /// Different game card: 400 "same card" error.
    NotSameCard,
}

fn check_printing_change(
    conn: &Connection,
    new_card_id: &str,
    entry: &Map<String, Value>,
) -> Result<PrintingCheck, WriteError> {
    // cardApi.hydrate is a no-op in Node; cache miss ⇒ Node fetches from
    // Scryfall — not portable here, so forward the whole request.
    let target = get_row_map(
        conn,
        "SELECT * FROM card_cache WHERE id = ?1",
        &[SqlValue::Text(new_card_id.to_string())],
    )?;
    let Some(target) = target else {
        return Ok(PrintingCheck::Forward(new_card_id.to_string()));
    };

    let current_name = get_row_map(
        conn,
        "SELECT name FROM card_cache WHERE id = ?1",
        &[json_to_sql(entry.get("card_id"))?],
    )?
    .and_then(|r| r.get("name").cloned());
    let norm = |v: Option<&Value>| js_to_string(v).trim().to_string();
    if norm(current_name.as_ref()) != norm(target.get("name")) {
        return Ok(PrintingCheck::NotSameCard);
    }
    Ok(PrintingCheck::Valid)
}

/// Node's `cardIdForStack` + target_* merge for the allocation check and the
/// stack recompute (collection.js:742-758).
struct StackIdentity {
    card_id: Value,
    condition: Value,
    printing: Value,
    language: Value,
    is_proxy: bool,
}

fn stack_identity(
    body: &Value,
    current_entry: &Map<String, Value>,
    new_card_id: Option<&str>,
) -> StackIdentity {
    let fallback = |key: &str| current_entry.get(key).cloned().unwrap_or(Value::Null);
    StackIdentity {
        card_id: match new_card_id {
            Some(s) => Value::String(s.to_string()),
            None => fallback("card_id"),
        },
        condition: defined(body, "condition")
            .cloned()
            .unwrap_or_else(|| fallback("condition")),
        printing: defined(body, "printing")
            .cloned()
            .unwrap_or_else(|| fallback("printing")),
        language: defined(body, "language")
            .cloned()
            .unwrap_or_else(|| fallback("language")),
        is_proxy: match defined(body, "is_proxy") {
            Some(v) => tr(Some(v)),
            None => tr(current_entry.get("is_proxy")),
        },
    }
}

/// sibling quantity for the identity (Node adds the current entry's own
/// quantity on top to get `projected`), each clamped at 0 like Node's
/// `Math.max(0, ...)`.
fn stack_sibling_total(
    conn: &Connection,
    user_id: i64,
    identity: &StackIdentity,
    exclude_entry_id: &Value,
) -> Result<f64, WriteError> {
    let siblings = get_rows_map(
        conn,
        "SELECT quantity FROM collection
         WHERE user_id = ?1 AND card_id = ?2 AND condition = ?3 AND printing = ?4
           AND language = ?5 AND id != ?6 AND quantity > 0
           AND COALESCE(is_proxy, 0) = ?7",
        &[
            SqlValue::Integer(user_id),
            json_to_sql(Some(&identity.card_id))?,
            json_to_sql(Some(&identity.condition))?,
            json_to_sql(Some(&identity.printing))?,
            json_to_sql(Some(&identity.language))?,
            json_to_sql_value(exclude_entry_id),
            SqlValue::Integer(i64::from(identity.is_proxy)),
        ],
    )?;
    let mut projected = 0.0;
    for s in &siblings {
        projected += js_to_number(s.get("quantity")).max(0.0);
    }
    // NOTE: Node summed `current + s1 + s2 …` left-to-right; the caller
    // now adds `current + (siblings total)`. f64 addition is
    // order-sensitive in general, but these are integer quantities, so
    // the result is bit-identical.
    Ok(projected)
}

/// Node's allocation guard: a missing inventory row conflicts, otherwise
/// owned minus the reduction must still cover locked.
fn allocation_conflicts(
    conn: &Connection,
    user_id: i64,
    card_id: &Value,
    reduction: f64,
) -> Result<bool, WriteError> {
    let status = logical_inventory_status(conn, user_id, card_id)?;
    Ok(match status {
        None => true,
        Some(s) => js_to_number(s.get("owned_qty")) - reduction < js_to_number(s.get("locked_qty")),
    })
}

/// The body-driven half of Node's `updates` array, in Node's push order.
/// `card_id` is pushed by the printing branch at the call site
/// (collection.js:718). `Err(boxed response)` is the invalid-printing 400
/// (boxed to keep the Result narrow).
fn collect_put_updates(body: &Value) -> Result<Vec<(&'static str, Value)>, Box<Response>> {
    let mut updates: Vec<(&'static str, Value)> = Vec::new();
    if let Some(v) = defined(body, "condition") {
        updates.push(("condition", v.clone()));
    }
    if let Some(v) = defined(body, "printing") {
        let ok = PRINTING_VALUES.iter().any(|p| Some(*p) == v.as_str());
        if !ok {
            return Err(Box::new(json_error(
                StatusCode::BAD_REQUEST,
                &format!("Invalid printing: {}", js_to_string(Some(v))),
            )));
        }
        updates.push(("printing", v.clone()));
    }
    if let Some(v) = defined(body, "language") {
        updates.push(("language", v.clone()));
    }
    if let Some(v) = defined(body, "purchase_price") {
        updates.push(("purchase_price", v.clone()));
    }
    if let Some(v) = defined(body, "is_trade") {
        updates.push(("is_trade", Value::Bool(tr(Some(v)))));
    }
    if let Some(v) = defined(body, "notes") {
        updates.push(("notes", v.clone()));
    }
    if let Some(v) = defined(body, "is_proxy") {
        updates.push(("is_proxy", Value::Bool(tr(Some(v)))));
    }
    Ok(updates)
}

async fn put_inner(
    pool: &Arc<DbPool>,
    id: &str,
    user_id: i64,
    body: &Value,
) -> Result<PutOutcome, WriteError> {
    let conn = pool.get_async().await?;

    // Entry lookup — SELECT *, id bound as the raw TEXT route param exactly
    // like Node (INTEGER affinity does the numeric comparison).
    let Some(entry) = load_collection_entry(&conn, id, user_id)? else {
        return Ok(PutOutcome::Response(json_error(
            StatusCode::NOT_FOUND,
            ENTRY_NOT_FOUND,
        )));
    };

    // Printing change: the new printing must be a different row of the same
    // game card (canonical English name). BEFORE the body-printing
    // validation, exactly as Node orders it.
    let new_card_id = requested_new_card_id(body, &entry);

    // Node's `updates`/`params` arrays: card_id is pushed by the printing
    // branch (collection.js:718), the rest below in Node's order.
    let mut updates: Vec<(&str, Value)> = Vec::new();
    if let Some(nc) = &new_card_id {
        match check_printing_change(&conn, nc, &entry)? {
            PrintingCheck::Valid => updates.push(("card_id", Value::String(nc.clone()))),
            PrintingCheck::Forward(nc) => return Ok(PutOutcome::Forward(nc)),
            PrintingCheck::NotSameCard => {
                return Ok(PutOutcome::Response(json_error(
                    StatusCode::BAD_REQUEST,
                    "A printing change must stay on the same card.",
                )));
            }
        }
    }

    let requested_qty = requested_quantity(body);

    match collect_put_updates(body) {
        Ok(rest) => updates.extend(rest),
        Err(resp) => return Ok(PutOutcome::Response(*resp)),
    }

    if !touches_physical_stack(body, new_card_id.as_deref()) {
        // Node: saveEntry() without the allocation lock — the entry read up
        // front, a plain UPDATE, no quantity reconciliation.
        run_collection_update(&conn, &entry, &updates, user_id)?;
        return Ok(PutOutcome::Response(json_response(
            StatusCode::OK,
            &json!({ "message": "Collection entry updated successfully" }),
        )));
    }

    // withAllocationLock(saveEntry): in-process mutex + BEGIN IMMEDIATE.
    // H3/M3 (REVIEW-writes): never hold a pool connection across the
    // alloc_lock wait — under the pool's live cap a queue of writers each
    // holding a checkout would starve the lock holder (deadlock). `entry`
    // is materialised; current_entry is re-read under the lock anyway.
    drop(conn);
    let _guard = alloc_lock().lock().await;
    let conn = pool.get_async().await?;
    let mut tx = Tx::begin(&conn)?;

    let Some(current_entry) = load_collection_entry(&conn, id, user_id)? else {
        tx.rollback();
        return Ok(PutOutcome::Response(json_error(
            StatusCode::NOT_FOUND,
            "Collection entry not found",
        )));
    };

    run_guarded_put(
        &conn,
        &mut tx,
        user_id,
        &PutGuardedWrite {
            body,
            entry_id: entry.get("id").unwrap_or(&Value::Null),
            current_entry: &current_entry,
            new_card_id: new_card_id.as_deref(),
            requested_qty,
            updates: &updates,
        },
    )
}

/// The collection row owned by this user, by raw TEXT route id (Node binds
/// the un-coerced `:id`; INTEGER affinity does the numeric comparison).
fn load_collection_entry(
    conn: &Connection,
    id: &str,
    user_id: i64,
) -> Result<Option<Map<String, Value>>, WriteError> {
    get_row_map(
        conn,
        "SELECT * FROM collection WHERE id = ?1 AND user_id = ?2",
        &[SqlValue::Text(id.to_string()), SqlValue::Integer(user_id)],
    )
}

/// `quantity !== undefined ? Math.max(1, parseInt(quantity, 10) || 1) : null`
fn requested_quantity(body: &Value) -> Option<i64> {
    defined(body, "quantity").map(|v| js_parse_int_v(Some(v)).unwrap_or(1).max(1))
}

/// Whether the update touches the physical stack, i.e. whether Node wraps
/// saveEntry in withAllocationLock (collection.js:742-758).
fn touches_physical_stack(body: &Value, new_card_id: Option<&str>) -> bool {
    defined(body, "quantity").is_some()
        || new_card_id.is_some()
        || defined(body, "condition").is_some()
        || defined(body, "printing").is_some()
        || defined(body, "language").is_some()
        || defined(body, "is_proxy").is_some()
}

/// Everything the guarded (allocation-locked) PUT leg needs from the
/// unlocked planning leg.
struct PutGuardedWrite<'a> {
    body: &'a Value,
    entry_id: &'a Value,
    current_entry: &'a Map<String, Value>,
    new_card_id: Option<&'a str>,
    requested_qty: Option<i64>,
    updates: &'a [(&'a str, Value)],
}

/// The `withAllocationLock` body: stack-projection guard, UPDATE, and
/// stack reconciliation inside one IMMEDIATE transaction.
fn run_guarded_put(
    conn: &Connection,
    tx: &mut Tx<'_>,
    user_id: i64,
    args: &PutGuardedWrite<'_>,
) -> Result<PutOutcome, WriteError> {
    if let Some(tq) = args.requested_qty {
        let reduction_conflicts = stack_reduction_conflicts(conn, user_id, args, tq)?;
        if reduction_conflicts {
            tx.rollback();
            return Ok(PutOutcome::Response(json_error(
                StatusCode::CONFLICT,
                ALLOCATION_CONFLICT,
            )));
        }
    }

    // run_update binds current_entry.id exactly like Node binds entry.id
    // (both are the same integer row id).
    run_collection_update(conn, args.current_entry, args.updates, user_id)?;
    if let Some(tq) = args.requested_qty {
        set_stack_quantity(conn, user_id, args.entry_id, tq)?;
    }
    tx.commit()?;

    Ok(PutOutcome::Response(json_response(
        StatusCode::OK,
        &json!({ "message": "Collection entry updated successfully" }),
    )))
}

/// Node's stack projection (`current + siblings`) reduced to the requested
/// quantity — does the leftover reduction break the allocation guard?
fn stack_reduction_conflicts(
    conn: &Connection,
    user_id: i64,
    args: &PutGuardedWrite<'_>,
    target_qty: i64,
) -> Result<bool, WriteError> {
    let identity = stack_identity(args.body, args.current_entry, args.new_card_id);
    let projected = js_to_number(args.current_entry.get("quantity")).max(0.0)
        + stack_sibling_total(conn, user_id, &identity, args.entry_id)?;
    let reduction = (projected - target_qty as f64).max(0.0);
    if reduction <= 0.0 {
        return Ok(false);
    }
    allocation_conflicts(
        conn,
        user_id,
        args.current_entry.get("card_id").unwrap_or(&Value::Null),
        reduction,
    )
}
// ---------------------------------------------------------------------------
// DELETE /collection/:id
// ---------------------------------------------------------------------------

/// Node's `runUpdate` (saveEntry): bind every column update, the row id and
/// the user, then issue a single UPDATE.
fn run_collection_update(
    conn: &Connection,
    current_entry: &Map<String, Value>,
    updates: &[(&str, Value)],
    user_id: i64,
) -> Result<(), WriteError> {
    if updates.is_empty() {
        return Ok(());
    }
    let cols: Vec<String> = updates.iter().map(|(c, _)| format!("{c} = ?")).collect();
    let mut params: Vec<SqlValue> = updates
        .iter()
        .map(|(_, v)| json_to_sql(Some(v)))
        .collect::<Result<_, _>>()?;
    params.push(json_to_sql_value(
        current_entry.get("id").unwrap_or(&Value::Null),
    ));
    params.push(SqlValue::Integer(user_id));
    conn.execute(
        &format!(
            "UPDATE collection SET {} WHERE id = ? AND user_id = ?",
            cols.join(", ")
        ),
        rusqlite::params_from_iter(params.iter()),
    )?;
    Ok(())
}

async fn delete_entry(pool: &Arc<DbPool>, id: &str, user_id: i64) -> Response {
    match delete_inner(pool, id, user_id).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = ?e, "Failed to remove card");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to remove card")
        }
    }
}

async fn delete_inner(pool: &Arc<DbPool>, id: &str, user_id: i64) -> Result<Response, WriteError> {
    let _guard = alloc_lock().lock().await;
    let conn = pool.get_async().await?;
    let mut tx = Tx::begin(&conn)?;

    let Some(entry) = get_row_map(
        &conn,
        "SELECT id, card_id, quantity FROM collection WHERE id = ?1 AND user_id = ?2",
        &[SqlValue::Text(id.to_string()), SqlValue::Integer(user_id)],
    )?
    else {
        tx.rollback();
        return Ok(json_error(StatusCode::NOT_FOUND, ENTRY_NOT_FOUND));
    };

    let status =
        logical_inventory_status(&conn, user_id, entry.get("card_id").unwrap_or(&Value::Null))?;
    let conflict = match &status {
        None => true,
        Some(s) => {
            js_to_number(s.get("owned_qty")) - js_to_number(entry.get("quantity"))
                < js_to_number(s.get("locked_qty"))
        }
    };
    if conflict {
        tx.rollback();
        // routes/collection.js:837 — DELETE's own 409 string.
        return Ok(json_error(
            StatusCode::CONFLICT,
            "Check in the deck using this card before removing it.",
        ));
    }

    let changes = conn.execute(
        "DELETE FROM collection WHERE id = ? AND user_id = ?",
        rusqlite::params_from_iter(vec![
            json_to_sql(entry.get("id"))?,
            SqlValue::Integer(user_id),
        ]),
    )?;
    tx.commit()?;
    if changes == 0 {
        return Ok(json_error(StatusCode::NOT_FOUND, ENTRY_NOT_FOUND));
    }
    Ok(json_response(
        StatusCode::OK,
        &json!({ "message": "Card removed from collection" }),
    ))
}

/// setStackQuantity(database, userId, entryId, target) — collectionHelpers.js
/// lines 134-174, ported exactly: grow by inserting single-copy rows that
/// mirror the edited row; shrink the siblings (ORDER BY id DESC, newest
/// first) before touching the edited row; finally pin the edited row to
/// `target`. NOTE: the brief described a `MIN_STACK_QTY`/`stackable` variant —
/// that does NOT exist in the Node source of this repo, which wins.
fn set_stack_quantity(
    conn: &Connection,
    user_id: i64,
    entry_id: &Value,
    target: i64,
) -> Result<(), WriteError> {
    let Some(row) = get_row_map(
        conn,
        "SELECT * FROM collection WHERE id = ? AND user_id = ?",
        &[json_to_sql_value(entry_id), SqlValue::Integer(user_id)],
    )?
    else {
        return Ok(()); // Node returns 0 (no-op)
    };
    let siblings = stack_siblings(conn, user_id, entry_id, &row)?;

    let mut current: f64 = js_to_number(row.get("quantity")).max(0.0);
    for s in &siblings {
        current += js_to_number(s.get("quantity")).max(0.0);
    }

    grow_stack(conn, user_id, &row, &mut current, target)?;
    shrink_siblings(conn, user_id, &siblings, &mut current, target)?;

    if current > target as f64 {
        conn.execute(
            "UPDATE collection SET quantity = ? WHERE id = ? AND user_id = ?",
            rusqlite::params_from_iter(vec![
                SqlValue::Integer(target),
                json_to_sql_value(entry_id),
                SqlValue::Integer(user_id),
            ]),
        )?;
    }
    Ok(())
}

/// Sibling rows sharing the edited row's physical identity, newest first
/// (Node's shrink order).
fn stack_siblings(
    conn: &Connection,
    user_id: i64,
    entry_id: &Value,
    row: &Map<String, Value>,
) -> Result<Vec<Map<String, Value>>, WriteError> {
    get_rows_map(
        conn,
        "SELECT id, quantity FROM collection
         WHERE user_id = ?1 AND card_id = ?2 AND condition = ?3 AND printing = ?4
           AND language = ?5 AND id != ?6 AND quantity > 0
           AND COALESCE(is_proxy, 0) = ?7
         ORDER BY id DESC",
        &[
            SqlValue::Integer(user_id),
            json_to_sql_value(&dv(row, "card_id")),
            json_to_sql_value(&dv(row, "condition")),
            json_to_sql_value(&dv(row, "printing")),
            json_to_sql_value(&dv(row, "language")),
            json_to_sql_value(entry_id),
            SqlValue::Integer(i64::from(tr(row.get("is_proxy")))),
        ],
    )
}

/// Grow: one single-card row per missing copy, mirroring the edited row.
fn grow_stack(
    conn: &Connection,
    user_id: i64,
    row: &Map<String, Value>,
    current: &mut f64,
    target: i64,
) -> Result<(), WriteError> {
    while *current < target as f64 {
        conn.execute(
            "INSERT INTO collection (
               card_id, user_id, quantity, condition, printing, language, purchase_price,
               is_trade, favorite, is_proxy
             ) VALUES (?1, ?2, 1, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params_from_iter(vec![
                json_to_sql(row.get("card_id"))?,
                SqlValue::Integer(user_id),
                json_to_sql(row.get("condition"))?,
                json_to_sql(row.get("printing"))?,
                json_to_sql(row.get("language"))?,
                json_to_sql(row.get("purchase_price"))?,
                json_to_sql(row.get("is_trade"))?,
                json_to_sql(row.get("favorite"))?,
                SqlValue::Integer(i64::from(tr(row.get("is_proxy")))),
            ]),
        )?;
        *current += 1.0;
    }
    Ok(())
}

/// Shrink: trim candidates (newest first) first, edited row last.
fn shrink_siblings(
    conn: &Connection,
    user_id: i64,
    siblings: &[Map<String, Value>],
    current: &mut f64,
    target: i64,
) -> Result<(), WriteError> {
    for s in siblings {
        if *current <= target as f64 {
            break;
        }
        let have = js_to_number(s.get("quantity")).max(0.0);
        let drop = have.min(*current - target as f64);
        *current -= drop;
        if drop >= have {
            conn.execute(
                "DELETE FROM collection WHERE id = ? AND user_id = ?",
                rusqlite::params_from_iter(vec![
                    json_to_sql(s.get("id"))?,
                    SqlValue::Integer(user_id),
                ]),
            )?;
        } else {
            conn.execute(
                "UPDATE collection SET quantity = quantity - ? WHERE id = ? AND user_id = ?",
                rusqlite::params_from_iter(vec![
                    SqlValue::Real(drop),
                    json_to_sql(s.get("id"))?,
                    SqlValue::Integer(user_id),
                ]),
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod put_null_body_tests {
    //! LANE-18 review regression: PUT must treat an explicit JSON null as
    //! a defined value (Node `x !== undefined`). `{"notes": null}` has to
    //! write NULL to the row, and `{"printing": null}` has to fail with the
    //! 400 `Invalid printing: null` — both broke when `defined` briefly
    //! filtered out nulls.

    use super::*;

    #[test]
    fn put_notes_null_writes_null_update() {
        let body = json!({ "notes": null });
        let updates = collect_put_updates(&body).expect("notes: null must not be rejected");
        assert_eq!(
            updates,
            vec![("notes", Value::Null)],
            "{{\"notes\": null}} must push (notes, NULL) like Node's updates array"
        );
    }

    #[test]
    fn put_printing_null_is_400() {
        let body = json!({ "printing": null });
        let err =
            collect_put_updates(&body).expect_err("{{\"printing\": null}} must 400 like Node");
        assert_eq!(
            err.status(),
            StatusCode::BAD_REQUEST,
            "null printing must hit the PRINTING_VALUES check, not be skipped"
        );
    }

    #[test]
    fn put_absent_keys_push_nothing() {
        let body = json!({ "unrelated": 1 });
        assert!(
            collect_put_updates(&body).unwrap().is_empty(),
            "absent keys stay undefined and must not appear in updates"
        );
    }
}
