use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::request::Parts;
use axum::http::HeaderMap;
use axum::http::Method;
use axum::response::Response;
use rusqlite::types::Value as SqlValue;
use rusqlite::Connection;
use serde_json::{json, Map, Value};

use crate::auth::authenticate_async;
use crate::auth::bearer_token;
use crate::db::DbPool;
use crate::db::OwnedConn;
use crate::stats;
use crate::AppState;

use super::entry::handle_entry;
use super::helpers::get_row_map;
use super::helpers::internal_error;
use super::helpers::is_json_ct;
use super::helpers::js_parse_int_v;
use super::helpers::js_to_number;
use super::helpers::js_to_string;
use super::helpers::json_error;
use super::helpers::json_response;
use super::helpers::json_to_sql;
use super::helpers::json_to_sql_value;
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
use crate::collection::truthy;
use axum::http::StatusCode;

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

/// `JS` falsiness of a body value: `!card_id` — a missing key (undefined),
/// null, false, 0/NaN and "" are falsy; every array/object is truthy.
pub(crate) fn js_falsy(v: Option<&Value>) -> bool {
    match v {
        None => true,
        Some(v) => !truthy(v),
    }
}

/// Input for `languages.toName`/`resolve` from a `JSON`/sqlite value: `JS`
/// `String()`-coerces inside `resolve()`, and `null`/`undefined` take the falsy
/// `DEFAULT` (English) path, modelled as `None`.
fn lang_input(v: Option<&Value>) -> Option<String> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(js_to_string(Some(other))),
    }
}

/// Read-only phase of one `addCardToCollection` call: everything up to (but
/// not including) the INSERTs, decided from the merged body. `Reject` is the
/// only caller-visible `AddCardError` the native path can reach (both throws
/// in `addCardToCollection` are 400; the 404 requires the Scryfall fetch,
/// which is a `Forward` here).
#[derive(Clone)]
#[expect(
    clippy::large_enum_variant,
    reason = "Ready is the common shape; boxing it would add an allocation to every add"
)]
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
    /// `card_cache` miss on a STRING id (unit 7c): Node runs
    /// `cardApi.getCardById` — a Scryfall GET `/cards/{rawId}` +
    /// `cacheCards([norm])` — and only then continues (or 404s
    /// `Card ID {id} not found.`). getCardById is lane B's scryfallApi
    /// territory: the handler attempts that leg natively via the shared
    /// Scry client and re-plans; any outcome the native leg cannot own
    /// (transport, non-200, Node deployed) falls back to Forward.
    FetchCard(String),
    Forward,
}

/// Whether the standalone getPrintingInLang network leg has already run for
/// this plan. When it has (and cached whatever Scryfall answered in that
/// language), a still-missing localized row is Node's `null` → keep the
/// picked row; otherwise the row lookup may still decide a Forward/Fetch.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LocLookup {
    /// Hybrid path: the network leg is Node's job.
    Pending,
    /// Standalone path: the network leg already ran.
    Exhausted,
}

/// Pure-read twin of `addCardToCollection`'s pre-insert block (hydration is
/// a no-op since v3. Node-strict order: `card_id` → printing → cache lookup →
/// `printingInLanguage` → quantity/stack/pricing defaults.
pub(crate) fn plan_add(
    conn: &Connection,
    merged: &Map<String, Value>,
) -> Result<AddPlan, WriteError> {
    plan_add_ex(conn, merged, LocLookup::Pending)
}

