use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::Method;
use axum::response::Response;
use rusqlite::types::Value as SqlValue;
use rusqlite::Connection;
use serde_json::{json, Map, Value};

use crate::auth::authenticate_async;
use crate::auth::bearer_token;
use crate::collection::json_num;
use crate::db::DbPool;
use crate::stats;
use crate::AppState;

use super::entry::handle_entry;
use super::helpers::alloc_lock;
use super::helpers::get_row_map;
use super::helpers::get_rows_map;
use super::helpers::internal_error;
use super::helpers::js_parse_int_v;
use super::helpers::js_to_number;
use super::helpers::js_to_string;
use super::helpers::json_error;
use super::helpers::json_response;
use super::helpers::json_to_sql;
use super::helpers::json_to_sql_value;
use super::helpers::parse_body;
use super::helpers::read_parts;
use super::helpers::rebuild;
use super::helpers::too_large;
use super::helpers::tr;
use super::helpers::unowned;
use super::helpers::PRINTING_VALUES;
use super::helpers::Tx;
use super::helpers::WriteError;

// ---------------------------------------------------------------------------
// POST /collection and POST /collection/bulk-add (collection_adds group)
// ---------------------------------------------------------------------------
//
// Native port of routes/collection.js `addCardToCollection` (+ its two
// routes) and `bulkAddToCollection`. The Scryfall-touching legs — the
// `cardApi.getCardById` cache-miss fetch and the `getPrintingInLang`
// network fetch behind `printingInLanguage` — are never attempted here:
// whenever the plan would need them (card or localized printing absent
// from card_cache), the whole request forwards to Node untouched, exactly
// like the PUT card_id branch above. Scryfall is lane B's scryfallApi
// territory; this module stays read-DB-only + INSERT.
//
// Two documented deviations (both only reachable on DB failure, which
// Node's separate autocommit statements would half-apply anyway):
//   - inserts + recordPrice share one BEGIN IMMEDIATE transaction, so a
//     mid-add DB error rolls the whole add back instead of leaving rows;
//   - bulk-add plans every entry (validation + cache probes) before any
//     write, so a Forward decision cannot strand already-inserted cards.

/// JS falsiness of a body value: `!card_id` — a missing key (undefined),
/// null, false, 0/NaN and "" are falsy; every array/object is truthy.
pub(crate) fn js_falsy(v: Option<&Value>) -> bool {
    match v {
        None => true,
        Some(v) => !truthy(v),
    }
}

/// Input for `languages.toName`/`resolve` from a JSON/sqlite value: JS
/// String()-coerces inside resolve(), and null/undefined take the falsy
/// DEFAULT (English) path, modelled as None.
fn lang_input(v: Option<&Value>) -> Option<String> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(js_to_string(Some(other))),
    }
}

/// Read-only phase of one `addCardToCollection` call: everything up to (but
/// not including) the INSERTs, decided from the merged body. `Reject` is the
/// only caller-visible AddCardError the native path can reach (both throws
/// in addCardToCollection are 400; the 404 requires the Scryfall fetch,
/// which is a `Forward` here).
#[derive(Clone)]
pub(crate) enum AddPlan {
    Ready {
        card_id: SqlValue,
        count: i64,
        stack: bool,
        condition: Value,
        printing: Value,
        language: Value,
        purchase_price: Value,
        is_trade: bool,
        price: Value,
    },
    Reject(String),
    /// card_cache miss on a STRING id (unit 7c): Node runs
    /// `cardApi.getCardById` — a Scryfall GET `/cards/{rawId}` +
    /// `cacheCards([norm])` — and only then continues (or 404s
    /// `Card ID {id} not found.`). getCardById is lane B's scryfallApi
    /// territory: the handler attempts that leg natively via the shared
    /// Scry client and re-plans; any outcome the native leg cannot own
    /// (transport, non-200, Node deployed) falls back to Forward.
    FetchCard(String),
    Forward,
}

