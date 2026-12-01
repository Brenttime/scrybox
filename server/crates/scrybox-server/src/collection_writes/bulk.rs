use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::Method;
use axum::response::Response;
use rusqlite::types::Value as SqlValue;
use rusqlite::Connection;
use serde_json::{json, Map, Value};

use crate::auth::authenticate_async;
use crate::auth::bearer_token;
use crate::collection::js_parse_int;
use crate::collection::json_num;
use crate::db::DbPool;
use crate::stats;
use crate::AppState;

use super::entry::handle_entry;
use super::helpers::alloc_lock;
use super::helpers::defined;
use super::helpers::get_row_map;
use super::helpers::get_rows_map;
use super::helpers::internal_error;
use super::helpers::is_json_ct;
use super::helpers::js_fixed2;
use super::helpers::js_parse_float;
use super::helpers::js_parse_int_v;
use super::helpers::js_to_number;
use super::helpers::js_to_string;
use super::helpers::json_error;
use super::helpers::json_response;
use super::helpers::json_to_sql;
use super::helpers::json_to_sql_value;
use super::helpers::logical_inventory_status;
use super::helpers::math_round;
use super::helpers::node_exact;
use super::helpers::parse_body;
use super::helpers::placeholders;
use super::helpers::read_parts;
use super::helpers::sql_card_key;
use super::helpers::too_large;
use super::helpers::tr;
use super::helpers::unowned;
use super::helpers::BodyOutcome;
use super::helpers::Tx;
use super::helpers::WriteError;
use super::helpers::BASIC_NAMES;
use super::helpers::BULK_ACTIONS;
use super::helpers::BULK_CONDITIONS;
use super::helpers::BULK_PRINTINGS;
use super::BODY_NORMAL;
use axum::http::StatusCode;

/// `POST /collection/bulk` — routes/collection.js:856.
pub async fn handle_bulk(State(st): State<AppState>, req: Request) -> Response {
    if req.method() != Method::POST {
        // Express: `PUT|DELETE /collection/:id` also matches this literal
        // segment (id = 'bulk'). Standalone answers that route natively.
        if st.cfg.node_upstream.is_empty()
            && (req.method() == Method::PUT || req.method() == Method::DELETE)
        {
            return handle_entry(Path("bulk".to_string()), State(st), req).await;
        }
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

    let resp = match bulk(&pool, user.id, &body).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = ?e, "bulk action failed");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "Bulk action failed")
        }
    };
    if resp.status().is_success() {
        stats::on_proxied_write(&st, &Method::POST, "/api/collection/bulk", &headers);
    }
    resp
}
// ---------------------------------------------------------------------------
// POST /collection/bulk
// ---------------------------------------------------------------------------

