use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::card_cache::cache_normalized_cards;
use crate::collection_writes::{execute_add, js_falsy, js_to_string, plan_add, AddPlan};
use crate::db::DbPool;
use crate::decks_reads::{js_number, js_trim, rows_map};
use crate::precons::bulk_fetch_by_identifier;
use crate::AppState;
use rusqlite::types::Value as SqlValue;

use super::client::{
    body_keys, js_num_json, number_or_zero, order_array, order_lines, order_number_matches, pick,
    to_str_or_empty, IncludeExtras, LINE_KEYS, MpError, OrderLine, OrderLines,
};
use super::client::order_number_shape_ok;

// ---------------------------------------------------------------------------
// Slice 2 — POST /api/marketplace/preview and POST /api/marketplace/add
// (routes/marketplaceOrders.js orderFromRequest/preview/add + the
// utils/marketplaceOrders.js parseOrderPayload / previewOrder /
// addOrderToCollection twins).
//
// Middleware order mirrors slice 1: express.json answers badjson 500 /
// oversize 413 BEFORE auth; authenticate (API keys GET-only → 403 here)
// then the handler arms. Node's global invalidateOnWrite bumps the stats
// generation for every authenticated non-GET after auth, so the twin calls
// stats::on_proxied_write once auth passed — before the arm checks, exactly
// like the middleware, and regardless of how the handler answers.
//
// Provider legs: the Scryfall bulk resolver, cacheCards and plan_add
// `Forward` all replay the WHOLE untouched POST to Node while nothing local
// has been written (precons/secret-lair policy) — Node owns the axios
// message shapes and the mid-add hydration path.
// ---------------------------------------------------------------------------

pub(super) const MP_SOURCES: [&str; 1] = ["manapool"];
/// utils VALID_CONDITIONS — the add path's OWN grade whitelist (the per-line
/// grade must pass it too, else the order-level default wins).
const MP_VALID_CONDITIONS: [&str; 5] = [
    "Near Mint",
    "Lightly Played",
    "Moderately Played",
    "Heavily Played",
    "Damaged",
];
const MP_NO_USABLE_LINES_MSG: &str =
    "The order response did not include any usable line items.";
pub(super) const MP_NOT_CONNECTED_MSG: &str = "ManaPool is not configured or is turned off";

/// parseOrderPayload output (key order = the Node object literal).
#[derive(Debug)]
pub struct ParsedOrder {
    pub number: Value,
    pub placed_at: Value,
    pub status: Value,
    pub currency: Value,
    pub total_cents: Value,
    pub lines: OrderLines,
}

impl ParsedOrder {
    /// The `{ ...out.parsed }` half of the preview response (and the
    /// `order:{number,lineCount}` pick for add).
    pub(super) fn to_json(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("number".into(), self.number.clone());
        m.insert("placedAt".into(), self.placed_at.clone());
        m.insert("status".into(), self.status.clone());
        m.insert("currency".into(), self.currency.clone());
        m.insert("total_cents".into(), self.total_cents.clone());
        m.insert(
            "lines".into(),
            Value::Array(self.lines.lines.iter().map(|l| l.to_json()).collect()),
        );
        m.insert("lineCount".into(), json!(self.lines.lines.len() as i64));
        m
    }
}