/// Pure-read twin of addCardToCollection's pre-insert block (hydration is a
/// no-op since v3). Node-strict order: card_id → printing → cache lookup →
/// printingInLanguage → quantity/stack/pricing defaults.
pub(crate) fn plan_add(conn: &Connection, merged: &Map<String, Value>) -> Result<AddPlan, WriteError> {
    plan_add_ex(conn, merged, false)
}

/// `loc_exhausted`: the standalone getPrintingInLang network leg already
/// ran (and cached whatever Scryfall answered in that language), so a
/// still-missing localized row is Node's `null` → keep the picked row.
fn plan_add_ex(conn: &Connection, merged: &Map<String, Value>, loc_exhausted: bool) -> Result<AddPlan, WriteError> {
    let card_id_v = merged.get("card_id");
    if js_falsy(card_id_v) {
        return Ok(AddPlan::Reject("card_id is required".into()));
    }
    let printing_default = Value::String("Normal".into());
    let printing = merged.get("printing").unwrap_or(&printing_default);
    // Array.prototype.includes is strict ===: only exact strings match.
    if !PRINTING_VALUES.iter().any(|p| Some(*p) == printing.as_str()) {
        return Ok(AddPlan::Reject(format!(
            "Invalid printing: {}",
            js_to_string(Some(printing))
        )));
    }

    let mut row = match get_row_map(
        conn,
        "SELECT * FROM card_cache WHERE id = ?1",
        &[json_to_sql(card_id_v)?],
    )? {
        Some(r) => r,
        // Node would cardApi.getCardById() → Scryfall. A string id names
        // that leg exactly (FetchCard); anything else (number, object)
        // Node answers through its own coercion ladder — not Rust's to do.
        None => match card_id_v {
            Some(Value::String(s)) => return Ok(AddPlan::FetchCard(s.clone())),
            _ => return Ok(AddPlan::Forward),
        },
    };

    let language_default = Value::String("English".into());
    let language = merged.get("language").unwrap_or(&language_default);
    let mut card_id_bind = json_to_sql(card_id_v)?;

    // cardApi.printingInLanguage(card, language) — null keeps the picked row.
    let card_lang = row.get("language").cloned().unwrap_or(Value::Null);
    if crate::search::to_name(lang_input(Some(&card_lang)).as_deref())
        != crate::search::to_name(lang_input(Some(language)).as_deref())
    {
        let (_code, scry) = crate::search::lang_codes(lang_input(Some(language)).as_deref());
        // getPrintingInLang early-outs on scryfall code 'en', empty set or
        // empty number (all keep the picked row without touching the DB).
        if scry != "en" {
            let set_raw = match row.get("set_id") {
                Some(v) if truthy(v) => js_to_string(Some(v)),
                _ => String::new(),
            };
            let set = set_raw
                .strip_prefix("mtg-")
                .unwrap_or(&set_raw)
                .to_lowercase();
            let number = row.get("number").cloned();
            if !set.is_empty() && !js_falsy(number.as_ref()) {
                match get_row_map(
                    conn,
                    "SELECT * FROM card_cache WHERE set_id = ?1 AND number = ?2 AND language = ?3 LIMIT 1",
                    &[
                        SqlValue::Text(set),
                        json_to_sql(number.as_ref())?,
                        SqlValue::Text(crate::search::to_name(Some(&scry))),
                    ],
                )? {
                    Some(loc) => {
                        // Node: card = localized; cardId = localized.id.
                        card_id_bind = match loc.get("id") {
                            Some(v) => json_to_sql_value(v),
                            None => SqlValue::Null,
                        };
                        row = loc;
                    }
                    // getPrintingInLang null after its fetch leg: keep row.
                    None if loc_exhausted => {}
                    // Network fetch + cacheCards — Node's job (hybrid), or
                    // the standalone leg in `plan_add_standalone`.
                    None => return Ok(AddPlan::Forward),
                }
            }
        }
    }

    // count = Math.max(1, parseInt(quantity, 10) || 1) — undefined/NaN/0
    // all land on 1.
    let count = match merged.get("quantity") {
        None => 1,
        Some(v) => js_parse_int_v(Some(v)).unwrap_or(1).max(1),
    };
    let stack = merged.get("stackable").map(truthy).unwrap_or(false);
    let purchase_price = match merged.get("purchase_price") {
        Some(v) if truthy(v) => v.clone(),
        _ => Value::from(0),
    };
    Ok(AddPlan::Ready {
        card_id: card_id_bind,
        count,
        stack,
        condition: merged
            .get("condition")
            .cloned()
            .unwrap_or_else(|| Value::String("Near Mint".into())),
        printing: printing.clone(),
        language: language.clone(),
        purchase_price,
        is_trade: tr(merged.get("is_trade")),
        price: row.get("price_trend").cloned().unwrap_or(Value::Null),
    })
}