async fn bulk(pool: &Arc<DbPool>, user_id: i64, body: &Value) -> Result<Response, WriteError> {
    // const { entry_ids = [], action, value } = req.body — a missing key
    // takes the [] default; an explicit null fails Array.isArray.
    let entry_ids_val = defined(body, "entry_ids")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let entry_ids: Vec<Value> = match &entry_ids_val {
        Value::Array(a) if !a.is_empty() => a.clone(),
        _ => return Ok(json_error(StatusCode::BAD_REQUEST, "entry_ids is required")),
    };
    let action = match defined(body, "action").and_then(Value::as_str) {
        Some(a) if BULK_ACTIONS.contains(&a) => a.to_string(),
        _ => return Ok(json_error(StatusCode::BAD_REQUEST, "Invalid action")),
    };
    let value = defined(body, "value").cloned();

    // entry_ids.map(n => parseInt(n, 10)).filter(Number.isInteger)
    let ids: Vec<i64> = entry_ids
        .iter()
        .filter_map(|n| js_parse_int_v(Some(n)))
        .collect();
    if ids.is_empty() {
        return Ok(json_error(StatusCode::BAD_REQUEST, "No valid entry_ids"));
    }
    let ph = placeholders(ids.len());
    let id_params: Vec<SqlValue> = ids.iter().map(|i| SqlValue::Integer(*i)).collect();

    match action.as_str() {
        "add_to_deck" => bulk_add_to_deck(pool, user_id, value.as_ref(), &id_params, &ph).await,
        "delete" => bulk_delete(pool, user_id, &id_params, &ph).await,
        "trade" | "untrade" => bulk_set_trade(pool, user_id, &action, &id_params, &ph).await,
        "condition" | "printing" => {
            let allowed: &[&str] = if action == "condition" {
                BULK_CONDITIONS
            } else {
                BULK_PRINTINGS
            };
            let ok = value
                .as_ref()
                .and_then(Value::as_str)
                .is_some_and(|v| allowed.contains(&v));
            if !ok {
                return Ok(json_error(
                    StatusCode::BAD_REQUEST,
                    &format!("Invalid {action}"),
                ));
            }
            // withAllocationLock around the single stack-key UPDATE.
            let _guard = alloc_lock().lock().await;
            let conn = pool.get_async().await?;
            let mut params = vec![json_to_sql(value.as_ref())?];
            params.extend(id_params.iter().cloned());
            params.push(SqlValue::Integer(user_id));
            let changes = conn.execute(
                &format!("UPDATE collection SET {action} = ? WHERE id IN ({ph}) AND user_id = ?"),
                rusqlite::params_from_iter(params.iter()),
            )?;
            Ok(json_response(
                StatusCode::OK,
                &json!({ "message": format!("Set {action} on {changes} card(s)"), "affected": changes }),
            ))
        }
        "purchase_split" => {
            bulk_purchase_split(pool, user_id, value.as_ref(), &id_params, &ph).await
        }
        // Every BULK_ACTION has a branch above; anything reaching here would
        // be one Node itself has no branch for → falls to Unknown action.
        _ => Ok(json_error(StatusCode::BAD_REQUEST, "Unknown action")),
    }
}

/// `trade` / `untrade`: flips `is_trade` on the selected entries.
async fn bulk_set_trade(
    pool: &Arc<DbPool>,
    user_id: i64,
    action: &str,
    id_params: &[SqlValue],
    ph: &str,
) -> Result<Response, WriteError> {
    let conn = pool.get_async().await?;
    let set = i64::from(action == "trade");
    let mut params = vec![SqlValue::Integer(set)];
    params.extend(id_params.iter().cloned());
    params.push(SqlValue::Integer(user_id));
    let changes = conn.execute(
        &format!("UPDATE collection SET is_trade = ? WHERE id IN ({ph}) AND user_id = ?"),
        rusqlite::params_from_iter(params.iter()),
    )?;
    Ok(json_response(
        StatusCode::OK,
        &json!({ "message": format!("Updated {changes} card(s)"), "affected": changes }),
    ))
}

async fn bulk_delete(
    pool: &Arc<DbPool>,
    user_id: i64,
    id_params: &[SqlValue],
    ph: &str,
) -> Result<Response, WriteError> {
    let _guard = alloc_lock().lock().await;
    let conn = pool.get_async().await?;
    let mut tx = Tx::begin(&conn)?;
    let mut params: Vec<SqlValue> = id_params.to_vec();
    params.push(SqlValue::Integer(user_id));
    let removals = get_rows_map(
        &conn,
        &format!(
            "SELECT MIN(c.card_id) AS card_id, SUM(c.quantity) AS remove_qty
             FROM collection c
             JOIN card_cache selected_cc ON selected_cc.id = c.card_id
             WHERE c.id IN ({ph}) AND c.user_id = ? AND c.quantity > 0
             GROUP BY {}",
            sql_card_key("selected_cc")
        ),
        &params,
    )?;
    for removal in &removals {
        let status = logical_inventory_status(
            &conn,
            user_id,
            removal.get("card_id").unwrap_or(&Value::Null),
        )?;
        let conflict = match &status {
            None => true,
            Some(s) => {
                js_to_number(s.get("owned_qty")) - js_to_number(removal.get("remove_qty"))
                    < js_to_number(s.get("locked_qty"))
            }
        };
        if conflict {
            tx.rollback();
            return Ok(json_error(
                StatusCode::CONFLICT,
                "Check in the deck using the selected card before removing it.",
            ));
        }
    }
    let changes = conn.execute(
        &format!("DELETE FROM collection WHERE id IN ({ph}) AND user_id = ?"),
        rusqlite::params_from_iter(params.iter()),
    )?;
    tx.commit()?;
    Ok(json_response(
        StatusCode::OK,
        &json!({ "message": format!("Deleted {changes} card(s)"), "affected": changes }),
    ))
}