fn plan_add_ex(
    conn: &Connection,
    merged: &Map<String, Value>,
    loc_lookup: LocLookup,
) -> Result<AddPlan, WriteError> {
    let card_id_v = merged.get("card_id");
    if js_falsy(card_id_v) {
        return Ok(AddPlan::Reject("card_id is required".into()));
    }
    let printing_default = Value::String("Normal".into());
    let printing = merged.get("printing").unwrap_or(&printing_default);
    // Array.prototype.includes is strict ===: only exact strings match.
    if !PRINTING_VALUES
        .iter()
        .any(|p| Some(*p) == printing.as_str())
    {
        return Ok(AddPlan::Reject(format!(
            "Invalid printing: {}",
            js_to_string(Some(printing))
        )));
    }

    let Some(mut row) = get_row_map(
        conn,
        "SELECT * FROM card_cache WHERE id = ?1",
        &[json_to_sql(card_id_v)?],
    )?
    else {
        // Node would cardApi.getCardById() → Scryfall. A string id names
        // that leg exactly (FetchCard); anything else (number, object)
        // Node answers through its own coercion ladder — not Rust's to do.
        return Ok(match card_id_v {
            Some(Value::String(s)) => AddPlan::FetchCard(s.clone()),
            _ => AddPlan::Forward,
        });
    };

    let language_default = Value::String("English".into());
    let language = merged.get("language").unwrap_or(&language_default);
    let mut card_id_bind = json_to_sql(card_id_v)?;

    // cardApi.printingInLanguage(card, language) — null keeps the picked row.
    match resolve_localized_printing(conn, &row, language, loc_lookup)? {
        LocPrinting::Replace(bind, loc) => {
            // Node: card = localized; cardId = localized.id.
            card_id_bind = bind;
            row = loc;
        }
        LocPrinting::Forward => return Ok(AddPlan::Forward),
        LocPrinting::Keep => {}
    }

    // count = Math.max(1, parseInt(quantity, 10) || 1) — undefined/NaN/0
    // all land on 1.
    let count = match merged.get("quantity") {
        None => 1,
        Some(v) => js_parse_int_v(Some(v)).unwrap_or(1).max(1),
    };
    let stack = merged.get("stackable").is_some_and(truthy);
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

/// Outcome of the printingInLanguage probe on `row` for `language`.
enum LocPrinting {
    /// Keep the picked row unchanged (same language, early-out, or a null
    /// answer after the standalone network leg).
    Keep,
    /// Use the localized row and its id.
    Replace(SqlValue, Map<String, Value>),
    /// The network fetch + cacheCards is needed — Node's job (hybrid), or
    /// the standalone leg in `plan_add_standalone`.
    Forward,
}

fn resolve_localized_printing(
    conn: &Connection,
    row: &Map<String, Value>,
    language: &Value,
    loc_lookup: LocLookup,
) -> Result<LocPrinting, WriteError> {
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
                return match get_row_map(
                    conn,
                    "SELECT * FROM card_cache WHERE set_id = ?1 AND number = ?2 AND language = ?3 LIMIT 1",
                    &[
                        SqlValue::Text(set),
                        json_to_sql(number.as_ref())?,
                        SqlValue::Text(crate::search::to_name(Some(&scry))),
                    ],
                )? {
                    Some(loc) => {
                        let bind = match loc.get("id") {
                            Some(v) => json_to_sql_value(v),
                            None => SqlValue::Null,
                        };
                        Ok(LocPrinting::Replace(bind, loc))
                    }
                    // getPrintingInLang null after its fetch leg: keep row.
                    None if loc_lookup == LocLookup::Exhausted => Ok(LocPrinting::Keep),
                    // Network fetch + cacheCards — Node's job (hybrid), or
                    // the standalone leg in `plan_add_standalone`.
                    None => Ok(LocPrinting::Forward),
                };
            }
        }
    }
    Ok(LocPrinting::Keep)
}

/// Whether `price` may be recorded: JS `price > 0` — NaN compares false, so
/// NaN/0/negative all skip.
fn is_recordable_price(p: f64) -> bool {
    p > 0.0
}