/// priceHelpers.recordPrice — the movement-guarded INSERT (not the brief's
/// older date-keyed OR-REPLACE; the source is canonical). Returns whether a
/// row landed.
pub(crate) fn record_price(conn: &Connection, card_id: &SqlValue, price: &Value) -> Result<bool, WriteError> {
    let p = js_to_number(Some(price));
    let card_empty = match card_id {
        SqlValue::Null => true,
        SqlValue::Text(s) => s.is_empty(),
        _ => false,
    };
    if card_empty || !(p > 0.0) {
        return Ok(false);
    }
    let changed = conn.execute(
        "WITH latest(price, recorded_at) AS (
           SELECT price, recorded_at
           FROM price_history
           WHERE card_id = ?1
           ORDER BY recorded_at DESC, rowid DESC
           LIMIT 1
         ), candidate(ts) AS (SELECT strftime('%Y-%m-%d %H:%M:%f', 'now'))
         INSERT INTO price_history (card_id, price, recorded_at)
         SELECT ?1, ?2, CASE
           WHEN (SELECT recorded_at FROM latest) IS NULL
             OR (SELECT recorded_at FROM latest) < candidate.ts THEN candidate.ts
           ELSE strftime('%Y-%m-%d %H:%M:%f', (SELECT recorded_at FROM latest), '+0.001 seconds')
         END
         FROM candidate
         WHERE NOT EXISTS (SELECT 1 FROM latest WHERE price = ?2)",
        rusqlite::params![card_id, p],
    )?;
    Ok(changed == 1)
}

/// Writes the planned copies (stack = one qty-N row; else one qty-1 row per
/// copy, matching Node's sequential INSERTs) and records the price, in one
/// BEGIN IMMEDIATE transaction so the revision triggers fire on commit like
/// every other native write group.
pub(crate) fn execute_add(conn: &Connection, user_id: i64, plan: &AddPlan) -> Result<(i64, Vec<i64>), WriteError> {
    let AddPlan::Ready { card_id, count, stack, condition, printing, language, purchase_price, is_trade, price } = plan else {
        return Ok((0, Vec::new()));
    };
    let mut tx = Tx::begin(conn)?;
    let mut ids: Vec<i64> = Vec::new();
    // H4 (REVIEW-writes.md): iterate the copies lazily. The previous
    // `vec![1; count as usize]` materialised 8·quantity bytes BEFORE any
    // SQL ran, so {"quantity":"4000000000"} was a 32 GiB allocation that
    // OOM-aborted the whole process (Node's for-loop at collection.js:569
    // is unbounded but allocation-free). The unbounded loop itself is
    // Node-parity; a sane cap needs the same change in Node — owner call.
    let quantities: Box<dyn Iterator<Item = i64> + '_> = if *stack {
        Box::new(std::iter::once(*count))
    } else {
        Box::new(std::iter::repeat(1i64).take(*count as usize))
    };
    let mut last = 0i64;
    for q in quantities {
        conn.execute(
            "INSERT INTO collection (
               card_id, user_id, quantity, condition, printing, language, purchase_price,
               is_trade
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![
                card_id,
                user_id,
                q,
                json_to_sql_value(condition),
                json_to_sql_value(printing),
                json_to_sql_value(language),
                json_to_sql_value(purchase_price),
                if *is_trade { 1 } else { 0 },
            ],
        )?;
        last = conn.last_insert_rowid();
        ids.push(last);
    }
    record_price(conn, card_id, price)?;
    tx.commit()?;
    Ok((last, ids))
}