/// utils/splitPrice.js splitPrice(prices, total, method) — verbatim, integer
/// cents with the remainder landing on the last card.
fn split_price(prices: &[f64], total: f64, method: &str) -> Vec<f64> {
    let n = prices.len();
    if n == 0 {
        return Vec::new();
    }
    let cents = math_round(total * 100.0);
    let sum: f64 = prices
        .iter()
        .map(|p| if p.is_nan() || *p == 0.0 { 0.0 } else { *p })
        .sum();
    let weighted = method == "weighted" && sum > 0.0;
    let mut allocated = 0.0f64;
    prices
        .iter()
        .enumerate()
        .map(|(i, p)| {
            if i == n - 1 {
                return (cents - allocated) / 100.0;
            }
            let share = if weighted {
                math_round(cents * (if p.is_nan() { 0.0 } else { *p }) / sum)
            } else {
                math_round(cents / n as f64)
            };
            allocated += share;
            share / 100.0
        })
        .collect()
}

/// `parseFloat(value && value.total)` — a falsy value or a primitive without
/// a `total` property parses the string "undefined" (NaN).
fn purchase_total(value: Option<&Value>) -> f64 {
    let total_str = match value {
        Some(v) if tr(Some(v)) && v.is_object() => match v.get("total") {
            Some(t) => js_to_string(Some(t)),
            None => "undefined".to_string(),
        },
        // Falsy value, or a primitive without a `total` property.
        _ => "undefined".to_string(),
    };
    js_parse_float(&total_str)
}

/// `value.method === 'equal' ? 'equal' : 'weighted'`.
fn purchase_method(value: Option<&Value>) -> &'static str {
    match value {
        Some(v)
            if tr(Some(v))
                && v.is_object()
                && v.get("method") == Some(&Value::String("equal".into())) =>
        {
            "equal"
        }
        _ => "weighted",
    }
}

/// `r.price || 0` — falsy (null/0/''/NaN) prices count as 0.
fn row_falsy_prices(rows: &[Map<String, Value>]) -> Vec<f64> {
    rows.iter()
        .map(|r| {
            let p = r.get("price");
            if tr(p) {
                js_to_number(p)
            } else {
                0.0
            }
        })
        .collect()
}