/// parseOrderPayload twin. Error = the 422 'no usable line items' throw
/// (status + observedKeys ride on MpError exactly like the unit tests read
/// err.status / err.observedKeys).
pub fn parse_order_payload(
    body: &Value,
    want_number: &str,
    include_extras: bool,
) -> Result<ParsedOrder, MpError> {
    let list = order_array(body);
    // direct: a plain object carrying a NON-EMPTY line array under any
    // LINE_KEYS name (no every-object gate here — orderLines applies that).
    let direct = body.is_object()
        && LINE_KEYS.iter().any(|k| matches!(body.get(k), Some(Value::Array(a)) if !a.is_empty()));
    let mut order: Option<Value> = None;
    if direct {
        order = Some(body.clone());
    } else if body.is_object() {
        // body.order && typeof body.order === 'object' — arrays are objects.
        if let Some(o) = body.get("order") {
            if !o.is_null() && (o.is_object() || o.is_array()) {
                order = Some(o.clone());
            }
        }
    }
    if order.is_none() && !list.is_empty() {
        let num = js_trim(want_number);
        order = list
            .iter()
            .find(|o| order_number_matches(o, num))
            .cloned()
            .or_else(|| if num.is_empty() { list.first().cloned() } else { None });
    }
    let Some(order) = order else {
        return Err(MpError {
            status: Some(422),
            message: MP_NO_USABLE_LINES_MSG.to_string(),
            list_unavailable: false,
            observed_keys: Some(body_keys(body)),
        });
    };
    // The JS entry point carries the truthy bool; the fold is enum-driven.
    let lines = order_lines(&order, IncludeExtras::from_js_truthy(include_extras));
    // number: String(pick(order, [...]) ?? wantNumber ?? '').trim() || null
    let number_s = js_trim(
        &pick(Some(&order), &["number", "orderNumber", "order_number", "id", "orderId"])
            .map(|v| js_to_string(Some(&v)))
            .unwrap_or_else(|| want_number.to_string()),
    )
    .to_string();
    let falsy_pick = |names: &[&str]| -> Value {
        pick(Some(&order), names).filter(|v| !js_falsy(Some(v))).unwrap_or(Value::Null)
    };
    let placed_at =
        falsy_pick(&["created", "createdAt", "created_at", "date", "placedAt", "orderDate"]);
    let status =
        falsy_pick(&["status", "orderStatus", "fulfillmentStatus", "fulfillment_status"]);
    let currency = falsy_pick(&["currency", "currencySymbol"]);
    let total_cents = pick(Some(&order), &["total_cents", "totalCents", "total", "orderTotal"])
        .or_else(|| {
            order
                .get("payment")
                .and_then(|p| pick(Some(p), &["total_cents", "subtotal_cents"]))
        })
        .unwrap_or(Value::Null);
    Ok(ParsedOrder {
        number: if number_s.is_empty() { Value::Null } else { Value::String(number_s) },
        placed_at,
        status,
        currency,
        total_cents,
        lines,
    })
}

/// The card-line uniq fold shared by previewOrder and addOrderToCollection:
/// sealed/junk lines never enter, first cardKey wins, dups ADD quantity.
/// The add path's key builder calls `.toLowerCase()` directly on a truthy
/// scryfall_id — a NUMBER id is a V8 TypeError in Node (500 through the
/// route catch); the message is returned in `Err` so the route can replay
/// byte-exactly. previewOrder wraps String() first and never hits it.
fn build_uniq(lines: &OrderLines, add_path: bool) -> Result<Vec<OrderLine>, String> {
    let mut uniq: Vec<OrderLine> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    for l in &lines.lines {
        if l.sealed || l.junk {
            continue;
        }
        let key = if !js_falsy(Some(&l.scryfall_id)) {
            if add_path && !l.scryfall_id.is_string() {
                return Err("l.scryfall_id.toLowerCase is not a function".to_string());
            }
            format!("i:{}", js_to_string(Some(&l.scryfall_id)).to_lowercase())
        } else {
            format!(
                "n:{}|{}|{}|{}",
                l.name.to_lowercase(),
                to_str_or_empty(Some(&l.set_code)).to_lowercase(),
                to_str_or_empty(Some(&l.number)).to_lowercase(),
                if l.is_foil { "f" } else { "n" }
            )
        };
        match keys.iter().position(|k| *k == key) {
            Some(i) => uniq[i].quantity += l.quantity,
            None => {
                keys.push(key);
                uniq.push(l.clone());
            }
        }
    }
    Ok(uniq)
}

/// The bulkFetchByIdentifier request rows (the _line back-pointer stays in
/// Rust as the uniq index the resolver echoes back through pairs.0).
fn bulk_rows(uniq: &[OrderLine]) -> Vec<Map<String, Value>> {
    uniq.iter()
        .map(|l| {
            let mut m = Map::new();
            if !js_falsy(Some(&l.scryfall_id)) {
                m.insert("id".into(), l.scryfall_id.clone());
            }
            if !js_falsy(Some(&l.set_code)) {
                m.insert("set_id".into(), l.set_code.clone());
            }
            if !js_falsy(Some(&l.number)) {
                m.insert("number".into(), l.number.clone());
            }
            if !l.name.is_empty() {
                m.insert("name".into(), Value::String(l.name.clone()));
            }
            m
        })
        .collect()
}