/// The getCardById cache-miss leg shared by POST /collection and the bulk
/// bulk-add pass (`cardApi.getCardById` → `scryGet('/cards/{rawId}')` →
/// `cacheCards([normalizeCard(data)])`, then the row is re-planned). Answers
/// the leg cannot own (non-200/404/transport, or a throwing cacheCards) all
/// become Node's `null` → `AddCardError(404, 'Card ID {card_id} not found.')`;
/// `Unusable` additionally marks "hybrid may still proxy this request"
/// (`NotFound` = getCardById saw the engine's own 404 — Node's null either
/// way, kept to document the two transport shapes).
enum FetchCardOutcome {
    Ready(AddPlan),
    NotFound,
    Unusable,
}

async fn fetch_card_then_replan(
    st: &AppState,
    pool: &Arc<DbPool>,
    card_id: &str,
    merged: &Map<String, Value>,
) -> FetchCardOutcome {
    let raw_id = card_id.strip_prefix("mtg-").unwrap_or(card_id).to_string();
    let path = format!("/cards/{}", crate::sidecar::encode_uri_component(&raw_id));
    // Relative URL = Node's `scryGet('/cards/…')`: resolve() swaps
    // to the sidecar base when LOCAL_SCRYFALL is on (and skips
    // pacing there), else the upstream base with full pacing.
    let got = st
        .scry
        .get_opt(&path, &crate::scryfall::ScryOpts::default())
        .await;
    let v = match got {
        Ok(Some(v)) if v.is_object() => v,
        // Ok(None) = the engine's 404 (Node: scryGet null → getCardById
        // catch); Err/* = transport/shape — both are Node's null, and
        // Unusable additionally flags "hybrid may still proxy".
        Ok(None) => return FetchCardOutcome::NotFound,
        _ => return FetchCardOutcome::Unusable,
    };
    let norm = crate::sidecar::normalize_card(&v, &crate::search::to_name(None));
    let pool_w = Arc::clone(pool);
    let wrote = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let conn = pool_w.get().map_err(|e| e.to_string())?;
        crate::card_cache::cache_normalized_cards(&conn, std::slice::from_ref(&norm))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r);
    if let Err(e) = wrote {
        // Node: a throwing cacheCards lands inside getCardById's catch →
        // null → AddCardError 404 (route catch only sees what escapes it).
        tracing::error!(error=%e, "add card: getCardById cache write failed");
        return FetchCardOutcome::Unusable;
    }
    let conn = match pool.get_async().await {
        Ok(c) => c,
        Err(_) => return FetchCardOutcome::Unusable,
    };
    match plan_add(&conn, merged) {
        Ok(p @ AddPlan::Ready { .. }) => FetchCardOutcome::Ready(p),
        // Still not ownable (localized printing, defensive): the
        // pre-7c contract — Node authors the rest.
        _ => FetchCardOutcome::Unusable,
    }
}

/// Standalone (no Node upstream) outcome of one addCardToCollection plan.
pub(crate) enum StandalonePlan {
    Plan(AddPlan),
    /// `AddCardError(404, `Card ID ${card_id} not found.`)`.
    NotFound(String),
}

