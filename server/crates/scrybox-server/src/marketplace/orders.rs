use std::collections::HashSet;
use std::sync::Arc;

use rusqlite::types::Value as SqlValue;
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use tokio::task::JoinHandle;

use crate::card_cache::cache_normalized_cards;
use crate::collection_writes::plan_add_standalone;
use crate::collection_writes::StandalonePlan;
use crate::collection_writes::{execute_add, js_falsy, js_to_string, plan_add, AddPlan};
use crate::db::DbPool;
use crate::decks_reads::{js_number, js_trim, rows_map};
use crate::precons::bulk_fetch_by_identifier;
use crate::precons::BulkOut;
use crate::AppState;

use super::client::{
    body_keys, js_num_json, number_or_zero, order_array, order_lines, order_number_matches, pick,
    to_str_or_empty, IncludeExtras, MpError, OrderLine, OrderLines, LINE_KEYS,
};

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
/// utils `VALID_CONDITIONS` — the add path's OWN grade whitelist (the per-line
/// grade must pass it too, else the order-level default wins).
const MP_VALID_CONDITIONS: [&str; 5] = [
    "Near Mint",
    "Lightly Played",
    "Moderately Played",
    "Heavily Played",
    "Damaged",
];
const MP_NO_USABLE_LINES_MSG: &str = "The order response did not include any usable line items.";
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
            Value::Array(self.lines.lines.iter().map(OrderLine::to_json).collect()),
        );
        m.insert("lineCount".into(), json!(self.lines.lines.len() as i64));
        m
    }
}

/// parseOrderPayload twin. Error = the 422 'no usable line items' throw
/// (status + `observedKeys` ride on `MpError` exactly like the unit tests read
/// `err.status` / `err.observedKeys`).
///
/// Takes `impl Into<IncludeExtras>` so the JS-shaped bool call sites keep
/// compiling while Rust callers pass the variants.
pub fn parse_order_payload(
    body: &Value,
    want_number: &str,
    include_extras: impl Into<IncludeExtras>,
) -> Result<ParsedOrder, MpError> {
    let Some(order) = payload_order(body, want_number) else {
        return Err(MpError {
            status: Some(422),
            message: MP_NO_USABLE_LINES_MSG.to_string(),
            list_unavailable: false,
            observed_keys: Some(body_keys(body)),
        });
    };
    let lines = order_lines(&order, include_extras);
    // number: String(pick(order, [...]) ?? wantNumber ?? '').trim() || null
    let number_s = js_trim(
        &pick(
            Some(&order),
            &["number", "orderNumber", "order_number", "id", "orderId"],
        )
        .map_or_else(|| want_number.to_string(), |v| js_to_string(Some(&v))),
    )
    .to_string();
    let falsy_pick = |names: &[&str]| -> Value {
        pick(Some(&order), names)
            .filter(|v| !js_falsy(Some(v)))
            .unwrap_or(Value::Null)
    };
    let placed_at = falsy_pick(&[
        "created",
        "createdAt",
        "created_at",
        "date",
        "placedAt",
        "orderDate",
    ]);
    let status = falsy_pick(&[
        "status",
        "orderStatus",
        "fulfillmentStatus",
        "fulfillment_status",
    ]);
    let currency = falsy_pick(&["currency", "currencySymbol"]);
    let total_cents = pick(
        Some(&order),
        &["total_cents", "totalCents", "total", "orderTotal"],
    )
    .or_else(|| {
        order
            .get("payment")
            .and_then(|p| pick(Some(p), &["total_cents", "subtotal_cents"]))
    })
    .unwrap_or(Value::Null);
    Ok(ParsedOrder {
        number: if number_s.is_empty() {
            Value::Null
        } else {
            Value::String(number_s)
        },
        placed_at,
        status,
        currency,
        total_cents,
        lines,
    })
}

/// The order object a payload carries: a direct `LINE_KEYS` body, the
/// `body.order` object, or the list row matching the requested number (an
/// empty number takes the first row).
fn payload_order(body: &Value, want_number: &str) -> Option<Value> {
    let list = order_array(body);
    // direct: a plain object carrying a NON-EMPTY line array under any
    // LINE_KEYS name (no every-object gate here — orderLines applies that).
    let direct = body.is_object()
        && LINE_KEYS
            .iter()
            .any(|k| matches!(body.get(k), Some(Value::Array(a)) if !a.is_empty()));
    if direct {
        return Some(body.clone());
    }
    if body.is_object() {
        // body.order && typeof body.order === 'object' — arrays are objects.
        if let Some(o) = body.get("order") {
            if !o.is_null() && (o.is_object() || o.is_array()) {
                return Some(o.clone());
            }
        }
    }
    if list.is_empty() {
        return None;
    }
    let num = js_trim(want_number);
    list.iter()
        .find(|o| order_number_matches(o, num))
        .cloned()
        .or_else(|| {
            if num.is_empty() {
                list.first().cloned()
            } else {
                None
            }
        })
}