/// priceHelpers.recordPrice — the movement-guarded INSERT (not the brief's
/// older date-keyed OR-REPLACE; the source is canonical). Returns whether a
/// row landed.
pub(crate) fn record_price(
    conn: &Connection,
    card_id: &SqlValue,
    price: &Value,
) -> Result<bool, WriteError> {
    let p = js_to_number(Some(price));
    let card_empty = match card_id {
        SqlValue::Null => true,
        SqlValue::Text(s) => s.is_empty(),
        _ => false,
    };
    if card_empty || !is_recordable_price(p) {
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
pub(crate) fn execute_add(
    conn: &Connection,
    user_id: i64,
    plan: &AddPlan,
) -> Result<(i64, Vec<i64>), WriteError> {
    let AddPlan::Ready {
        card_id,
        count,
        stack,
        condition,
        printing,
        language,
        purchase_price,
        is_trade,
        price,
    } = plan
    else {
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
        Box::new(std::iter::repeat_n(1i64, *count as usize))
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
                i64::from(*is_trade),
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
    Ready(Box<AddPlan>),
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
    let Ok(conn) = pool.get_async().await else {
        return FetchCardOutcome::Unusable;
    };
    match plan_add(&conn, merged) {
        Ok(p @ AddPlan::Ready { .. }) => FetchCardOutcome::Ready(Box::new(p)),
        // Still not ownable (localized printing, defensive): the
        // pre-7c contract — Node authors the rest.
        _ => FetchCardOutcome::Unusable,
    }
}

/// Pool checkout failures carry no caller-visible shape (every route turns
/// them into its own generic 500), so they collapse to `WriteError::Bind`
/// after logging the r2d2 error.
fn pool_bind_error<E: std::fmt::Debug>(e: E) -> WriteError {
    tracing::debug!(error = ?e, "db pool checkout failed");
    WriteError::Bind
}

/// Standalone (no Node upstream) outcome of one `addCardToCollection` plan.
#[expect(
    clippy::large_enum_variant,
    reason = "Plan(AddPlan) is the common shape and AddPlan's own size is already justified above; boxing would push Box churn onto the cross-module consumers in orders.rs and secret_lair.rs"
)]
pub(crate) enum StandalonePlan {
    Plan(AddPlan),
    /// `AddCardError(404, 'Card ID ${card_id} not found.')`.
    NotFound(String),
}

/// Standalone twin of `addCardToCollection`'s pre-insert block INCLUDING its
/// network legs (`cardApi.getCardById` and `printingInLanguage` →
/// `getPrintingInLang`), so no plan ever needs a Node to forward to.
/// Never returns `AddPlan::Forward`/`FetchCard`. A non-string `card_id` that
/// misses `card_cache` is Node's `cardId.startsWith` `TypeError` → `Err`
/// (the routes' generic 500 / per-entry 'Failed to add card').
pub(crate) async fn plan_add_standalone(
    st: &AppState,
    pool: &Arc<DbPool>,
    merged: &Map<String, Value>,
) -> Result<StandalonePlan, WriteError> {
    let plan = {
        let conn = pool.get_async().await.map_err(pool_bind_error)?;
        plan_add_ex(&conn, merged, LocLookup::Pending)?
    };
    let plan = match plan {
        AddPlan::FetchCard(card_id) => {
            if crate::cvscan::fetch_card_by_id(&st.scry, pool, &card_id)
                .await
                .is_none()
            {
                return Ok(StandalonePlan::NotFound(card_id));
            }
            let conn = pool.get_async().await.map_err(pool_bind_error)?;
            match plan_add_ex(&conn, merged, LocLookup::Pending)? {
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
        let conn = pool.get_async().await.map_err(pool_bind_error)?;
        get_row_map(
            &conn,
            "SELECT * FROM card_cache WHERE id = ?1",
            &[json_to_sql(merged.get("card_id"))?],
        )?
    };
    let Some(row) = row else {
        return Err(WriteError::Bind);
    };
    warm_localized_printing(st, pool, merged, &row).await;
    let conn = pool.get_async().await.map_err(pool_bind_error)?;
    Ok(StandalonePlan::Plan(plan_add_ex(
        &conn,
        merged,
        LocLookup::Exhausted,
    )?))
}

/// Fetches the requested-language printing of `row` from Scryfall and, when
/// the language matches, warms `card_cache` with it (best effort).
async fn warm_localized_printing(
    st: &AppState,
    pool: &Arc<DbPool>,
    merged: &Map<String, Value>,
    row: &Map<String, Value>,
) {
    let language_default = Value::String("English".into());
    let language = merged.get("language").unwrap_or(&language_default);
    let (want_code, scry_code) = crate::search::lang_codes(lang_input(Some(language)).as_deref());
    let set_raw = match row.get("set_id") {
        Some(v) if truthy(v) => js_to_string(Some(v)),
        _ => String::new(),
    };
    let set = set_raw
        .strip_prefix("mtg-")
        .unwrap_or(&set_raw)
        .to_lowercase();
    let number = js_to_string(row.get("number"));
    let name = crate::search::to_name(Some(&scry_code));
    let path = format!(
        "/cards/{}/{}/{}",
        crate::sidecar::encode_uri_component(&set),
        crate::sidecar::encode_uri_component(&number),
        scry_code
    );
    if let Ok(Some(v)) = st
        .scry
        .get_opt(&path, &crate::scryfall::ScryOpts::default())
        .await
    {
        if v.is_object() {
            let norm = crate::sidecar::normalize_card(&v, &name);
            let got = crate::search::lang_codes(norm.get("language").and_then(Value::as_str)).0;
            if got == want_code {
                let pool_w = Arc::clone(pool);
                // The cache warm-up result is intentionally not inspected;
                // drop() the (already-awaited) join result instead of binding
                // an unused name.
                drop(
                    tokio::task::spawn_blocking(move || -> Result<(), String> {
                        let conn = pool_w.get().map_err(|e| e.to_string())?;
                        crate::card_cache::cache_normalized_cards(
                            &conn,
                            std::slice::from_ref(&norm),
                        )
                        .map_err(|e| e.to_string())
                    })
                    .await,
                );
            }
        }
    }
}

/// `POST /collection` — routes/collection.js route 3.
pub async fn handle_add(State(st): State<AppState>, req: Request) -> Response {
    if req.method() != Method::POST {
        return unowned(st, req).await;
    }
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st), req).await;
    };
    let (parts, bytes, headers, body) = match read_add_request(req).await {
        Ok(t) => t,
        Err(reply) => return *reply,
    };
    let token = bearer_token(&headers).map(ToString::to_string);
    let user = match authenticate_async(&pool, token.as_deref(), false).await {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    // express.json hands a non-object body to destructuring as values that
    // never carry card_id; `{}` models both cases (parse_body already maps
    // arrays there).
    let empty = Map::new();
    let m = body.as_object().unwrap_or(&empty);
    let conn = match add_conn(&pool).await {
        Ok(c) => c,
        Err(reply) => return *reply,
    };
    // First planning pass is sync DB reads (the borrow ends before any
    // await — Connection is not Sync). Standalone answers its own
    // Scryfall-leg questions; hybrid keeps Node canonical via forwards.
    let initial = if st.cfg.node_upstream.is_empty() {
        match plan_standalone_add(&st, &pool, m).await {
            Ok(plan) => plan,
            Err(reply) => return *reply,
        }
    } else {
        match plan_hybrid_add(&conn, m) {
            Ok(plan) => plan,
            Err(reply) => return *reply,
        }
    };
    let plan = match resolve_single_add(&st, &pool, m, RawRequest { parts, bytes }, initial).await {
        Ok(plan) => plan,
        Err(reply) => return *reply,
    };
    let resp = add_card_reply(&conn, user.id, &plan);
    if resp.status().is_success() {
        stats::on_proxied_write(&st, &Method::POST, "/api/collection", &headers);
    }
    resp
}

/// Check out the write-pool connection for a single add.
async fn add_conn(pool: &Arc<DbPool>) -> Result<OwnedConn, Box<Response>> {
    pool.get_async().await.map_err(|e| {
        tracing::error!(error=?e, "add card pool failure");
        Box::new(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to add card",
        ))
    })
}