/// Standalone twin of addCardToCollection's pre-insert block INCLUDING its
/// network legs (`cardApi.getCardById` and `printingInLanguage` →
/// `getPrintingInLang`), so no plan ever needs a Node to forward to.
/// Never returns `AddPlan::Forward`/`FetchCard`. A non-string card_id that
/// misses card_cache is Node's `cardId.startsWith` TypeError → `Err`
/// (the routes' generic 500 / per-entry 'Failed to add card').
pub(crate) async fn plan_add_standalone(
    st: &AppState,
    pool: &Arc<DbPool>,
    merged: &Map<String, Value>,
) -> Result<StandalonePlan, WriteError> {
    let plan = {
        let conn = pool.get_async().await.map_err(|_| WriteError::Bind)?;
        plan_add_ex(&conn, merged, false)?
    };
    let plan = match plan {
        AddPlan::FetchCard(card_id) => {
            if crate::cvscan::fetch_card_by_id(&st.scry, pool, &card_id).await.is_none() {
                return Ok(StandalonePlan::NotFound(card_id));
            }
            let conn = pool.get_async().await.map_err(|_| WriteError::Bind)?;
            match plan_add_ex(&conn, merged, false)? {
                // Cache write landed but the row is unreadable: Node's null.
                AddPlan::FetchCard(card_id) => return Ok(StandalonePlan::NotFound(card_id)),
                p => p,
            }
        }
        p => p,
    };
    if !matches!(plan, AddPlan::Forward) {
        return Ok(StandalonePlan::Plan(plan));
    }
    // Forward = non-string id cache miss, or localized printing miss.
    let row = {
        let conn = pool.get_async().await.map_err(|_| WriteError::Bind)?;
        get_row_map(&conn, "SELECT * FROM card_cache WHERE id = ?1", &[json_to_sql(merged.get("card_id"))?])?
    };
    let Some(row) = row else { return Err(WriteError::Bind) };
    let language_default = Value::String("English".into());
    let language = merged.get("language").unwrap_or(&language_default);
    let (want_code, scry_code) = crate::search::lang_codes(lang_input(Some(language)).as_deref());
    let set_raw = match row.get("set_id") {
        Some(v) if truthy(v) => js_to_string(Some(v)),
        _ => String::new(),
    };
    let set = set_raw.strip_prefix("mtg-").unwrap_or(&set_raw).to_lowercase();
    let number = js_to_string(row.get("number"));
    let name = crate::search::to_name(Some(&scry_code));
    let path = format!(
        "/cards/{}/{}/{}",
        crate::sidecar::encode_uri_component(&set),
        crate::sidecar::encode_uri_component(&number),
        scry_code
    );
    if let Ok(Some(v)) = st.scry.get_opt(&path, &crate::scryfall::ScryOpts::default()).await {
        if v.is_object() {
            let norm = crate::sidecar::normalize_card(&v, &name);
            let got = crate::search::lang_codes(norm.get("language").and_then(Value::as_str)).0;
            if got == want_code {
                let pool_w = Arc::clone(pool);
                let _ = tokio::task::spawn_blocking(move || -> Result<(), String> {
                    let conn = pool_w.get().map_err(|e| e.to_string())?;
                    crate::card_cache::cache_normalized_cards(&conn, std::slice::from_ref(&norm))
                        .map_err(|e| e.to_string())
                })
                .await;
            }
        }
    }
    let conn = pool.get_async().await.map_err(|_| WriteError::Bind)?;
    Ok(StandalonePlan::Plan(plan_add_ex(&conn, merged, true)?))
}