/// Which `buildUniq` caller's `cardKey` shape is in force: the add path's key
/// builder calls `.toLowerCase()` directly on a truthy `scryfall_id` — a
/// NUMBER id is a V8 `TypeError` in Node (500 through the route catch), so the
/// message is returned in `Err` and the route replays byte-exactly.
/// `previewOrder` wraps `String()` first and never hits it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UniqPath {
    Preview,
    Add,
}

/// The card-line uniq fold shared by previewOrder and `addOrderToCollection`:
/// sealed/junk lines never enter, first `cardKey` wins, dups ADD quantity.
fn build_uniq(lines: &OrderLines, path: UniqPath) -> Result<Vec<OrderLine>, String> {
    let mut uniq: Vec<OrderLine> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    for l in &lines.lines {
        if l.sealed || l.junk {
            continue;
        }
        let key = if js_falsy(Some(&l.scryfall_id)) {
            format!(
                "n:{}|{}|{}|{}",
                l.name.to_lowercase(),
                to_str_or_empty(Some(&l.set_code)).to_lowercase(),
                to_str_or_empty(Some(&l.number)).to_lowercase(),
                if l.is_foil { "f" } else { "n" }
            )
        } else {
            if path == UniqPath::Add && !l.scryfall_id.is_string() {
                return Err("l.scryfall_id.toLowerCase is not a function".to_string());
            }
            format!("i:{}", js_to_string(Some(&l.scryfall_id)).to_lowercase())
        };
        if let Some(i) = keys.iter().position(|k| *k == key) {
            uniq[i].quantity += l.quantity;
        } else {
            keys.push(key);
            uniq.push(l.clone());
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
/// pool (iter-70/82/83 shape) — `pool.get()` parks on the live-cap `Condvar`,
/// which must never happen on a runtime worker. The last await (scryfall
/// bulk fetch) precedes the hop; nothing after it awaits.
pub(super) async fn preview_fold(
    st: &AppState,
    pool: &Arc<DbPool>,
    user_id: i64,
    lines: &OrderLines,
    include_extras: IncludeExtras,
) -> Result<Map<String, Value>, String> {
    if lines.lines.is_empty() {
        // Node's early answer — deliberately MISSING totalCopies,
        // extrasIncluded and price_cents (the object literal stops at
        // sealedCount; the route spread never adds them back).
        return Ok(preview_empty_body());
    }
    let uniq = build_uniq(lines, UniqPath::Preview)?;
    let bulk = fetch_preview_bulk(st, &uniq).await?;
    let pool = Arc::clone(pool);
    let lines = lines.clone();
    let hop = tokio::task::spawn_blocking(move || -> Result<Map<String, Value>, String> {
        let conn = match pool.get() {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("marketplace preview: cannot open connection");
                return Err(e.to_string());
            }
        };
        preview_cache_bulk(&conn, &bulk)?;
        let mut resolved = preview_resolve_pairs(&bulk, &uniq);
        preview_attach_owned(&conn, user_id, &mut resolved)?;
        Ok(preview_summary(
            &resolved,
            &bulk,
            &uniq,
            &lines,
            include_extras,
        ))
    });
    hop.await.map_err(|e| {
        tracing::error!(error = %e, "marketplace preview: blocking hop panicked");
        "Could not resolve the order lines".to_string()
    })?
}

/// The early empty-lines answer (no bulk fetch, no DB touch).
fn preview_empty_body() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("cards".into(), json!([]));
    m.insert("totalListed".into(), json!(0));
    m.insert("resolvedCount".into(), json!(0));
    m.insert("unresolved".into(), json!(0));
    m.insert("extras".into(), json!(0));
    m.insert("sealedCount".into(), json!(0));
    m
}

/// The scryfall bulk leg of the preview (an `Err` = forward the whole POST).
async fn fetch_preview_bulk(st: &AppState, uniq: &[OrderLine]) -> Result<BulkOut, String> {
    let rows = bulk_rows(uniq);
    if rows.is_empty() {
        return Ok(BulkOut {
            cards: Vec::new(),
            pairs: Vec::new(),
            not_found: 0,
        });
    }
    match bulk_fetch_by_identifier(st, &rows).await {
        Ok(b) => Ok(b),
        Err(e) => {
            tracing::warn!(
                "marketplace preview: scryfall bulk fetch failed ({e}); forwarding to Node"
            );
            Err(e)
        }
    }
}

/// The `card_cache` `put_many` leg: a DB failure forwards the whole POST.
fn preview_cache_bulk(conn: &Connection, bulk: &BulkOut) -> Result<(), String> {
    if bulk.cards.is_empty() {
        return Ok(());
    }
    let fresh: Vec<Map<String, Value>> = bulk
        .cards
        .iter()
        .filter_map(|c| c.as_object().cloned())
        .collect();
    if let Err(e) = cache_normalized_cards(conn, &fresh) {
        tracing::error!("marketplace preview: cacheCards failed: {e}; forwarding to Node");
        return Err(e.to_string());
    }
    Ok(())
}

/// The resolved-card rows: first-wins per card id, line fallbacks for the
/// fields the bulk card omits.
fn preview_resolve_pairs(bulk: &BulkOut, uniq: &[OrderLine]) -> Vec<Map<String, Value>> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut resolved: Vec<Map<String, Value>> = Vec::new();
    for (idx, card) in &bulk.pairs {
        let idv = card.get("id");
        // if (!card || !card.id || seen.has(card.id)) continue
        if idv.is_none_or(|v| js_falsy(Some(v))) {
            continue;
        }
        if !seen.insert(js_to_string(idv)) {
            continue;
        }
        let def = blank_line();
        let line = uniq.get(*idx).unwrap_or(&def);
        resolved.push(preview_row(card, line, idv));
    }
    resolved
}