fn blank_line() -> OrderLine {
    // `(p.row && p.row._line) || {}` — unreachable here (pairs indexes always
    // hit uniq) but the fold shape must not panic if the resolver drifts.
    OrderLine {
        name: String::new(),
        set_code: Value::Null,
        number: Value::Null,
        scryfall_id: Value::Null,
        tcgplayer_product_id: Value::Null,
        quantity: 0.0,
        price_cents: Value::Null,
        is_foil: false,
        condition: String::new(),
        year: Value::Null,
        sealed: false,
        junk: false,
    }
}

fn js_num_truthy(x: f64) -> Value {
    if js_falsy(Some(&Value::from(x))) {
        js_num_json(1.0)
    } else {
        js_num_json(x)
    }
}

/// JS `v || undefined` on a Value: falsy (null, '', 0, false) reads nothing.
fn val_or_none(v: &Value) -> Option<Value> {
    if js_falsy(Some(v)) {
        None
    } else {
        Some(v.clone())
    }
}

/// previewOrder twin. Err(()) = replay the whole POST to Node (scryfall
/// client failure, cacheCards DB failure, or the owned-counts DB failure).
/// The connection is opened only AFTER the scryfall await (rusqlite guards
/// are not Send — same discipline the slice-1 handlers follow).
/// M5 (REVIEW): the checkout and every query after it run on the blocking
/// pool (iter-70/82/83 shape) — pool.get() parks on the live-cap Condvar,
/// which must never happen on a runtime worker. The last await (scryfall
/// bulk fetch) precedes the hop; nothing after it awaits.
pub(super) async fn preview_fold(
    st: &AppState,
    pool: &std::sync::Arc<DbPool>,
    user_id: i64,
    lines: &OrderLines,
    include_extras: bool,
) -> Result<Map<String, Value>, String> {
    if lines.lines.is_empty() {
        // Node's early answer — deliberately MISSING totalCopies,
        // extrasIncluded and price_cents (the object literal stops at
        // sealedCount; the route spread never adds them back).
        let mut m = Map::new();
        m.insert("cards".into(), json!([]));
        m.insert("totalListed".into(), json!(0));
        m.insert("resolvedCount".into(), json!(0));
        m.insert("unresolved".into(), json!(0));
        m.insert("extras".into(), json!(0));
        m.insert("sealedCount".into(), json!(0));
        return Ok(m);
    }
    let uniq = build_uniq(lines, false)?;
    let rows = bulk_rows(&uniq);
    let bulk = if rows.is_empty() {
        crate::precons::BulkOut { cards: Vec::new(), pairs: Vec::new(), not_found: 0 }
    } else {
        match bulk_fetch_by_identifier(st, &rows).await {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("marketplace preview: scryfall bulk fetch failed ({e}); forwarding to Node");
                return Err(e);
            }
        }
    };
    let pool = pool.clone();
    let lines = lines.clone();
    let hop = tokio::task::spawn_blocking(move || -> Result<Map<String, Value>, String> {
        let mut m = Map::new();
        let conn = match pool.get() {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("marketplace preview: cannot open connection");
                return Err(e.to_string());
            }
        };
    if !bulk.cards.is_empty() {
        let fresh: Vec<Map<String, Value>> =
            bulk.cards.iter().filter_map(|c| c.as_object().cloned()).collect();
        if let Err(e) = cache_normalized_cards(&conn, &fresh) {
            tracing::error!("marketplace preview: cacheCards failed: {e}; forwarding to Node");
            return Err(e.to_string());
        }
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut resolved: Vec<Map<String, Value>> = Vec::new();
    for (idx, card) in &bulk.pairs {
        let idv = card.get("id");
        // if (!card || !card.id || seen.has(card.id)) continue
        if idv.map(|v| js_falsy(Some(v))).unwrap_or(true) {
            continue;
        }
        if !seen.insert(js_to_string(idv)) {
            continue;
        }
        let def = blank_line();
        let line = uniq.get(*idx).unwrap_or(&def);
        let mut r = Map::new();
        r.insert("card_id".into(), idv.cloned().unwrap_or(Value::Null));
        r.insert(
            "name".into(),
            card.get("name")
                .filter(|v| !js_falsy(Some(v)))
                .cloned()
                .or_else(|| {
                    if line.name.is_empty() {
                        None
                    } else {
                        Some(Value::String(line.name.clone()))
                    }
                })
                .unwrap_or_else(|| Value::String(String::new())),
        );
        r.insert(
            "image_url".into(),
            card.get("image_url").filter(|v| !js_falsy(Some(v))).cloned().unwrap_or(Value::Null),
        );
        r.insert(
            "set_code".into(),
            card
                .get("set_id")
                .and_then(val_or_none)
                .or_else(|| val_or_none(&line.set_code))
                .unwrap_or(Value::Null),
        );
        r.insert(
            "number".into(),
            match card.get("number") {
                Some(v) if !v.is_null() => Value::String(js_to_string(Some(v))),
                _ => val_or_none(&line.number).unwrap_or(Value::Null),
            },
        );
        r.insert("quantity".into(), js_num_truthy(line.quantity));
        r.insert("is_foil".into(), json!(line.is_foil));
        r.insert(
            "condition".into(),
            if line.condition.is_empty() {
                Value::Null
            } else {
                Value::String(line.condition.clone())
            },
        );
        r.insert(
            "price_cents".into(),
            if line.price_cents.is_null() { Value::Null } else { line.price_cents.clone() },
        );
        r.insert("matched".into(), json!(true));
        resolved.push(r);
    }
    let resolved_count = resolved.len();
    // ownedCountForCards: SUM(quantity) grouped per card_id, THIS user only;
    // case-insensitive key Map, Number(qty) || 0.
    if user_id != 0 && !resolved.is_empty() {
        let ids: Vec<String> = resolved
            .iter()
            .map(|r| r.get("card_id").cloned().unwrap_or(Value::Null))
            .filter(|v| !js_falsy(Some(v)))
            .map(|v| js_to_string(Some(&v)))
            .collect();
        if !ids.is_empty() {
            let placeholders: Vec<String> =
                (1..=ids.len()).map(|i| format!("?{}", i + 1)).collect();
            let sql = format!(
                "SELECT card_id, SUM(quantity) AS qty FROM collection WHERE user_id = ? AND card_id IN ({}) GROUP BY card_id",
                placeholders.join(",")
            );
            let mut params: Vec<SqlValue> = vec![SqlValue::Integer(user_id)];
            params.extend(ids.iter().map(|s| SqlValue::Text(s.clone())));
            let owned_rows = match rows_map(&conn, &sql, &params) {
                Ok(rows) => rows,
                Err(e) => {
                    tracing::error!("marketplace preview: owned-count query failed: {e}; forwarding to Node");
                    return Err(e.to_string());
                }
            };
            let mut owned: Vec<(String, f64)> = Vec::new();
            for r in owned_rows {
                let key = js_to_string(r.get("card_id")).to_lowercase();
                let q = number_or_zero(r.get("qty"));
                match owned.iter_mut().find(|(k, _)| *k == key) {
                    Some(slot) => slot.1 = q,
                    None => owned.push((key, q)),
                }
            }
            for r in resolved.iter_mut() {
                let key = js_to_string(r.get("card_id")).to_lowercase();
                let o = owned.iter().find(|(k, _)| *k == key).map(|(_, v)| *v).unwrap_or(0.0);
                r.insert("owned".into(), js_num_json(o));
            }
        }
    }
    let extras_held = lines.extras as f64;
    let total_copies: f64 =
        uniq.iter().fold(0.0, |n, l| n + (if js_falsy(Some(&Value::from(l.quantity))) { 1.0 } else { l.quantity }));
    let cents: f64 = lines.lines.iter().fold(0.0, |n, l| {
        if l.price_cents.is_null() {
            n
        } else {
            n + js_number(Some(&l.price_cents))
                * (if js_falsy(Some(&Value::from(l.quantity))) { 1.0 } else { l.quantity })
        }
    });
    m.insert(
        "cards".into(),
        Value::Array(resolved.into_iter().map(Value::Object).collect()),
    );
    m.insert("totalListed".into(), js_num_json(uniq.len() as f64 + extras_held));
    m.insert("totalCopies".into(), js_num_json(total_copies));
    m.insert("resolvedCount".into(), json!(resolved_count as i64));
    m.insert("unresolved".into(), json!(bulk.not_found));
    m.insert("extras".into(), js_num_json(extras_held));
    m.insert("sealedCount".into(), js_num_json(extras_held));
    m.insert("extrasIncluded".into(), json!(include_extras));
    m.insert(
        "price_cents".into(),
        if cents == 0.0 || cents.is_nan() { Value::Null } else { js_num_json(cents) },
    );
        Ok(m)
    });
    hop.await.map_err(|e| {
        tracing::error!(error = %e, "marketplace preview: blocking hop panicked");
        "Could not resolve the order lines".to_string()
    })?
}