/// `POST /collection` — routes/collection.js route 3.
pub async fn handle_add(State(st): State<AppState>, req: Request) -> Response {
    if req.method() != Method::POST {
        return unowned(st, req).await;
    }
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st), req).await;
    };
    let (parts, bytes, oversize) = read_parts(req, BODY_NORMAL).await;
    if oversize && crate::collection_writes::is_json_ct(&parts.headers) {
        return crate::collection_writes::too_large();
    }
    let headers = parts.headers.clone();
    let body = match parse_body(&headers, &bytes) {
        BodyOutcome::Parsed(b) => b,
        BodyOutcome::Invalid => return internal_error(),
        BodyOutcome::TooLarge => return too_large(),
    };
    let token = bearer_token(&headers).map(|s| s.to_string());
    let user = match authenticate_async(&pool, token.as_deref(), false).await {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    // express.json hands a non-object body to destructuring as values that
    // never carry card_id; `{}` models both cases (parse_body already maps
    // arrays there).
    let empty = Map::new();
    let m = body.as_object().unwrap_or(&empty);
    let conn = match pool.get_async().await {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error=?e, "add card pool failure");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to add card");
        }
    };
    let standalone = st.cfg.node_upstream.is_empty();
    let planned = if standalone {
        match plan_add_standalone(&st, &pool, m).await {
            Ok(StandalonePlan::Plan(p)) => Ok(p),
            Ok(StandalonePlan::NotFound(card_id)) => {
                return json_error(StatusCode::NOT_FOUND, &format!("Card ID {card_id} not found."));
            }
            Err(e) => Err(e),
        }
    } else {
        plan_add(&conn, m)
    };
    let plan = match planned {
        Ok(AddPlan::Reject(msg)) => return json_error(StatusCode::BAD_REQUEST, &msg),
        Ok(AddPlan::FetchCard(card_id)) => {
            // Node's cache-miss leg is cardApi.getCardById → scryGet
            // `/cards/{rawId}` → cacheCards([normalizeCard(data)]), then the
            // row is re-read (unit 7c). Any answer that leg cannot own —
            // non-200/404/transport (Node's catch turns them all into a
            // null → 404), or a deployed Node that should author its own
            // fetch (hybrid mode keeps byte-parity by proxying) — falls
            // back to the pre-7c Forward behavior.
            match fetch_card_then_replan(&st, &pool, &card_id, m).await {
                FetchCardOutcome::Ready(p) => p,
                FetchCardOutcome::NotFound | FetchCardOutcome::Unusable => {
                    if !st.cfg.node_upstream.is_empty() {
                        return crate::proxy(State(st), rebuild(parts, &bytes)).await;
                    }
                    // Standalone: Node's getCardById catch → null →
                    // AddCardError(404, `Card ID ${card_id} not found.`).
                    return json_error(
                        StatusCode::NOT_FOUND,
                        &format!("Card ID {card_id} not found."),
                    );
                }
            }
        }
        Ok(AddPlan::Forward) => return crate::proxy(State(st), rebuild(parts, &bytes)).await,
        Ok(p @ AddPlan::Ready { .. }) => p,
        Err(e) => {
            tracing::error!(error=?e, "add card failed");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to add card");
        }
    };
    let resp = match execute_add(&conn, user.id, &plan) {
        Ok((last, ids)) => json_response(
            StatusCode::OK,
            &json!({ "message": "Card added to collection", "id": last, "ids": ids }),
        ),
        Err(e) => {
            tracing::error!(error=?e, "add card failed");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to add card")
        }
    };
    if resp.status().is_success() {
        stats::on_proxied_write(&st, &Method::POST, "/api/collection", &headers);
    }
    resp
}

/// One pass-1 outcome per bulk-add entry. `Failed` carries the per-entry
/// report body; `Forward` (any of them) forwards the WHOLE request, since
/// Node must author the Scryfall fetches (and their side effects) itself.
enum BulkEntry {
    Ready { plan: AddPlan, card_id: Option<Value>, index: usize },
    Failed { error: String, card_id: Option<Value>, index: usize },
    /// Cache-miss entry: Node's addCardToCollection authors the
    /// getCardById fetch itself. Kept aside (pass 1 stays pure reads) so
    /// the legs can run sequentially, in request order, before any write.
    Fetch { merged: Map<String, Value>, card_id: Option<Value>, index: usize },
    /// Non-string id miss or localized-printing miss: hybrid forwards the
    /// whole request; standalone resolves it via `plan_add_standalone`.
    Forward { merged: Map<String, Value>, card_id: Option<Value>, index: usize },
}