/// One resolved row: card fields win, the order line back-fills name,
/// set/number, quantity, foil, condition and price.
fn preview_row(
    card: &Map<String, Value>,
    line: &OrderLine,
    idv: Option<&Value>,
) -> Map<String, Value> {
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
        card.get("image_url")
            .filter(|v| !js_falsy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null),
    );
    r.insert(
        "set_code".into(),
        card.get("set_id")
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
        if line.price_cents.is_null() {
            Value::Null
        } else {
            line.price_cents.clone()
        },
    );
    r.insert("matched".into(), json!(true));
    r
}

/// `ownedCountForCards`: `SUM(quantity)` grouped per `card_id`, THIS user only;
/// case-insensitive key Map, Number(qty) || 0. A query failure forwards the
/// whole POST.
fn preview_attach_owned(
    conn: &Connection,
    user_id: i64,
    resolved: &mut [Map<String, Value>],
) -> Result<(), String> {
    if user_id == 0 || resolved.is_empty() {
        return Ok(());
    }
    let ids: Vec<String> = resolved
        .iter()
        .map(|r| r.get("card_id").cloned().unwrap_or(Value::Null))
        .filter(|v| !js_falsy(Some(v)))
        .map(|v| js_to_string(Some(&v)))
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let placeholders: Vec<String> = (1..=ids.len()).map(|i| format!("?{}", i + 1)).collect();
    let sql = format!(
        "SELECT card_id, SUM(quantity) AS qty FROM collection WHERE user_id = ? AND card_id IN ({}) GROUP BY card_id",
        placeholders.join(",")
    );
    let mut params: Vec<SqlValue> = vec![SqlValue::Integer(user_id)];
    params.extend(ids.iter().map(|s| SqlValue::Text(s.clone())));
    let owned_rows = match rows_map(conn, &sql, &params) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(
                "marketplace preview: owned-count query failed: {e}; forwarding to Node"
            );
            return Err(e.to_string());
        }
    };
    let mut owned: Vec<(String, f64)> = Vec::new();
    for r in &owned_rows {
        let key = js_to_string(r.get("card_id")).to_lowercase();
        let q = number_or_zero(r.get("qty"));
        match owned.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = q,
            None => owned.push((key, q)),
        }
    }
    for r in resolved.iter_mut() {
        let key = js_to_string(r.get("card_id")).to_lowercase();
        let o = owned
            .iter()
            .find(|(k, _)| *k == key)
            .map_or(0.0, |(_, v)| *v);
        r.insert("owned".into(), js_num_json(o));
    }
    Ok(())
}