/// Read and parse the JSON write body shared by `POST /collection` and
/// `POST /collection/bulk-add`. `Err(boxed reply)` is the oversize/invalid
/// outcome the handler must return verbatim.
async fn read_add_request(
    req: Request,
) -> Result<(Parts, Vec<u8>, HeaderMap, Value), Box<Response>> {
    let (parts, bytes, oversize) = read_parts(req, BODY_NORMAL).await;
    if oversize && is_json_ct(&parts.headers) {
        return Err(Box::new(too_large()));
    }
    let headers = parts.headers.clone();
    match parse_body(&headers, &bytes) {
        BodyOutcome::Parsed(b) => Ok((parts, bytes, headers, b)),
        BodyOutcome::Invalid => Err(Box::new(internal_error())),
        BodyOutcome::TooLarge => Err(Box::new(too_large())),
    }
}

/// Standalone first planning pass of `POST /collection`: answers its own
/// Scryfall-leg questions (no pool connection may cross the awaits —
/// Connection is not Sync). `Err(boxed reply)` is exactly what the handler
/// must return.
async fn plan_standalone_add(
    st: &AppState,
    pool: &Arc<DbPool>,
    m: &Map<String, Value>,
) -> Result<AddPlan, Box<Response>> {
    match plan_add_standalone(st, pool, m).await {
        Ok(StandalonePlan::Plan(p)) => Ok(p),
        Ok(StandalonePlan::NotFound(card_id)) => Err(Box::new(json_error(
            StatusCode::NOT_FOUND,
            &format!("Card ID {card_id} not found."),
        ))),
        Err(e) => {
            tracing::error!(error=?e, "add card failed");
            Err(Box::new(json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to add card",
            )))
        }
    }
}