/// routes/collection.js bulkAddToCollection + its route (BULK_ADD_MAX=250).
pub async fn handle_bulk_add(State(st): State<AppState>, req: Request) -> Response {
    if req.method() != Method::POST {
        // Express: `PUT|DELETE /collection/:id` also matches this literal
        // segment (id = 'bulk-add'). Standalone answers that route natively.
        if st.cfg.node_upstream.is_empty() && (req.method() == Method::PUT || req.method() == Method::DELETE) {
            return handle_entry(Path("bulk-add".to_string()), State(st), req).await;
        }
        return unowned(st, req).await;
    }
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st), req).await;
    };
    let (parts, bytes, oversize) = read_parts(req, BODY_NORMAL).await;
    if oversize && crate::collection_writes::is_json_ct(&parts.headers) {
        return crate::collection_writes::too_large();
    }
    let headers = parts.headers.clone();
    let body = match parse_body(&headers, &bytes) {
        BodyOutcome::Parsed(b) => b,
        BodyOutcome::Invalid => return internal_error(),
        BodyOutcome::TooLarge => return too_large(),
    };
    let token = bearer_token(&headers).map(|s| s.to_string());
    let user = match authenticate_async(&pool, token.as_deref(), false).await {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    // `const { card_ids = [], ...shared } = req.body` — null/non-array and
    // a missing key both take the falsy 400 branch.
    let body_map = body.as_object().cloned();
    let card_ids: Vec<Value> = match body_map.as_ref().and_then(|m| m.get("card_ids")) {
        Some(Value::Array(a)) => a.clone(),
        _ => return json_error(StatusCode::BAD_REQUEST, "card_ids is required"),
    };
    if card_ids.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "card_ids is required");
    }
    if card_ids.len() > 250 {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Cannot add more than 250 cards at once.",
        );
    }
    let mut shared = body_map.unwrap_or_default();
    shared.remove("card_ids");

    let conn = match pool.get_async().await {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error=?e, "bulk add pool failure");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
        }
    };

    // Pass 1 — pure reads: the {...shared, ...perCard, card_id} merge and
    // every validation/probe, before any write can commit.
    let mut outcomes: Vec<BulkEntry> = Vec::with_capacity(card_ids.len());
    for (index, entry) in card_ids.iter().enumerate() {
        // `entry && typeof entry === 'object'` — null is NOT keyed; arrays
        // are (and carry no card_id, like any other object).
        let keyed = matches!(entry, Value::Object(_) | Value::Array(_));
        let mut merged = shared.clone();
        let card_id: Option<Value> = if keyed {
            let obj = entry.as_object();
            let cid = obj.and_then(|o| o.get("card_id")).cloned();
            if let Some(o) = obj {
                for k in ["quantity", "purchase_price", "condition", "printing"] {
                    if let Some(v) = o.get(k) {
                        // perCard only overrides when the value is neither
                        // null nor stringifies to ''.
                        if !v.is_null() && js_to_string(Some(v)) != "" {
                            merged.insert(k.into(), v.clone());
                        }
                    }
                }
            }
            cid
        } else {
            Some(entry.clone())
        };
        if let Some(v) = card_id.clone() {
            merged.insert("card_id".into(), v);
        }
        outcomes.push(match plan_add(&conn, &merged) {
            Ok(p @ AddPlan::Ready { .. }) => BulkEntry::Ready { plan: p, card_id, index },
            Ok(AddPlan::Reject(msg)) => BulkEntry::Failed { error: msg, card_id, index },
            Ok(AddPlan::Forward) => BulkEntry::Forward { merged, card_id, index },
            // A FetchCard entry with a deployed Node forwards the WHOLE
            // request (hybrid keeps byte-parity by letting Node author the
            // multi-entry fetches itself). Standalone rides the same
            // getCardById leg the single route owns — resolved below,
            // sequentially, before any write.
            Ok(AddPlan::FetchCard(_)) => BulkEntry::Fetch { merged, card_id, index },
            // Non-AddCardError: Node console.errors and reports the generic
            // per-card message.
            Err(e) => {
                tracing::error!(error=?e, "bulk add card failed");
                BulkEntry::Failed { error: "Failed to add card".into(), card_id, index }
            }
        });
    }
    drop(conn);
    if !st.cfg.node_upstream.is_empty() && outcomes.iter().any(|o| matches!(o, BulkEntry::Forward { .. })) {
        return crate::proxy(State(st), rebuild(parts, &bytes)).await;
    }

    // Sequential getCardById legs, in request order — Node's
    // bulkAddToCollection awaits addCardToCollection per entry, and the
    // cache hydration of entry N is visible to entry N+1 (duplicate cache
    // misses fetch upstream exactly once). Only standalone runs them:
    // hybrid forwarded the whole request above.
    if st.cfg.node_upstream.is_empty() {
        for i in 0..outcomes.len() {
            let (merged, card_id, index) = match &outcomes[i] {
                BulkEntry::Fetch { merged, card_id, index }
                | BulkEntry::Forward { merged, card_id, index } => {
                    (merged.clone(), card_id.clone(), *index)
                }
                _ => continue,
            };
            // Node: getCardById catch → null → AddCardError(404) — the bulk
            // core's catch reports the AddCardError message per entry; a
            // non-AddCardError (TypeError on a non-string id) is the
            // generic per-card message.
            outcomes[i] = match plan_add_standalone(&st, &pool, &merged).await {
                Ok(StandalonePlan::Plan(AddPlan::Reject(error))) => BulkEntry::Failed { error, card_id, index },
                Ok(StandalonePlan::Plan(plan)) => BulkEntry::Ready { plan, card_id, index },
                Ok(StandalonePlan::NotFound(cid)) => BulkEntry::Failed {
                    error: format!("Card ID {cid} not found."),
                    card_id,
                    index,
                },
                Err(e) => {
                    tracing::error!(error=?e, "bulk add card failed");
                    BulkEntry::Failed { error: "Failed to add card".into(), card_id, index }
                }
            };
        }
    } else if outcomes.iter().any(|o| matches!(o, BulkEntry::Fetch { .. })) {
        // Hybrid: Node authors the fetches itself (pre-7c Forward behavior).
        return crate::proxy(State(st), rebuild(parts, &bytes)).await;
    }
    let conn = match pool.get_async().await {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error=?e, "bulk add pool failure");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
        }
    };

    // Pass 2 — sequential writes in request order, per-entry transactions
    // (a throwing entry costs Node exactly that one entry: its INSERT
    // autocommits never ran; Rust rolls back only that entry's tx).
    let mut added: Vec<Value> = Vec::new();
    let mut failed: Vec<Value> = Vec::new();
    let fail_obj = |card_id: &Option<Value>, error: &str, index: usize| {
        let mut m = Map::new();
        if let Some(v) = card_id {
            m.insert("card_id".into(), v.clone());
        }
        m.insert("error".into(), json!(error));
        m.insert("index".into(), json!(index));
        Value::Object(m)
    };
    for outcome in outcomes {
        match outcome {
            BulkEntry::Ready { plan, card_id, index } => match execute_add(&conn, user.id, &plan) {
                Ok((id, ids)) => {
                    let mut m = Map::new();
                    if let Some(v) = card_id {
                        m.insert("card_id".into(), v.clone());
                    }
                    m.insert("id".into(), json!(id));
                    m.insert("ids".into(), json!(ids));
                    m.insert("index".into(), json!(index));
                    added.push(Value::Object(m));
                }
                Err(e) => {
                    tracing::error!(error=?e, "bulk add card failed");
                    failed.push(fail_obj(&card_id, "Failed to add card", index));
                }
            },
            BulkEntry::Failed { error, card_id, index } => {
                failed.push(fail_obj(&card_id, &error, index));
            }
            // Resolved by the sequential fetch legs above (standalone) or
            // short-circuited into a whole-request forward (hybrid).
            BulkEntry::Fetch { .. } => {
                unreachable!("fetch entries resolve before the write pass")
            }
            BulkEntry::Forward { .. } => unreachable!("handled by the pre-write forward"),
        }
    }

    let qty = match shared.get("quantity") {
        Some(v) => js_parse_int_v(Some(v)).unwrap_or(1).max(1),
        None => 1,
    };
    let status = if !failed.is_empty() && added.is_empty() {
        StatusCode::INTERNAL_SERVER_ERROR
    } else {
        StatusCode::OK
    };
    let message = if !failed.is_empty() {
        format!(
            "Added {} of {} cards; {} failed.",
            added.len(),
            card_ids.len(),
            failed.len()
        )
    } else {
        format!(
            "Added {} card{}{} to collection.",
            added.len(),
            if added.len() == 1 { "" } else { "s" },
            if qty > 1 { format!(" (x{qty} each)") } else { String::new() }
        )
    };
    let mut out = Map::new();
    out.insert("message".into(), json!(message));
    out.insert("added".into(), json!(added.len()));
    out.insert("entries".into(), Value::Array(added));
    out.insert("failed".into(), Value::Array(failed));
    let resp = json_response(status, &Value::Object(out));
    if resp.status().is_success() {
        stats::on_proxied_write(&st, &Method::POST, "/api/collection/bulk-add", &headers);
    }
    resp
}