async fn bulk_purchase_split(
    pool: &Arc<DbPool>,
    user_id: i64,
    value: Option<&Value>,
    id_params: &[SqlValue],
    ph: &str,
) -> Result<Response, WriteError> {
    // const total = parseFloat(value && value.total);
    let total = purchase_total(value);
    // NaN-safe negation: parseFloat of a non-numeric total is NaN, and
    // !(NaN >= 0.0) is true while NaN < 0.0 is false — matching Node's
    // `!(total >= 0)` guard exactly.
    #[expect(
        clippy::neg_cmp_op_on_partial_ord,
        reason = "NaN semantics: !(NaN >= 0) must be true, unlike NaN < 0"
    )]
    if !(total >= 0.0) {
        return Ok(json_error(
            StatusCode::BAD_REQUEST,
            "total must be a non-negative number",
        ));
    }
    let method = purchase_method(value);

    let conn = pool.get_async().await?;
    let mut params: Vec<SqlValue> = id_params.to_vec();
    params.push(SqlValue::Integer(user_id));
    let rows = get_rows_map(
        &conn,
        &format!(
            "SELECT c.id, COALESCE(cc.price_trend, 0) AS price FROM collection c
             LEFT JOIN card_cache cc ON cc.id = c.card_id
             WHERE c.id IN ({ph}) AND c.user_id = ?"
        ),
        &params,
    )?;
    if rows.is_empty() {
        return Ok(json_error(StatusCode::BAD_REQUEST, "No valid entries"));
    }
    let prices = row_falsy_prices(&rows);
    let sum: f64 = prices.iter().sum();
    let weighted = method == "weighted" && sum > 0.0;
    let shares = split_price(&prices, total, method);
    for (i, row) in rows.iter().enumerate() {
        conn.execute(
            "UPDATE collection SET purchase_price = ? WHERE id = ? AND user_id = ?",
            rusqlite::params_from_iter(vec![
                SqlValue::Real(shares[i]),
                json_to_sql(row.get("id"))?,
                SqlValue::Integer(user_id),
            ]),
        )?;
    }
    Ok(json_response(
        StatusCode::OK,
        &json!({
            "message": format!(
                "Split ${} across {} card(s) ({})",
                js_fixed2(total),
                rows.len(),
                if weighted { "by value" } else { "evenly" }
            ),
            "affected": rows.len(),
        }),
    ))
}