/// Hybrid first planning pass of `POST /collection`: pure reads; any
/// Scryfall-leg decision forwards the whole request via the `Forward`
/// plan. `Err(boxed reply)` is exactly what the handler must return.
fn plan_hybrid_add(conn: &Connection, m: &Map<String, Value>) -> Result<AddPlan, Box<Response>> {
    plan_add(conn, m).map_err(|e| {
        tracing::error!(error=?e, "add card failed");
        Box::new(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to add card",
        ))
    })
}

/// The INSERT leg of `POST /collection` and its caller-visible reply.
fn add_card_reply(conn: &Connection, user_id: i64, plan: &AddPlan) -> Response {
    match execute_add(conn, user_id, plan) {
        Ok((last, ids)) => json_response(
            StatusCode::OK,
            &json!({ "message": "Card added to collection", "id": last, "ids": ids }),
        ),
        Err(e) => {
            tracing::error!(error=?e, "add card failed");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to add card")
        }
    }
}

/// A whole request kept for a possible late proxy forward: the original
/// head (minus the body) plus the buffered bytes.
struct RawRequest {
    parts: Parts,
    bytes: Vec<u8>,
}

/// Resolve a first-pass plan for `POST /collection`: the legs that need
/// Scryfall or Node, plus the caller-visible replies. `Err(boxed response)`
/// is exactly what the handler must return (400/404 or a whole-request proxy
/// forward; boxed to keep the Result narrow). No `&Connection` crosses an
/// await here (rusqlite's Connection is not Sync); DB re-reads check out
/// their own pooled connections.
async fn resolve_single_add(
    st: &AppState,
    pool: &Arc<DbPool>,
    m: &Map<String, Value>,
    raw: RawRequest,
    plan: AddPlan,
) -> Result<AddPlan, Box<Response>> {
    match plan {
        p @ AddPlan::Ready { .. } => Ok(p),
        AddPlan::Reject(msg) => Err(Box::new(json_error(StatusCode::BAD_REQUEST, &msg))),
        AddPlan::FetchCard(card_id) => {
            // Node's cache-miss leg is cardApi.getCardById → scryGet
            // `/cards/{rawId}` → cacheCards([normalizeCard(data)]), then the
            // row is re-read (unit 7c). Any answer that leg cannot own —
            // non-200/404/transport (Node's catch turns them all into a
            // null → 404), or a deployed Node that should author its own
            // fetch (hybrid mode keeps byte-parity by proxying) — falls
            // back to the pre-7c Forward behavior.
            match fetch_card_then_replan(st, pool, &card_id, m).await {
                FetchCardOutcome::Ready(p) => Ok(*p),
                FetchCardOutcome::NotFound | FetchCardOutcome::Unusable => {
                    if !st.cfg.node_upstream.is_empty() {
                        return Err(Box::new(
                            crate::proxy(State(st.clone()), rebuild(raw.parts, &raw.bytes)).await,
                        ));
                    }
                    // Standalone: Node's getCardById catch → null →
                    // AddCardError(404, `Card ID ${card_id} not found.`).
                    Err(Box::new(json_error(
                        StatusCode::NOT_FOUND,
                        &format!("Card ID {card_id} not found."),
                    )))
                }
            }
        }
        AddPlan::Forward => Err(Box::new(
            crate::proxy(State(st.clone()), rebuild(raw.parts, &raw.bytes)).await,
        )),
    }
}

/// One pass-1 outcome per bulk-add entry. `Failed` carries the per-entry
/// report body; `Forward` (any of them) forwards the WHOLE request, since
/// Node must author the Scryfall fetches (and their side effects) itself.
#[expect(
    clippy::large_enum_variant,
    reason = "Fetch/Forward carry the merged body so the standalone leg can re-plan; boxing adds churn to every entry"
)]
enum BulkEntry {
    Ready {
        plan: AddPlan,
        card_id: Option<Value>,
        index: usize,
    },
    Failed {
        error: String,
        card_id: Option<Value>,
        index: usize,
    },
    /// Cache-miss entry: Node's addCardToCollection authors the
    /// getCardById fetch itself. Kept aside (pass 1 stays pure reads) so
    /// the legs can run sequentially, in request order, before any write.
    Fetch {
        merged: Map<String, Value>,
        card_id: Option<Value>,
        index: usize,
    },
    /// Non-string id miss or localized-printing miss: hybrid forwards the
    /// whole request; standalone resolves it via `plan_add_standalone`.
    Forward {
        merged: Map<String, Value>,
        card_id: Option<Value>,
        index: usize,
    },
}