/// Number((Number(cents)/100).toFixed(2)) — toFixed rounds HALF-AWAY-FROM-
/// ZERO on the exact double value; {:.2} is banker's rounding and would
/// diverge on exact x.xx5 doubles (which DO occur: 12.5 cents = 0.125).
pub fn js_tofixed2_number(x: f64) -> f64 {
    if x.is_nan() {
        return f64::NAN;
    }
    if x >= 0.0 {
        (x * 100.0 + 0.5).floor() / 100.0
    } else {
        -((-x * 100.0 + 0.5).floor() / 100.0)
    }
}

#[derive(Clone)]
struct AddPlanEntry {
    card_id: Value,
    quantity: f64,
    printing: String,
    purchase_price: Option<f64>,
    condition: String,
}

pub(super) struct AddResult {
    pub(super) added: f64,
    pub(super) failed: Vec<Value>,
    pub(super) resolved: usize,
    pub(super) total_listed: f64,
    pub(super) unresolved: i64,
}

pub(super) enum AddErr {
    /// Node-free pre-pass found cards whose hydration leg (getCardById /
    /// getPrintingInLang) needs the network, which cannot run on the
    /// blocking hop. Nothing was written. The async leg resolves each
    /// payload via `plan_add_standalone`, then reruns the real hop.
    HydrateFirst(Vec<(usize, Map<String, Value>)>),
    /// Whole-request replay (scryfall leg, cache DB failure, plan Forward).
    /// `Some(message)` = a throw Node's route catch would answer as
    /// `500 {error: message}` (the Node-free leg answers it natively);
    /// `None` = a plan_add hydration leg only Node can run.
    Replay(Option<String>),
    /// addOrderToCollection threw — route answers status||500 with this
    /// message (the numeric-scryfall_id TypeError today).
    Boom(String),
}