/// deckRules.js isBasicLand(card).
pub(crate) fn is_basic_land(card: &Map<String, Value>) -> bool {
    let subs: Vec<Value> = match card.get("subtypes") {
        Some(Value::Array(a)) => a.clone(),
        Some(Value::String(s)) if !s.is_empty() => serde_json::from_str::<Value>(s)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let has = |needle: &str| subs.iter().any(|s| s == &Value::String(needle.into()));
    let supertype_land = card.get("supertype") == Some(&Value::String("Land".into()));
    let name = js_to_string(card.get("name"));
    (has("Land") || supertype_land) && (has("Basic") || BASIC_NAMES.contains(&name.as_str()))
}

/// deckRules.js validateDeckAddition — returns Err(message) for the reject
/// strings. deckId is unused by the Node implementation; kept out. Callers
/// that get a raw body value (decks.js POST /:id/cards passes `quantity`
/// straight to parseInt) parse it first and pass the finite non-negative
/// number through; the internal re-parse of the number is a no-op.
pub(crate) fn validate_deck_addition(
    conn: &Connection,
    user_id: i64,
    card_id: &Value,
    new_qty: f64,
) -> Result<Result<(), String>, WriteError> {
    // const qty = parseInt(newQty, 10);
    let qty_str = js_to_string(Some(&json_num(new_qty)));
    let qty = match js_parse_int(&qty_str) {
        Some(q) if q >= 0 => q,
        _ => return Ok(Err("Invalid quantity".to_string())),
    };
    let Some(card) = get_row_map(
        conn,
        "SELECT id, name, supertype, subtypes FROM card_cache WHERE id = ?1",
        &[json_to_sql_value(card_id)],
    )?
    else {
        return Ok(Err("Card not found".to_string()));
    };
    let name = card.get("name").cloned().unwrap_or(Value::Null);
    let owned_row = get_row_map(
        conn,
        &format!(
            "SELECT COALESCE(SUM(c.quantity), 0) AS owned
             FROM collection c
             JOIN card_cache owned_cc ON owned_cc.id = c.card_id
             WHERE c.user_id = ?1 AND c.quantity > 0
               AND {} = LOWER(TRIM(?2))",
            sql_card_key("owned_cc")
        ),
        &[SqlValue::Integer(user_id), json_to_sql_value(&name)],
    )?;
    let owned: Value = owned_row
        .and_then(|r| r.get("owned").cloned())
        .unwrap_or(Value::from(0));
    let owned_num = js_to_number(Some(&owned));
    if (qty as f64) > owned_num {
        let unit = if owned.as_f64() == Some(1.0) {
            "copy"
        } else {
            "copies"
        };
        let owned_display = js_to_string(Some(&owned));
        return Ok(Err(format!(
            "You only own {owned_display} {unit} of {}.",
            js_to_string(Some(&name))
        )));
    }
    if !is_basic_land(&card) && qty > 4 {
        return Ok(Err(format!(
            "Cannot have more than 4 copies of {}.",
            js_to_string(Some(&name))
        )));
    }
    Ok(Ok(()))
}

/// How `apply_quantity` lands the new deck quantity: collapse every
/// identity-equivalent rows into one, or insert a fresh row for the exact
/// printing (when the deck holds no equivalent yet).
#[derive(Clone, Copy, PartialEq, Eq)]
enum QuantityWrite {
    CollapseEquivalents,
    InsertFresh,
}

/// A deck row's identity-collapse context: the deck/user being rewritten
/// plus the two card-identity join keys the canonical matching uses.
struct DeckRewrite {
    deck_id: i64,
    user_id: i64,
    existing_key: String,
    target_key: String,
}

impl DeckRewrite {
    /// The deck row that already carries this game card (preferring the
    /// exact printing), if any.
    fn find_equivalent(
        &self,
        conn: &Connection,
        row_card_id: &Value,
    ) -> Result<Option<Value>, WriteError> {
        let ek = &self.existing_key;
        let tk = &self.target_key;
        Ok(get_row_map(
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
                json_to_sql_value(row_card_id),
                SqlValue::Integer(self.deck_id),
                json_to_sql_value(row_card_id),
            ],
        )?
        .and_then(|r| r.get("card_id").cloned()))
    }

    /// Current deck quantity across every printing equivalent to `effective`.
    fn current_quantity(&self, conn: &Connection, effective: &Value) -> Result<f64, WriteError> {
        let ek = &self.existing_key;
        let tk = &self.target_key;
        Ok(get_row_map(
            conn,
            &format!(
                "SELECT COALESCE(SUM(dc.quantity), 0) AS quantity
                 FROM deck_cards dc
                 JOIN card_cache existing_cc ON existing_cc.id = dc.card_id
                 JOIN card_cache target_cc ON target_cc.id = ?1
                 WHERE dc.deck_id = ?2
                   AND {ek} = {tk}"
            ),
            &[
                json_to_sql_value(effective),
                SqlValue::Integer(self.deck_id),
            ],
        )?
        .as_ref()
        .map_or(0.0, |e| js_to_number(e.get("quantity"))))
    }

    /// Write the new quantity (collapsing equivalent rows or inserting),
    /// guarded by the deck still being checked in. `Ok(Err(409))` is what
    /// the caller returns when the guard matched no row.
    fn apply_quantity(
        &self,
        conn: &Connection,
        effective: &Value,
        new_qty: f64,
        mode: QuantityWrite,
    ) -> Result<Result<(), Response>, WriteError> {
        let conflict = json_error(
            StatusCode::CONFLICT,
            "The deck was checked out before all selected cards could be added.",
        );
        // Each branch guards on its own write's row count only. The
        // collapse branch's zero-row DELETE must never feed the
        // checked-out guard: a deck that already holds exactly one
        // equivalent row updates fine and deletes nothing, which would
        // otherwise look like a lost check-in race.
        let guarded_write_applied = if mode == QuantityWrite::CollapseEquivalents {
            self.collapse_into_single_row(conn, effective, new_qty)?
        } else {
            self.insert_guarded(conn, effective, new_qty)?
        };
        if !guarded_write_applied {
            return Ok(Err(conflict));
        }
        Ok(Ok(()))
    }

    /// Collapse legacy alt-printing rows of this game card into the one
    /// row that carries the new quantity, then drop the zeros. Returns
    /// `false` only when the checked-in guard matched no row (the UPDATE);
    /// the DELETE's row count is intentionally ignored.
    fn collapse_into_single_row(
        &self,
        conn: &Connection,
        effective: &Value,
        new_qty: f64,
    ) -> Result<bool, WriteError> {
        let ek = &self.existing_key;
        let tk = &self.target_key;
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
            rusqlite::params_from_iter(vec![
                json_to_sql_value(effective),
                json_to_sql(Some(&json_num(new_qty)))?,
                SqlValue::Integer(self.deck_id),
                SqlValue::Integer(self.user_id),
                json_to_sql_value(effective),
            ]),
        )?;
        if updated == 0 {
            return Ok(false);
        }
        conn.execute(
            "DELETE FROM deck_cards WHERE deck_id = ? AND quantity <= 0",
            rusqlite::params_from_iter(vec![SqlValue::Integer(self.deck_id)]),
        )?;
        Ok(true)
    }

    /// Insert a fresh deck row, guarded by the deck still being checked
    /// in. Returns `false` when the guard matched no row.
    fn insert_guarded(
        &self,
        conn: &Connection,
        effective: &Value,
        new_qty: f64,
    ) -> Result<bool, WriteError> {
        let inserted = conn.execute(
            "INSERT INTO deck_cards (deck_id, card_id, quantity)
             SELECT ?1, ?2, ?3
             WHERE EXISTS (
               SELECT 1 FROM decks guarded_deck
               WHERE guarded_deck.id = ?4
                 AND guarded_deck.user_id = ?5
                 AND guarded_deck.checked_out = 0
             )",
            rusqlite::params_from_iter(vec![
                SqlValue::Integer(self.deck_id),
                json_to_sql_value(effective),
                json_to_sql(Some(&json_num(new_qty)))?,
                SqlValue::Integer(self.deck_id),
                SqlValue::Integer(self.user_id),
            ]),
        )?;
        Ok(inserted != 0)
    }
}