/// Non-POST methods on `/collection/bulk-add`.
async fn bulk_add_non_post(st: AppState, req: Request) -> Response {
    // Express: `PUT|DELETE /collection/:id` also matches this literal
    // segment (id = 'bulk-add'). Standalone answers that route natively.
    if st.cfg.node_upstream.is_empty()
        && (req.method() == Method::PUT || req.method() == Method::DELETE)
    {
        return handle_entry(Path("bulk-add".to_string()), State(st), req).await;
    }
    unowned(st, req).await
}

/// routes/collection.js `bulkAddToCollection` + its route (`BULK_ADD_MAX`=250).
pub async fn handle_bulk_add(State(st): State<AppState>, req: Request) -> Response {
    if req.method() != Method::POST {
        return bulk_add_non_post(st, req).await;
    }
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st), req).await;
    };
    let (parts, bytes, headers, body) = match read_add_request(req).await {
        Ok(t) => t,
        Err(reply) => return *reply,
    };
    let token = bearer_token(&headers).map(ToString::to_string);
    let user = match authenticate_async(&pool, token.as_deref(), false).await {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    // `const { card_ids = [], ...shared } = req.body` — null/non-array and
    // a missing key both take the falsy 400 branch.
    let (card_ids, shared) = match bulk_add_shared(body.as_object().cloned()) {
        Ok(pair) => pair,
        Err(reply) => return *reply,
    };
    let conn = match bulk_add_conn(&pool).await {
        Ok(c) => c,
        Err(reply) => return *reply,
    };

    // Pass 1 — pure reads: the {...shared, ...perCard, card_id} merge and
    // every validation/probe, before any write can commit.
    let mut outcomes = bulk_plan_entries(&conn, &shared, &card_ids);
    drop(conn);
    if !st.cfg.node_upstream.is_empty()
        && outcomes
            .iter()
            .any(|o| matches!(o, BulkEntry::Forward { .. }))
    {
        return crate::proxy(State(st), rebuild(parts, &bytes)).await;
    }

    // Sequential getCardById legs, in request order — Node's
    // bulkAddToCollection awaits addCardToCollection per entry, and the
    // cache hydration of entry N is visible to entry N+1 (duplicate cache
    // misses fetch upstream exactly once). Only standalone runs them:
    // hybrid forwarded the whole request above.
    if st.cfg.node_upstream.is_empty() {
        bulk_resolve_standalone(&st, &pool, &mut outcomes).await;
    } else if outcomes
        .iter()
        .any(|o| matches!(o, BulkEntry::Fetch { .. }))
    {
        // Hybrid: Node authors the fetches itself (pre-7c Forward behavior).
        return crate::proxy(State(st), rebuild(parts, &bytes)).await;
    }
    let conn = match bulk_add_conn(&pool).await {
        Ok(c) => c,
        Err(reply) => return *reply,
    };

    // Pass 2 — sequential writes in request order, per-entry transactions
    // (a throwing entry costs Node exactly that one entry: its INSERT
    // autocommits never ran; Rust rolls back only that entry's tx).
    let (added, failed) = bulk_write_entries(&conn, user.id, outcomes);

    let qty = shared
        .get("quantity")
        .and_then(|v| js_parse_int_v(Some(v)))
        .unwrap_or(1)
        .max(1);
    let resp = bulk_add_reply(added, failed, card_ids.len(), qty);
    if resp.status().is_success() {
        stats::on_proxied_write(&st, &Method::POST, "/api/collection/bulk-add", &headers);
    }
    resp
}

/// Check out the write-pool connection for bulk-add (shared by both the
/// plan pass and the write pass).
async fn bulk_add_conn(pool: &Arc<DbPool>) -> Result<OwnedConn, Box<Response>> {
    pool.get_async().await.map_err(|e| {
        tracing::error!(error=?e, "bulk add pool failure");
        Box::new(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error",
        ))
    })
}

/// The `(card_ids, shared)` split of a bulk-add body.
type BulkShared = (Vec<Value>, Map<String, Value>);