/// The preview response body: resolved rows plus the count/total fold.
fn preview_summary(
    resolved: &[Map<String, Value>],
    bulk: &BulkOut,
    uniq: &[OrderLine],
    lines: &OrderLines,
    include_extras: IncludeExtras,
) -> Map<String, Value> {
    let extras_held = lines.extras as f64;
    let resolved_count = resolved.len();
    let total_copies: f64 = uniq.iter().fold(0.0, |n, l| {
        n + (if js_falsy(Some(&Value::from(l.quantity))) {
            1.0
        } else {
            l.quantity
        })
    });
    let cents: f64 = lines.lines.iter().fold(0.0, |n, l| {
        if l.price_cents.is_null() {
            n
        } else {
            n + js_number(Some(&l.price_cents))
                * (if js_falsy(Some(&Value::from(l.quantity))) {
                    1.0
                } else {
                    l.quantity
                })
        }
    });
    let mut m = Map::new();
    m.insert(
        "cards".into(),
        Value::Array(resolved.iter().cloned().map(Value::Object).collect()),
    );
    m.insert(
        "totalListed".into(),
        js_num_json(uniq.len() as f64 + extras_held),
    );
    m.insert("totalCopies".into(), js_num_json(total_copies));
    m.insert("resolvedCount".into(), json!(resolved_count as i64));
    m.insert("unresolved".into(), json!(bulk.not_found));
    m.insert("extras".into(), js_num_json(extras_held));
    m.insert("sealedCount".into(), js_num_json(extras_held));
    m.insert("extrasIncluded".into(), json!(include_extras.on()));
    m.insert(
        "price_cents".into(),
        if cents == 0.0 || cents.is_nan() {
            Value::Null
        } else {
            js_num_json(cents)
        },
    );
    m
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
    /// `None` = a `plan_add` hydration leg only Node can run.
    Replay(Option<String>),
    /// addOrderToCollection threw — route answers status||500 with this
    /// message (the numeric-`scryfall_id` `TypeError` today).
    Boom(String),
}

/// Node-free pre-pass result for one hydration-needing payload, resolved by
/// the worker leg (`plan_add_standalone`) and carried into the real hop.
enum ResolvedAdd {
    Ready(Box<AddPlan>),
    Reject(String),
}

/// A group member's plan verdict from the shared `plan_add` leg.
enum Planned {
    Ready(Box<AddPlan>),
    Reject(String),
}

/// Which pass of the add fold a blocking hop runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AddPass {
    /// Read-only pre-pass collecting hydration payloads; writes nothing.
    PlanOnly,
    /// The real pass (the only pass when Node is up).
    Write,
}

/// The hop's policy switches: the Node-free posture and the current pass.
#[derive(Clone, Copy)]
struct AddMode {
    node_free: bool,
    pass: AddPass,
}

/// The blocking-hop inputs of the add fold, moved onto the blocking thread
/// by the hop factory. rusqlite guards are not Send: the connection opens
/// only inside the hop, after the last await point.
#[derive(Clone)]
struct AddFoldInput {
    pool: Arc<DbPool>,
    user_id: i64,
    bulk: BulkOut,
    uniq: Vec<OrderLine>,
    cond: String,
    mult: f64,
    printing_mode: &'static str,
    language: Value,
    extras: usize,
    node_free: bool,
}

/// The node-free hydration bookkeeping shared by the planning legs: the
/// worker's verdicts (real pass) and the payloads queued for the worker
/// (plan-only pre-pass).
struct Hydration {
    resolved: Vec<(usize, ResolvedAdd)>,
    pending: Vec<(usize, Map<String, Value>)>,
}

/// The blocking-thread context the plan/write legs run against.
struct Hop<'a> {
    conn: &'a Connection,
    user_id: i64,
}

/// The write-leg accumulators: the copy-count map, the added total and the
/// failed rows (key order of the Node failure object).
struct AddTally {
    qty_by_id: Vec<(String, f64)>,
    added: f64,
    failed: Vec<Value>,
}

impl AddTally {
    /// Node's copy-count: `qtyById` is keyed by the ENTRY `card_id`, but bulkAdd
    /// reports the INSERTED `card_id` — which `addCardToCollection` may have
    /// swapped to the localized printing. Map miss => || 1, so a localized
    /// filing counts 1 copy per row, not qty. A non-TEXT bind (or the
    /// never-built non-Ready plan) could only be a JS number/null — never
    /// === any string entry key (JS Map strictness), so any sentinel that
    /// cannot collide is faithful and the map-miss || 1 arm covers it.
    fn add_copies(&mut self, pp: &AddPlan) {
        let key = match pp {
            AddPlan::Ready {
                card_id: SqlValue::Text(s),
                ..
            } => s.clone(),
            _ => "\u{0}non-string-card-id".to_string(),
        };
        self.added += self
            .qty_by_id
            .iter()
            .find(|(k, _)| *k == key)
            .map_or(1.0, |(_, v)| *v);
    }