async fn bulk_add_to_deck(
    pool: &Arc<DbPool>,
    user_id: i64,
    value: Option<&Value>,
    id_params: &[SqlValue],
    ph: &str,
) -> Result<Response, WriteError> {
    // const deckId = parseInt(value, 10); if (!deckId) 400
    let deck_id = match js_parse_int_v(value) {
        Some(d) if d != 0 => d,
        _ => return Ok(json_error(StatusCode::BAD_REQUEST, "Invalid deck_id")),
    };
    let conn = pool.get_async().await?;
    if let Some(reply) = guard_checked_in_deck(&conn, deck_id, user_id)? {
        return Ok(reply);
    }
    let rows = selected_collection_rows(&conn, id_params, ph, user_id)?;

    let ek = sql_card_key("existing_cc");
    let tk = sql_card_key("target_cc");
    let rewrite = DeckRewrite {
        deck_id,
        user_id,
        existing_key: ek,
        target_key: tk,
    };

    let mut added: f64 = 0.0;
    let mut rejected: Vec<String> = Vec::new();
    for row in &rows {
        let row_card_id = row.get("card_id").cloned().unwrap_or(Value::Null);
        let equivalent = rewrite.find_equivalent(&conn, &row_card_id)?;
        let effective = equivalent.clone().unwrap_or_else(|| row_card_id.clone());

        let current = rewrite.current_quantity(&conn, &effective)?;
        let total_qty = js_to_number(row.get("total_qty"));
        let new_qty = current + total_qty;

        if let Err(msg) = validate_deck_addition(&conn, user_id, &effective, new_qty)? {
            rejected.push(msg);
            continue;
        }

        let mode = match equivalent {
            Some(_) => QuantityWrite::CollapseEquivalents,
            None => QuantityWrite::InsertFresh,
        };
        if let Err(conflict) = rewrite.apply_quantity(&conn, &effective, new_qty, mode)? {
            return Ok(conflict);
        }
        added += total_qty;
    }

    let added_display = js_to_string(Some(&json_num(added)));
    let msg = if rejected.is_empty() {
        format!("Added {added_display} card(s) to deck")
    } else if added > 0.0 {
        format!("Added {added_display} card(s). {}", rejected[0])
    } else {
        rejected[0].clone()
    };
    Ok(json_response(
        StatusCode::OK,
        &json!({ "message": msg, "affected": json_num(added), "rejected": rejected.len() }),
    ))
}