/// Split the bulk-add body into `(card_ids, shared)`, applying Node's
/// falsy/limit 400 branches.
fn bulk_add_shared(body_map: Option<Map<String, Value>>) -> Result<BulkShared, Box<Response>> {
    let card_ids: Vec<Value> = match body_map.as_ref().and_then(|m| m.get("card_ids")) {
        Some(Value::Array(a)) => a.clone(),
        _ => {
            return Err(Box::new(json_error(
                StatusCode::BAD_REQUEST,
                "card_ids is required",
            )))
        }
    };
    if card_ids.is_empty() {
        return Err(Box::new(json_error(
            StatusCode::BAD_REQUEST,
            "card_ids is required",
        )));
    }
    if card_ids.len() > 250 {
        return Err(Box::new(json_error(
            StatusCode::BAD_REQUEST,
            "Cannot add more than 250 cards at once.",
        )));
    }
    let mut shared = body_map.unwrap_or_default();
    shared.remove("card_ids");
    Ok((card_ids, shared))
}

/// Node's bulkAddToCollection reply: 500 only when every entry failed,
/// otherwise 200 with the added/failed report.
fn bulk_add_reply(
    added: Vec<Value>,
    failed: Vec<Value>,
    card_ids_len: usize,
    qty: i64,
) -> Response {
    let all_failed = !failed.is_empty() && added.is_empty();
    let status = if all_failed {
        StatusCode::INTERNAL_SERVER_ERROR
    } else {
        StatusCode::OK
    };
    let message = if failed.is_empty() {
        format!(
            "Added {} card{}{} to collection.",
            added.len(),
            if added.len() == 1 { "" } else { "s" },
            if qty > 1 {
                format!(" (x{qty} each)")
            } else {
                String::new()
            }
        )
    } else {
        format!(
            "Added {} of {} cards; {} failed.",
            added.len(),
            card_ids_len,
            failed.len()
        )
    };
    let mut out = Map::new();
    out.insert("message".into(), json!(message));
    out.insert("added".into(), json!(added.len()));
    out.insert("entries".into(), Value::Array(added));
    out.insert("failed".into(), Value::Array(failed));
    json_response(status, &Value::Object(out))
}

/// Pass 1 of bulk-add: merge each entry over `shared` and plan it (pure
/// reads only, in request order).
fn bulk_plan_entries(
    conn: &Connection,
    shared: &Map<String, Value>,
    card_ids: &[Value],
) -> Vec<BulkEntry> {
    let mut outcomes: Vec<BulkEntry> = Vec::with_capacity(card_ids.len());
    for (index, entry) in card_ids.iter().enumerate() {
        let (merged, card_id) = merge_bulk_entry(shared, entry);
        outcomes.push(match plan_add(conn, &merged) {
            Ok(p @ AddPlan::Ready { .. }) => BulkEntry::Ready {
                plan: p,
                card_id,
                index,
            },
            Ok(AddPlan::Reject(msg)) => BulkEntry::Failed {
                error: msg,
                card_id,
                index,
            },
            Ok(AddPlan::Forward) => BulkEntry::Forward {
                merged,
                card_id,
                index,
            },
            // A FetchCard entry with a deployed Node forwards the WHOLE
            // request (hybrid keeps byte-parity by letting Node author the
            // multi-entry fetches itself). Standalone rides the same
            // getCardById leg the single route owns — resolved below,
            // sequentially, before any write.
            Ok(AddPlan::FetchCard(_)) => BulkEntry::Fetch {
                merged,
                card_id,
                index,
            },
            // Non-AddCardError: Node console.errors and reports the generic
            // per-card message.
            Err(e) => {
                tracing::error!(error=?e, "bulk add card failed");
                BulkEntry::Failed {
                    error: "Failed to add card".into(),
                    card_id,
                    index,
                }
            }
        });
    }
    outcomes
}

/// `{...shared, ...perCard, card_id}` for one `card_ids` element, returning
/// the merged map and the entry's `card_id` (its own value when the element is
/// not a keyed object).
fn merge_bulk_entry(
    shared: &Map<String, Value>,
    entry: &Value,
) -> (Map<String, Value>, Option<Value>) {
    // `entry && typeof entry === 'object'` — null is NOT keyed; arrays
    // are (and carry no card_id, like any other object).
    let keyed = matches!(entry, Value::Object(_) | Value::Array(_));
    let mut merged = shared.clone();
    let card_id: Option<Value> = if keyed {
        let obj = entry.as_object();
        let cid = obj.and_then(|o| o.get("card_id")).cloned();
        if let Some(o) = obj {
            merge_per_card_overrides(&mut merged, o);
        }
        cid
    } else {
        Some(entry.clone())
    };
    if let Some(v) = card_id.clone() {
        merged.insert("card_id".into(), v);
    }
    (merged, card_id)
}