    fn fail(&mut self, index: usize, p: &AddPlanEntry, error: String) {
        let mut fm = Map::new();
        fm.insert("card_id".into(), p.card_id.clone());
        fm.insert("error".into(), Value::String(error));
        fm.insert("index".into(), json!(index as i64));
        self.failed.push(Value::Object(fm));
    }
}

/// addOrderToCollection twin. Groups are filed through the shared
/// `plan_add`/`execute_add` pair exactly like the Secret Lair path, with the
/// marketplace per-card fields (quantity, `purchase_price`, condition,
/// printing) overriding the shared defaults; `added` counts COPIES via the
/// per-card qty map, not rows.
pub(super) async fn add_fold(
    st: &AppState,
    pool: &Arc<DbPool>,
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
    let opts = add_order_opts(body);
    let input = build_add_input(st, pool, user_id, lines, &opts).await?;
    // Node-free pre-pass: plan everything on the blocking pool (read-only).
    // If any card needs the network hydration leg, resolve those payloads on
    // the worker via `plan_add_standalone` (the established node-free
    // pattern — secret_lair, collection_writes) and rerun the real pass with
    // the cache rows present. Nothing is written before hydration, matching
    // Node's all-reads-before-any-write ordering.
    let mut resolved: Vec<(usize, ResolvedAdd)> = Vec::new();
    if input.node_free {
        resolved = node_free_prepass(st, &input).await?;
    }
    let inner = spawn_add_hop(input, AddPass::Write, resolved)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "marketplace add: blocking hop panicked");
            AddErr::Replay(Some("Could not add the order lines".into()))
        })?;
    inner?.ok_or_else(|| AddErr::Replay(Some("Could not add the order lines".into())))
}

/// The body-derived add options (condition default, copies multiplier,
/// printing mode and language — the Node request reads).
fn add_order_opts(body: &Map<String, Value>) -> AddOpts {
    let cond = match body.get("condition") {
        Some(Value::String(s)) if MP_VALID_CONDITIONS.contains(&s.as_str()) => s.clone(),
        _ => "Near Mint".to_string(),
    };
    let copies_raw = js_number(body.get("copies"));
    // Number(copies) || 1 — NaN/0 fall to 1, Infinity stays Infinity and
    // clamps to 500 through Math.min (is_finite would wrongly clamp it to 1).
    let copies_base = if copies_raw.is_nan() || copies_raw == 0.0 {
        1.0
    } else {
        copies_raw
    };
    let mult = copies_base.clamp(1.0, 500.0);
    let printing_mode = match body.get("printing_mode") {
        Some(Value::String(s)) if s == "foil" => "foil",
        Some(Value::String(s)) if s == "nonfoil" => "nonfoil",
        _ => "auto",
    };
    let language = body
        .get("language")
        .cloned()
        .unwrap_or_else(|| json!("English"));
    AddOpts {
        cond,
        mult,
        printing_mode,
        language,
    }
}

struct AddOpts {
    cond: String,
    mult: f64,
    printing_mode: &'static str,
    language: Value,
}

/// The pre-hop inputs: uniq fold (its `TypeError` shape gate answers Boom)
/// then the scryfall bulk leg (its failure answers a Replay).
async fn build_add_input(
    st: &AppState,
    pool: &Arc<DbPool>,
    user_id: i64,
    lines: &OrderLines,
    opts: &AddOpts,
) -> Result<AddFoldInput, AddErr> {
    let uniq = build_uniq(lines, UniqPath::Add).map_err(AddErr::Boom)?;
    let rows = bulk_rows(&uniq);
    let bulk = if rows.is_empty() {
        BulkOut {
            cards: Vec::new(),
            pairs: Vec::new(),
            not_found: 0,
        }
    } else {
        match bulk_fetch_by_identifier(st, &rows).await {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(
                    "marketplace add: scryfall bulk fetch failed ({e}); forwarding to Node"
                );
                return Err(AddErr::Replay(Some(e)));
            }
        }
    };
    Ok(AddFoldInput {
        pool: Arc::clone(pool),
        user_id,
        bulk,
        uniq,
        cond: opts.cond.clone(),
        mult: opts.mult,
        printing_mode: opts.printing_mode,
        language: opts.language.clone(),
        extras: lines.extras,
        node_free: st.cfg.node_upstream.is_empty(),
    })
}