/// Node-free pre-pass result for one hydration-needing payload, resolved by
/// the worker leg (`plan_add_standalone`) and carried into the real hop.
enum ResolvedAdd {
    Ready(AddPlan),
    Reject(String),
}

/// addOrderToCollection twin. Groups are filed through the shared
/// plan_add/execute_add pair exactly like the Secret Lair path, with the
/// marketplace per-card fields (quantity, purchase_price, condition,
/// printing) overriding the shared defaults; `added` counts COPIES via the
/// per-card qty map, not rows.
pub(super) async fn add_fold(
    st: &AppState,
    pool: &std::sync::Arc<DbPool>,
    user_id: i64,
    lines: &OrderLines,
    body: &Map<String, Value>,
) -> Result<AddResult, AddErr> {
    if lines.lines.is_empty() {
        // { added: 0, failed: [], resolved: 0, totalListed: 0, unresolved: 0 }
        return Ok(AddResult {
            added: 0.0,
            failed: Vec::new(),
            resolved: 0,
            total_listed: 0.0,
            unresolved: 0,
        });
    }
    let cond = match body.get("condition") {
        Some(Value::String(s)) if MP_VALID_CONDITIONS.contains(&s.as_str()) => s.clone(),
        _ => "Near Mint".to_string(),
    };
    let copies_raw = js_number(body.get("copies"));
    // Number(copies) || 1 — NaN/0 fall to 1, Infinity stays Infinity and
    // clamps to 500 through Math.min (is_finite would wrongly clamp it to 1).
    let copies_base = if copies_raw.is_nan() || copies_raw == 0.0 { 1.0 } else { copies_raw };
    let mult = copies_base.min(500.0).max(1.0);
    let uniq = build_uniq(lines, true).map_err(AddErr::Boom)?;
    let rows = bulk_rows(&uniq);
    let bulk = if rows.is_empty() {
        crate::precons::BulkOut { cards: Vec::new(), pairs: Vec::new(), not_found: 0 }
    } else {
        match bulk_fetch_by_identifier(st, &rows).await {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("marketplace add: scryfall bulk fetch failed ({e}); forwarding to Node");
                return Err(AddErr::Replay(Some(e)));
            }
        }
    };
    // M5 (REVIEW): the checkout and every query after it run on the blocking
    // pool (iter-70/82/83 shape) — pool.get() parks on the live-cap Condvar,
    // which must never happen on a runtime worker. Nothing after the scryfall
    // await above awaits; the guards stay on the blocking thread. The hop is
    // a factory: node-free instances run it once in plan-only mode first,
    // because the hydration leg (plan_add_standalone) needs the network and
    // cannot run on a blocking thread.
    use crate::collection_writes::plan_add_standalone;
    let node_free = st.cfg.node_upstream.is_empty();
    let pool_c = pool.clone();
    let lines_c = lines.clone();
    let body_c = body.clone();
    let bulk_c = bulk.clone();
    let uniq_c = uniq.clone();
    let cond_c = cond.clone();
    let run_hop = move |plan_only: bool, resolved: Vec<(usize, ResolvedAdd)>| {
        let pool = pool_c.clone();
        let lines = lines_c.clone();
        let body = body_c.clone();
        let bulk = bulk_c.clone();
        let uniq = uniq_c.clone();
        let cond = cond_c.clone();
        tokio::task::spawn_blocking(move || -> Result<Option<AddResult>, AddErr> {
    // rusqlite guards are not Send: open only after the last await point.
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("marketplace add: cannot open connection");
            return Err(AddErr::Replay(Some(e.to_string())));
        }
    };
    if !bulk.cards.is_empty() {
        let fresh: Vec<Map<String, Value>> =
            bulk.cards.iter().filter_map(|c| c.as_object().cloned()).collect();
        if let Err(e) = cache_normalized_cards(&conn, &fresh) {
            tracing::error!("marketplace add: cacheCards failed: {e}; forwarding to Node");
            return Err(AddErr::Replay(Some(e.to_string())));
        }
    }
    let mode = match body.get("printing_mode") {
        Some(Value::String(s)) if s == "foil" => "foil",
        Some(Value::String(s)) if s == "nonfoil" => "nonfoil",
        _ => "auto",
    };
    let language = body.get("language").cloned().unwrap_or_else(|| json!("English"));

    let mut seen: HashSet<String> = HashSet::new();
    let mut plan: Vec<AddPlanEntry> = Vec::new();
    for (idx, card) in &bulk.pairs {
        let idv = card.get("id");
        if idv.map(|v| js_falsy(Some(v))).unwrap_or(true) {
            continue;
        }
        if !seen.insert(js_to_string(idv)) {
            continue;
        }
        let def = blank_line();
        let line = uniq.get(*idx).unwrap_or(&def);
        let base = if js_falsy(Some(&Value::from(line.quantity))) { 1.0 } else { line.quantity };
        let quantity = (base * mult).round().max(1.0);
        let printing = match mode {
            "foil" => "Holofoil",
            "nonfoil" => "Normal",
            _ => {
                if line.is_foil {
                    "Holofoil"
                } else {
                    "Normal"
                }
            }
        }
        .to_string();
        let purchase_price = if line.price_cents.is_null() {
            None
        } else {
            Some(js_tofixed2_number(js_number(Some(&line.price_cents)) / 100.0))
        };
        let condition = if !line.condition.is_empty()
            && MP_VALID_CONDITIONS.contains(&line.condition.as_str())
        {
            line.condition.clone()
        } else {
            cond.clone()
        };
        plan.push(AddPlanEntry {
            card_id: idv.cloned().unwrap_or(Value::Null),
            quantity,
            printing,
            purchase_price,
            condition,
        });
    }
    // qtyById: Map keyed by card_id, quantity || 1 — `added` counts COPIES.
    let qty_by_id: Vec<(String, f64)> = plan
        .iter()
        .map(|p| {
            (
                js_to_string(Some(&p.card_id)),
                if js_falsy(Some(&Value::from(p.quantity))) { 1.0 } else { p.quantity },
            )
        })
        .collect();

    let mut added: f64 = 0.0;
    let mut failed: Vec<Value> = Vec::new();
    // Two bulkAddToCollection calls, Normal group first, index restarting per
    // call — exactly the Secret Lair two-pass shape (all reads before any
    // write so a mid-add Forward can replay clean).
    let mut hydrate: Vec<(usize, Map<String, Value>)> = Vec::new();
    for group in ["Normal", "Holofoil"] {
        let members: Vec<(usize, &AddPlanEntry)> =
            plan.iter().enumerate().filter(|(_, p)| p.printing == group).collect();
        if members.is_empty() {
            continue;
        }
        let mut shared = Map::new();
        shared.insert("condition".into(), Value::String(cond.clone()));
        shared.insert("printing".into(), Value::String(group.to_string()));
        shared.insert("language".into(), language.clone());
        shared.insert("stackable".into(), json!(true));
        enum Planned {
            Ready(AddPlan),
            Reject(String),
        }
        let mut planned: Vec<(usize, AddPlanEntry, Planned)> = Vec::new();
        for (index, p) in members {
            let mut merged = shared.clone();
            // bulkAddToCollection perCard overrides: ride only when neither
            // null nor '' (js_to_string rule, same convention as secret_lair).
            let overrides: [(&str, Option<Value>); 4] = [
                ("quantity", Some(js_num_json(p.quantity))),
                ("purchase_price", p.purchase_price.map(js_num_json)),
                ("condition", Some(Value::String(p.condition.clone()))),
                ("printing", Some(Value::String(p.printing.clone()))),
            ];
            for (k, v) in overrides {
                if let Some(v) = v {
                    if !v.is_null() && js_to_string(Some(&v)) != "" {
                        merged.insert(k.into(), v);
                    }
                }
            }
            merged.insert("card_id".into(), p.card_id.clone());
            match plan_add(&conn, &merged) {
                Ok(pl @ AddPlan::Ready { .. }) => planned.push((index, (*p).clone(), Planned::Ready(pl))),
                Ok(AddPlan::Reject(msg)) => planned.push((index, (*p).clone(), Planned::Reject(msg))),
                Ok(AddPlan::Forward) | Ok(AddPlan::FetchCard(_)) if node_free => {
                    // Node-free: the hydration leg hits the network (scryfall
                    // getCardById / localized printing), which a blocking
                    // thread cannot await. The plan-only pre-pass collects
                    // the payloads — nothing has been written — the worker
                    // resolves them with `plan_add_standalone`, and the real
                    // pass re-plans with the cache rows now present. A card
                    // still unresolvable in the real pass answers Node's
                    // per-card message (or the worker's not-found message).
                    if plan_only {
                        hydrate.push((index, merged.clone()));
                    } else {
                        match resolved.iter().find(|(i, _)| *i == index) {
                            Some((_, ResolvedAdd::Ready(pp))) => {
                                planned.push((index, (*p).clone(), Planned::Ready(pp.clone())))
                            }
                            Some((_, ResolvedAdd::Reject(msg))) => {
                                planned.push((index, (*p).clone(), Planned::Reject(msg.clone())))
                            }
                            None => planned.push((
                                index,
                                (*p).clone(),
                                Planned::Reject("Failed to add card".into()),
                            )),
                        }
                    }
                }
                Ok(AddPlan::Forward) | Ok(AddPlan::FetchCard(_)) => {
                    tracing::debug!("marketplace add: hydration-needing card, forwarding to Node");
                    return Err(AddErr::Replay(None));
                }
                // Non-AddCardError: Node console.errors and reports the
                // generic per-card message.
                Err(e) => {
                    tracing::error!(error = ?e, "marketplace add: plan failed");
                    planned.push((index, (*p).clone(), Planned::Reject("Failed to add card".into())));
                }
            }
        }
        if plan_only {
            // Pre-pass: planning is read-only; the write loop never runs, so
            // a hydration-needing card can replay clean after the worker
            // hydrates it.
            continue;
        }
        for (index, p, pl) in planned {
            let mut fail = |error: String, failed: &mut Vec<Value>| {
                let mut fm = Map::new();
                fm.insert("card_id".into(), p.card_id.clone());
                fm.insert("error".into(), Value::String(error));
                fm.insert("index".into(), json!(index as i64));
                failed.push(Value::Object(fm));
            };
            match pl {
                Planned::Ready(pp) => match execute_add(&conn, user_id, &pp) {
                    Ok(_) => {
                        // Node's copy-count: qtyById is keyed by the ENTRY
                        // card_id, but bulkAdd reports the INSERTED card_id —
                        // which addCardToCollection may have swapped to the
                        // localized printing. Map miss => || 1, so a
                        // localized filing counts 1 copy per row, not qty.
                        // A non-TEXT bind (or the never-built non-Ready
                        // plan) could only be a JS number/null — never ===
                        // any string entry key (JS Map strictness), so any
                        // sentinel that cannot collide is faithful and the
                        // map-miss || 1 arm covers it.
                        let key = match &pp {
                            AddPlan::Ready { card_id: SqlValue::Text(s), .. } => s.clone(),
                            _ => "\u{0}non-string-card-id".to_string(),
                        };
                        added += qty_by_id
                            .iter()
                            .find(|(k, _)| *k == key)
                            .map(|(_, v)| *v)
                            .unwrap_or(1.0);
                    }
                    Err(e) => {
                        tracing::error!(error = ?e, "marketplace add: card failed");
                        fail("Failed to add card".to_string(), &mut failed);
                    }
                },
                Planned::Reject(msg) => fail(msg, &mut failed),
            }
        }
    }
    if plan_only {
        if !hydrate.is_empty() {
            return Err(AddErr::HydrateFirst(hydrate));
        }
        return Ok(None);
    }
    let extras_held = lines.extras as f64;
    Ok(Some(AddResult {
        added,
        failed,
        resolved: plan.len(),
        total_listed: uniq.len() as f64 + extras_held,
        unresolved: bulk.not_found,
    }))
        })
    };
    // Node-free pre-pass: plan everything on the blocking pool (read-only).
    // If any card needs the network hydration leg, resolve those payloads on
    // the worker via `plan_add_standalone` (the established node-free
    // pattern — secret_lair, collection_writes) and rerun the real pass with
    // the cache rows present. Nothing is written before hydration, matching
    // Node's all-reads-before-any-write ordering.
    let mut resolved: Vec<(usize, ResolvedAdd)> = Vec::new();
    if node_free {
        match run_hop(true, Vec::new()).await {
            Ok(Ok(None)) => {}
            Ok(Ok(Some(_))) => {
                return Err(AddErr::Replay(Some("plan pre-pass wrote".into())))
            }
            Ok(Err(AddErr::HydrateFirst(list))) => {
                let Some(ap) = st.db.as_ref() else {
                    return Err(AddErr::Replay(Some("db unavailable".into())));
                };
                use crate::collection_writes::StandalonePlan;
                for (index, merged) in &list {
                    match plan_add_standalone(st, ap, merged).await {
                        Ok(StandalonePlan::Plan(pl @ AddPlan::Ready { .. })) => {
                            resolved.push((*index, ResolvedAdd::Ready(pl)));
                        }
                        Ok(StandalonePlan::Plan(AddPlan::Reject(msg))) => {
                            resolved.push((*index, ResolvedAdd::Reject(msg)));
                        }
                        Ok(StandalonePlan::NotFound(cid)) => {
                            resolved.push((*index, ResolvedAdd::Reject(format!("Card ID {cid} not found."))));
                        }
                        // Forward again after the hydration leg (fetch
                        // failed): Node's generic per-card failure message.
                        Ok(_) => {
                            resolved.push((*index, ResolvedAdd::Reject("Failed to add card".into())));
                        }
                        Err(e) => {
                            tracing::error!(error = ?e, "marketplace add: hydration leg failed");
                            resolved.push((*index, ResolvedAdd::Reject("Failed to add card".into())));
                        }
                    }
                }
            }
            Ok(Err(e)) => return Err(e),
            Err(e) => {
                tracing::error!(error = %e, "marketplace add: plan pre-pass panicked");
                return Err(AddErr::Replay(Some("Could not add the order lines".into())));
            }
        }
    }
    let hop = run_hop(false, resolved);
    let inner = hop
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "marketplace add: blocking hop panicked");
            AddErr::Replay(Some("Could not add the order lines".into()))
        })?;
    inner?.ok_or_else(|| AddErr::Replay(Some("Could not add the order lines".into())))
}

// ---------------------------------------------------------------------------
// Slice-2 handlers
// ---------------------------------------------------------------------------