/// perCard only overrides shared keys when the value is neither null nor
/// stringifies to ''.
fn merge_per_card_overrides(merged: &mut Map<String, Value>, per_card: &Map<String, Value>) {
    for k in ["quantity", "purchase_price", "condition", "printing"] {
        if let Some(v) = per_card.get(k) {
            if !v.is_null() && !js_to_string(Some(v)).is_empty() {
                merged.insert(k.into(), v.clone());
            }
        }
    }
}

/// The standalone sequential getCardById legs, in request order (Node's
/// bulkAddToCollection awaits addCardToCollection per entry, and the cache
/// hydration of entry N is visible to entry N+1 — duplicate cache misses
/// fetch upstream exactly once).
async fn bulk_resolve_standalone(st: &AppState, pool: &Arc<DbPool>, outcomes: &mut [BulkEntry]) {
    for slot in outcomes.iter_mut() {
        let (merged, card_id, index) = match slot {
            BulkEntry::Fetch {
                merged,
                card_id,
                index,
            }
            | BulkEntry::Forward {
                merged,
                card_id,
                index,
            } => (merged.clone(), card_id.clone(), *index),
            _ => continue,
        };
        // Node: getCardById catch → null → AddCardError(404) — the bulk
        // core's catch reports the AddCardError message per entry; a
        // non-AddCardError (TypeError on a non-string id) is the
        // generic per-card message.
        *slot = match plan_add_standalone(st, pool, &merged).await {
            Ok(StandalonePlan::Plan(AddPlan::Reject(error))) => BulkEntry::Failed {
                error,
                card_id,
                index,
            },
            Ok(StandalonePlan::Plan(plan)) => BulkEntry::Ready {
                plan,
                card_id,
                index,
            },
            Ok(StandalonePlan::NotFound(cid)) => BulkEntry::Failed {
                error: format!("Card ID {cid} not found."),
                card_id,
                index,
            },
            Err(e) => {
                tracing::error!(error=?e, "bulk add card failed");
                BulkEntry::Failed {
                    error: "Failed to add card".into(),
                    card_id,
                    index,
                }
            }
        };
    }
}

/// Pass 2 of bulk-add: execute every entry in request order, collecting the
/// per-entry `added` / `failed` report bodies.
fn bulk_write_entries(
    conn: &Connection,
    user_id: i64,
    outcomes: Vec<BulkEntry>,
) -> (Vec<Value>, Vec<Value>) {
    let mut added: Vec<Value> = Vec::new();
    let mut failed: Vec<Value> = Vec::new();
    for outcome in outcomes {
        match outcome {
            BulkEntry::Ready {
                plan,
                card_id,
                index,
            } => match execute_add(conn, user_id, &plan) {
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
                    failed.push(fail_obj(card_id.as_ref(), "Failed to add card", index));
                }
            },
            BulkEntry::Failed {
                error,
                card_id,
                index,
            } => {
                failed.push(fail_obj(card_id.as_ref(), &error, index));
            }
            // Resolved by the sequential fetch legs above (standalone) or
            // short-circuited into a whole-request forward (hybrid).
            BulkEntry::Fetch { .. } => {
                // INFALLIBLE: every Fetch entry is overwritten by
                // bulk_resolve_standalone (standalone) or the whole request
                // proxied before the write pass runs (hybrid).
                unreachable!("fetch entries resolve before the write pass")
            }
            BulkEntry::Forward { .. } => {
                // INFALLIBLE: hybrid returns a whole-request forward above,
                // and standalone re-plans every Forward in
                // bulk_resolve_standalone before this pass.
                unreachable!("handled by the pre-write forward")
            }
        }
    }
    (added, failed)
}

/// One `failed[]` report body: `card_id` (when present), error, index.
fn fail_obj(card_id: Option<&Value>, error: &str, index: usize) -> Value {
    let mut m = Map::new();
    if let Some(v) = card_id {
        m.insert("card_id".into(), v.clone());
    }
    m.insert("error".into(), json!(error));
    m.insert("index".into(), json!(index));
    Value::Object(m)
}