/// The hop factory: clones the inputs onto the blocking pool and runs
/// `add_hop` there (M5 REVIEW — `pool.get()` parks on the live-cap `Condvar`,
/// which must never happen on a runtime worker; nothing after the scryfall
/// await awaits and the guards stay on the blocking thread).
fn spawn_add_hop(
    input: AddFoldInput,
    pass: AddPass,
    resolved: Vec<(usize, ResolvedAdd)>,
) -> JoinHandle<Result<Option<AddResult>, AddErr>> {
    tokio::task::spawn_blocking(move || {
        let mut hydration = Hydration {
            resolved,
            pending: Vec::new(),
        };
        add_hop(&input, pass, &mut hydration)
    })
}

/// One blocking hop: cache the bulk cards, plan the entries, then plan and
/// file each printing group. Plan-only pre-pass never writes; a hydration
/// queue surfaces as `AddErr::HydrateFirst` for the worker leg.
fn add_hop(
    input: &AddFoldInput,
    pass: AddPass,
    hydration: &mut Hydration,
) -> Result<Option<AddResult>, AddErr> {
    let conn = match input.pool.get() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("marketplace add: cannot open connection");
            return Err(AddErr::Replay(Some(e.to_string())));
        }
    };
    cache_bulk_cards_for_add(&conn, &input.bulk)?;
    let mode = AddMode {
        node_free: input.node_free,
        pass,
    };
    let plan = build_add_plan(input);
    // qtyById: Map keyed by card_id, quantity || 1 — `added` counts COPIES.
    let qty_by_id: Vec<(String, f64)> = plan
        .iter()
        .map(|p| {
            (
                js_to_string(Some(&p.card_id)),
                if js_falsy(Some(&Value::from(p.quantity))) {
                    1.0
                } else {
                    p.quantity
                },
            )
        })
        .collect();
    let hop = Hop {
        conn: &conn,
        user_id: input.user_id,
    };
    // Two bulkAddToCollection calls, Normal group first, index restarting per
    // call — exactly the Secret Lair two-pass shape (all reads before any
    // write so a mid-add Forward can replay clean).
    let mut tally = AddTally {
        qty_by_id,
        added: 0.0,
        failed: Vec::new(),
    };
    for group in ["Normal", "Holofoil"] {
        let members: Vec<(usize, &AddPlanEntry)> = plan
            .iter()
            .enumerate()
            .filter(|(_, p)| p.printing == group)
            .collect();
        if members.is_empty() {
            continue;
        }
        let shared = group_shared(&input.cond, group, &input.language);
        let planned = plan_printing_group(&hop, &members, &shared, mode, hydration)?;
        if mode.pass == AddPass::PlanOnly {
            // Pre-pass: planning is read-only; the write loop never runs, so
            // a hydration-needing card can replay clean after the worker
            // hydrates it.
            continue;
        }
        for (index, p, pl) in planned {
            write_planned(&hop, index, &p, pl, &mut tally);
        }
    }
    if mode.pass == AddPass::PlanOnly {
        if !hydration.pending.is_empty() {
            return Err(AddErr::HydrateFirst(std::mem::take(&mut hydration.pending)));
        }
        return Ok(None);
    }
    Ok(Some(AddResult {
        added: tally.added,
        failed: tally.failed,
        resolved: plan.len(),
        total_listed: input.uniq.len() as f64 + input.extras as f64,
        unresolved: input.bulk.not_found,
    }))
}

/// The `card_cache` `put_many` leg: a DB failure replays the whole POST.
fn cache_bulk_cards_for_add(conn: &Connection, bulk: &BulkOut) -> Result<(), AddErr> {
    if bulk.cards.is_empty() {
        return Ok(());
    }
    let fresh: Vec<Map<String, Value>> = bulk
        .cards
        .iter()
        .filter_map(|c| c.as_object().cloned())
        .collect();
    if let Err(e) = cache_normalized_cards(conn, &fresh) {
        tracing::error!("marketplace add: cacheCards failed: {e}; forwarding to Node");
        return Err(AddErr::Replay(Some(e.to_string())));
    }
    Ok(())
}

/// The bulkAddToCollection plan rows: one entry per resolved bulk card
/// (first id wins), carrying the printing/multiplier/price/condition fold.
fn build_add_plan(input: &AddFoldInput) -> Vec<AddPlanEntry> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut plan: Vec<AddPlanEntry> = Vec::new();
    for (idx, card) in &input.bulk.pairs {
        let idv = card.get("id");
        if idv.is_none_or(|v| js_falsy(Some(v))) {
            continue;
        }
        if !seen.insert(js_to_string(idv)) {
            continue;
        }
        let def = blank_line();
        let line = input.uniq.get(*idx).unwrap_or(&def);
        plan.push(plan_entry(input, idv, line));
    }
    plan
}