/// Node's deck-existence and check-in guards for bulk add-to-deck.
/// `Ok(Some(reply))` is the 404/409 the caller must return.
fn guard_checked_in_deck(
    conn: &Connection,
    deck_id: i64,
    user_id: i64,
) -> Result<Option<Response>, WriteError> {
    let deck = get_row_map(
        conn,
        "SELECT id, checked_out FROM decks WHERE id = ? AND user_id = ?",
        &[SqlValue::Integer(deck_id), SqlValue::Integer(user_id)],
    )?;
    Ok(match deck {
        None => Some(json_error(StatusCode::NOT_FOUND, "Deck not found")),
        Some(deck) if tr(deck.get("checked_out")) => Some(json_error(
            StatusCode::CONFLICT,
            "Check this deck in before changing its cards.",
        )),
        Some(_) => None,
    })
}

/// The selected collection rows grouped by game-card identity (Node's
/// `SELECT MIN(card_id), SUM(quantity) ... GROUP BY` on the card key).
fn selected_collection_rows(
    conn: &Connection,
    id_params: &[SqlValue],
    ph: &str,
    user_id: i64,
) -> Result<Vec<Map<String, Value>>, WriteError> {
    let mut params: Vec<SqlValue> = id_params.to_vec();
    params.push(SqlValue::Integer(user_id));
    get_rows_map(
        conn,
        &format!(
            "SELECT MIN(c.card_id) AS card_id, SUM(c.quantity) AS total_qty
             FROM collection c
             JOIN card_cache selected_cc ON selected_cc.id = c.card_id
             WHERE c.id IN ({ph}) AND c.user_id = ? AND c.quantity > 0
             GROUP BY {}",
            sql_card_key("selected_cc")
        ),
        &params,
    )
}

#[cfg(test)]
mod deck_rewrite_tests {
    //! LANE-18 review regression: `apply_quantity` must guard ONLY on the
    //! branch's own guarded write. The collapse branch's zero-row cleanup
    //! DELETE must never feed the checked-out 409 guard — in the Node base
    //! the guard looks at the UPDATE alone. Red before the fix: bulk
    //! add-to-deck on a deck that already holds exactly one equivalent row
    //! (UPDATE touches 1 row, DELETE removes 0) returned 409 "The deck was
    //! checked out…" and rolled back a valid add.

    use super::*;
    use rusqlite::Connection;

    fn setup() -> Connection {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        conn.execute_batch(
            "CREATE TABLE decks (id INTEGER PRIMARY KEY, user_id INTEGER, checked_out INTEGER);
             CREATE TABLE card_cache (id INTEGER PRIMARY KEY, name TEXT, supertype TEXT, subtypes TEXT);
             CREATE TABLE deck_cards (deck_id INTEGER, card_id INTEGER, quantity REAL);
             INSERT INTO decks VALUES (1, 42, 0);
             INSERT INTO decks VALUES (2, 42, 1);
             INSERT INTO card_cache (id, name) VALUES (10, 'Lightning Bolt');
             INSERT INTO card_cache (id, name) VALUES (11, 'lightning bolt ');
             INSERT INTO card_cache (id, name) VALUES (20, 'Counterspell');",
        )
        .expect("schema");
        conn
    }