/// One plan row: the copies multiplier (floored qty × copies, min 1), the
/// printing mode, the `purchase_price` conversion and the grade fallback.
fn plan_entry(input: &AddFoldInput, idv: Option<&Value>, line: &OrderLine) -> AddPlanEntry {
    let base = if js_falsy(Some(&Value::from(line.quantity))) {
        1.0
    } else {
        line.quantity
    };
    let quantity = (base * input.mult).round().max(1.0);
    let printing = match input.printing_mode {
        "foil" => "Holofoil",
        "nonfoil" => "Normal",
        _ => auto_printing(line),
    }
    .to_string();
    let purchase_price = if line.price_cents.is_null() {
        None
    } else {
        Some(js_tofixed2_number(
            js_number(Some(&line.price_cents)) / 100.0,
        ))
    };
    let condition =
        if !line.condition.is_empty() && MP_VALID_CONDITIONS.contains(&line.condition.as_str()) {
            line.condition.clone()
        } else {
            input.cond.clone()
        };
    AddPlanEntry {
        card_id: idv.cloned().unwrap_or(Value::Null),
        quantity,
        printing,
        purchase_price,
        condition,
    }
}

fn auto_printing(line: &OrderLine) -> &'static str {
    if line.is_foil {
        "Holofoil"
    } else {
        "Normal"
    }
}

/// The group-level shared card fields (bulkAddToCollection base object).
fn group_shared(cond: &str, group: &str, language: &Value) -> Map<String, Value> {
    let mut shared = Map::new();
    shared.insert("condition".into(), Value::String(cond.to_string()));
    shared.insert("printing".into(), Value::String(group.to_string()));
    shared.insert("language".into(), language.clone());
    shared.insert("stackable".into(), json!(true));
    shared
}

/// bulkAddToCollection perCard overrides: ride only when neither null nor
/// '' (`js_to_string` rule, same convention as `secret_lair`).
fn merge_card_overrides(merged: &mut Map<String, Value>, p: &AddPlanEntry) {
    let overrides: [(&str, Option<Value>); 4] = [
        ("quantity", Some(js_num_json(p.quantity))),
        ("purchase_price", p.purchase_price.map(js_num_json)),
        ("condition", Some(Value::String(p.condition.clone()))),
        ("printing", Some(Value::String(p.printing.clone()))),
    ];
    for (k, v) in overrides {
        if let Some(v) = v {
            if !v.is_null() && !js_to_string(Some(&v)).is_empty() {
                merged.insert(k.into(), v);
            }
        }
    }
}

/// Plan every member of one printing group through the shared `plan_add`
/// leg (all reads before any write — a mid-group Forward replays clean).
fn plan_printing_group(
    hop: &Hop<'_>,
    members: &[(usize, &AddPlanEntry)],
    shared: &Map<String, Value>,
    mode: AddMode,
    hydration: &mut Hydration,
) -> Result<Vec<(usize, AddPlanEntry, Planned)>, AddErr> {
    let mut planned: Vec<(usize, AddPlanEntry, Planned)> = Vec::new();
    for (index, p) in members {
        let mut merged = shared.clone();
        merge_card_overrides(&mut merged, p);
        merged.insert("card_id".into(), p.card_id.clone());
        if let Some(pl) = plan_member(hop, *index, &merged, mode, hydration)? {
            planned.push((*index, (*p).clone(), pl));
        }
    }
    Ok(planned)
}

/// Plan one member; `Ok(None)` = queued for the worker (node-free pre-pass),
/// `Err(Replay(None))` = a hydration-needing leg only Node can run.
fn plan_member(
    hop: &Hop<'_>,
    index: usize,
    merged: &Map<String, Value>,
    mode: AddMode,
    hydration: &mut Hydration,
) -> Result<Option<Planned>, AddErr> {
    match plan_add(hop.conn, merged) {
        Ok(pl @ AddPlan::Ready { .. }) => Ok(Some(Planned::Ready(Box::new(pl)))),
        Ok(AddPlan::Reject(msg)) => Ok(Some(Planned::Reject(msg))),
        Ok(AddPlan::Forward | AddPlan::FetchCard(_)) if mode.node_free => {
            // Node-free: the hydration leg hits the network (scryfall
            // getCardById / localized printing), which a blocking
            // thread cannot await. The plan-only pre-pass collects
            // the payloads — nothing has been written — the worker
            // resolves them with `plan_add_standalone`, and the real
            // pass re-plans with the cache rows now present. A card
            // still unresolvable in the real pass answers Node's
            // per-card message (or the worker's not-found message).
            Ok(hydration_planned(hydration, mode, index, merged))
        }
        Ok(AddPlan::Forward | AddPlan::FetchCard(_)) => {
            tracing::debug!("marketplace add: hydration-needing card, forwarding to Node");
            Err(AddErr::Replay(None))
        }
        // Non-AddCardError: Node console.errors and reports the
        // generic per-card message.
        Err(e) => {
            tracing::error!(error = ?e, "marketplace add: plan failed");
            Ok(Some(Planned::Reject("Failed to add card".into())))
        }
    }
}

/// The node-free hydration arms: the pre-pass queues the payload (the card
/// is not planned), the real pass takes the worker's `plan_add_standalone`
/// verdict, and a missing verdict answers Node's generic per-card message.
fn hydration_planned(
    hydration: &mut Hydration,
    mode: AddMode,
    index: usize,
    merged: &Map<String, Value>,
) -> Option<Planned> {
    if mode.pass == AddPass::PlanOnly {
        hydration.pending.push((index, merged.clone()));
        return None;
    }
    Some(match hydration.resolved.iter().find(|(i, _)| *i == index) {
        Some((_, ResolvedAdd::Ready(pp))) => Planned::Ready(Box::new((**pp).clone())),
        Some((_, ResolvedAdd::Reject(msg))) => Planned::Reject(msg.clone()),
        None => Planned::Reject("Failed to add card".into()),
    })
}

/// Write one planned card: execute or fold the failure, exactly the Node
/// bulkAdd per-card arms.
fn write_planned(hop: &Hop<'_>, index: usize, p: &AddPlanEntry, pl: Planned, tally: &mut AddTally) {
    match pl {
        Planned::Ready(pp) => match execute_add(hop.conn, hop.user_id, &pp) {
            Ok(_) => tally.add_copies(&pp),
            Err(e) => {
                tracing::error!(error = ?e, "marketplace add: card failed");
                tally.fail(index, p, "Failed to add card".to_string());
            }
        },
        Planned::Reject(msg) => tally.fail(index, p, msg),
    }
}

/// The Node-free pre-pass: run the read-only hop, and when it queues
/// hydration payloads resolve them on the worker (nothing written yet).
async fn node_free_prepass(
    st: &AppState,
    input: &AddFoldInput,
) -> Result<Vec<(usize, ResolvedAdd)>, AddErr> {
    match spawn_add_hop(input.clone(), AddPass::PlanOnly, Vec::new()).await {
        Ok(Ok(None)) => Ok(Vec::new()),
        Ok(Ok(Some(_))) => Err(AddErr::Replay(Some("plan pre-pass wrote".into()))),
        Ok(Err(AddErr::HydrateFirst(list))) => resolve_hydration_payloads(st, &list).await,
        Ok(Err(e)) => Err(e),
        Err(e) => {
            tracing::error!(error = %e, "marketplace add: plan pre-pass panicked");
            Err(AddErr::Replay(Some("Could not add the order lines".into())))
        }
    }
}

/// Worker-side hydration: each queued payload goes through the shared
/// `plan_add_standalone` leg; a Forward again after the hydration leg (fetch
/// failed) answers Node's generic per-card failure message.
async fn resolve_hydration_payloads(
    st: &AppState,
    list: &[(usize, Map<String, Value>)],
) -> Result<Vec<(usize, ResolvedAdd)>, AddErr> {
    let Some(ap) = st.db.as_ref() else {
        return Err(AddErr::Replay(Some("db unavailable".into())));
    };
    let mut resolved: Vec<(usize, ResolvedAdd)> = Vec::new();
    for (index, merged) in list {
        match plan_add_standalone(st, ap, merged).await {
            Ok(StandalonePlan::Plan(pl @ AddPlan::Ready { .. })) => {
                resolved.push((*index, ResolvedAdd::Ready(Box::new(pl))));
            }
            Ok(StandalonePlan::Plan(AddPlan::Reject(msg))) => {
                resolved.push((*index, ResolvedAdd::Reject(msg)));
            }
            Ok(StandalonePlan::NotFound(cid)) => {
                resolved.push((
                    *index,
                    ResolvedAdd::Reject(format!("Card ID {cid} not found.")),
                ));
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
    Ok(resolved)
}

// ---------------------------------------------------------------------------
// Slice-2 handlers
// ---------------------------------------------------------------------------