    fn setup_checked_out() -> Connection {
        let conn = setup();
        conn.execute("UPDATE decks SET checked_out = 1 WHERE id = 1", [])
            .expect("check out deck");
        conn
    }

    fn rewrite() -> DeckRewrite {
        DeckRewrite {
            deck_id: 1,
            user_id: 42,
            existing_key: sql_card_key("existing_cc"),
            target_key: sql_card_key("target_cc"),
        }
    }

    fn deck_rows(conn: &Connection, deck_id: i64) -> Vec<(i64, f64)> {
        get_rows_map(
            conn,
            "SELECT card_id, quantity FROM deck_cards WHERE deck_id = ?1 ORDER BY card_id",
            &[SqlValue::Integer(deck_id)],
        )
        .expect("query rows")
        .iter()
        .map(|r| {
            (
                js_to_number(r.get("card_id")) as i64,
                js_to_number(r.get("quantity")),
            )
        })
        .collect()
    }

    #[test]
    fn collapse_with_single_existing_row_is_not_a_conflict() {
        // The reviewed regression: deck already has exactly one equivalent
        // row, so the guarded UPDATE applies and the zero-row DELETE removes
        // nothing. Base behaviour is a successful add, not a 409.
        let conn = setup();
        conn.execute("INSERT INTO deck_cards VALUES (1, 10, 2)", [])
            .expect("seed row");
        let out = rewrite()
            .apply_quantity(&conn, &json!(10), 5.0, QuantityWrite::CollapseEquivalents)
            .expect("no sql error");
        assert!(out.is_ok(), "single-row bulk add must succeed, got 409");
        assert_eq!(deck_rows(&conn, 1), vec![(10, 5.0)]);
    }

    #[test]
    fn collapse_of_alt_printing_rows_keeps_new_qty_and_drops_zeros() {
        let conn = setup();
        conn.execute("INSERT INTO deck_cards VALUES (1, 11, 3)", [])
            .expect("seed legacy row");
        conn.execute("INSERT INTO deck_cards VALUES (1, 10, 2)", [])
            .expect("seed exact row");
        let out = rewrite()
            .apply_quantity(&conn, &json!(10), 9.0, QuantityWrite::CollapseEquivalents)
            .expect("no sql error");
        assert!(out.is_ok(), "multi-row collapse must succeed");
        // The legacy row is zeroed then deleted; the exact row carries the
        // new quantity. DELETE's count must not influence the guard.
        assert_eq!(deck_rows(&conn, 1), vec![(10, 9.0)]);
    }

    #[test]
    fn collapse_on_checked_out_deck_conflicts_and_writes_nothing() {
        let conn = setup_checked_out();
        conn.execute("INSERT INTO deck_cards VALUES (1, 10, 2)", [])
            .expect("seed row");
        let out = rewrite()
            .apply_quantity(&conn, &json!(10), 5.0, QuantityWrite::CollapseEquivalents)
            .expect("no sql error");
        let conflict = out.expect_err("checked-out collapse must conflict");
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        assert_eq!(deck_rows(&conn, 1), vec![(10, 2.0)]);
    }

    #[test]
    fn insert_branch_on_checked_out_deck_conflicts() {
        let conn = setup_checked_out();
        let out = rewrite()
            .apply_quantity(&conn, &json!(20), 4.0, QuantityWrite::InsertFresh)
            .expect("no sql error");
        let conflict = out.expect_err("checked-out insert must conflict");
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        assert_eq!(deck_rows(&conn, 1), []);
    }

    #[test]
    fn insert_branch_adds_a_new_row() {
        let conn = setup();
        let out = rewrite()
            .apply_quantity(&conn, &json!(20), 4.0, QuantityWrite::InsertFresh)
            .expect("no sql error");
        assert!(out.is_ok(), "fresh insert must succeed");
        assert_eq!(deck_rows(&conn, 1), vec![(20, 4.0)]);
    }
}
