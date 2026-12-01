//! POST `/api/import` — the payload parse, all-or-nothing validation,
//! Scryfall bulk resolution and the write transaction.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode},
    response::Response,
};
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value};

use crate::auth::{authenticate_async, bearer_token};
use crate::card_cache::cache_normalized_cards;
use crate::collection::truthy;
use crate::collection_writes::json_to_sql_value;
use crate::db::DbPool;
use crate::decks_reads::rows_map;
use crate::precons::bulk_fetch_by_identifier;
use crate::stats;
use crate::AppState;

use super::csv::parse_third_party_csv;
use super::v8json::v8_json_parse_error;
use super::{
    axios_message, import_failed, js_to_string_opt, node_bind, node_sqlite_message, orf,
    rejected_row, replay_post, str_or_empty_coalesce,
};

/// bigJson (server.js) — mounted for /api/import AFTER the auth gate.
const BIG_BODY_LIMIT: usize = 15 * 1024 * 1024;

/// The printing values a row may carry (anything else is rejected).
const ALLOWED_PRINTINGS: [&str; 2] = ["Normal", "Holofoil"];

/// The bind-style function: hybrid uses the native JSON mapping,
/// standalone node-sqlite3 fidelity (`node_bind`).
type BindFn = fn(&Value) -> SqlValue;

/// Failure-injection hook for the unit tests (see `import_transaction`).
type TxHook<'a> = Option<&'a dyn Fn(&rusqlite::Connection) -> rusqlite::Result<()>>;

// ---------------------------------------------------------------------------
// POST /api/import
// ---------------------------------------------------------------------------

/// route-local parseCSVLine (quote chars consumed, fields trimmed).
fn parse_csv_line(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for c in line.chars() {
        if c == '"' {
            in_quotes = !in_quotes;
        } else if c == ',' && !in_quotes {
            out.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    out.push(cur.trim().to_string());
    out
}

/// `.replace(/^"|"$/g, '')` — at most one leading and one trailing quote.
fn strip_outer_quotes(s: &str) -> String {
    let mut t = s;
    if let Some(rest) = t.strip_prefix('"') {
        t = rest;
    }
    if let Some(rest) = t.strip_suffix('"') {
        t = rest;
    }
    t.to_string()
}

/// Everything the auth gate produced before the mode-specific flow.
struct PreparedBody {
    pool: Arc<DbPool>,
    headers: HeaderMap,
    user_id: i64,
    body_req: Value,
    body_obj: Map<String, Value>,
}

/// What the payload carries before mode parsing: `format` and `data` raw
/// values plus the lower-cased mode decision (isJson).
struct ImportPayload {
    format: Option<Value>,
    data: Option<Value>,
    is_json_mode: bool,
}

/// Shared replay context: everything a hybrid-mode "Node answers this"
/// replay needs, plus the standalone flag computed once per request.
struct ReplayCtx<'a> {
    st: AppState,
    headers: HeaderMap,
    body_req: &'a Value,
    standalone: bool,
}

impl ReplayCtx<'_> {
    /// Hybrid mode: the request is answered by Node verbatim.
    async fn replay(&self) -> Response {
        replay_post(self.st.clone(), &self.headers, "/api/import", self.body_req).await
    }
}

/// Outcome of the per-row `card_cache` probe.
enum Probe {
    /// Row found in `card_cache` (returned map).
    Cached(Map<String, Value>),
    /// No supplied id, or no cache row — the Scryfall path decides.
    Absent,
    /// The probe short-circuits the whole request (500/replay response).
    Early(Response),
}

/// A row Scryfall matched: the prepared-row id plus the authoritative card.
struct MatchedRow {
    id: Value,
    id_str: String,
    card: Map<String, Value>,
}

/// One raw row's classification inside the validation loop.
enum RowOutcome {
    /// Prepared with a resolved card id (from the cache).
    Prepared(Value),
    /// Prepared AND authoritative (freshly Scryfall-resolved card map).
    Matched(MatchedRow),
    /// Rejected: pre-built rejected-row payload.
    Rejected(Value),
    /// The row short-circuits the whole request (500/replay response).
    Early(Response),
}

/// The validation loop's accumulators: prepared rows, per-card
/// authoritative maps (Map set: value overwritten, position kept) and the
/// rejected-row payloads.
#[derive(Default)]
struct RowBuckets {
    rejected: Vec<Value>,
    prepared: Vec<(Map<String, Value>, Value)>, // (item, cardId)
    authoritative: Vec<(String, Map<String, Value>)>,
    auth_pos: HashMap<String, usize>,
}

impl RowBuckets {
    /// Record a Scryfall-matched row: prepared + authoritative bookkeeping.
    fn push_matched(&mut self, item_obj: &Map<String, Value>, m: MatchedRow) {
        self.prepared.push((item_obj.clone(), m.id));
        if let Some(&p) = self.auth_pos.get(&m.id_str) {
            self.authoritative[p].1 = m.card;
        } else {
            self.auth_pos
                .insert(m.id_str.clone(), self.authoritative.len());
            self.authoritative.push((m.id_str, m.card));
        }
    }
}

/// The per-row validation loop. An `Err` is the whole-request short-circuit
/// (500/replay) one row produced.
async fn classify_rows(
    ctx: &ReplayCtx<'_>,
    pool: &Arc<DbPool>,
    raw_items: &[Value],
) -> Result<RowBuckets, Box<Response>> {
    // Per-row validation — fields read straight off rawItems[i]. For CSV that
    // IS the strategy-mapped row (parseThirdPartyCSV runs exactly ONCE, at
    // parse time); for JSON it is the raw body item. There is no second
    // mapping pass and no separate cardData.
    let mut buckets = RowBuckets::default();
    for (i, item) in raw_items.iter().enumerate() {
        // String(item.game ?? '') — only a NULL item throws at property
        // access (V8 text pinned verbatim; undefined is folded by ??).
        let empty = Map::new();
        let item_obj: &Map<String, Value> = match item {
            Value::Object(m) => m,
            Value::Null => {
                let res = import_failed("Cannot read properties of null (reading 'game')");
                return Err(Box::new(res));
            }
            _ => &empty,
        };
        if let Some(row) = row_rejection(item_obj, i) {
            buckets.rejected.push(row);
            continue;
        }
        // const suppliedId = item.card_id || item.id || null
        let supplied = orf(item_obj, &["card_id", "id"], Value::Null);
        match classify_row(ctx, pool, i, item_obj, supplied).await {
            RowOutcome::Prepared(id) => buckets.prepared.push((item_obj.clone(), id)),
            RowOutcome::Matched(m) => buckets.push_matched(item_obj, m),
            RowOutcome::Rejected(row) => buckets.rejected.push(row),
            RowOutcome::Early(res) => return Err(Box::new(res)),
        }
    }
    Ok(buckets)
}

/// POST /api/import — routes/importExport.js POST /import. bigJson mounts
/// AFTER the auth gate (server.js), so auth answers before body parsing.
pub async fn route_import(State(st): State<AppState>, req: Request) -> Response {
    if !st.owns("export") {
        return crate::proxy(State(st), req).await;
    }
    if req.method() != Method::POST {
        return crate::collection_writes::unowned(st, req).await;
    }
    let prepared = match authorize_and_read(st.clone(), req).await {
        Ok(p) => p,
        Err(res) => return *res,
    };
    let PreparedBody {
        pool,
        headers,
        user_id,
        body_req,
        body_obj,
    } = prepared;
    let payload = match inspect_payload(&body_obj) {
        Ok(p) => p,
        Err(res) => return *res,
    };
    let raw_items = match parse_raw_items(&st, &headers, &body_req, &payload).await {
        Ok(v) => v,
        Err(res) => return *res,
    };
    let ctx = ReplayCtx {
        st: st.clone(),
        headers: headers.clone(),
        body_req: &body_req,
        standalone: st.cfg.node_upstream.is_empty(),
    };
    let buckets = match classify_rows(&ctx, &pool, &raw_items).await {
        Ok(b) => b,
        Err(res) => return *res,
    };

    if !buckets.rejected.is_empty() {
        return rejected_import_response(&buckets.rejected, raw_items.len());
    }

    // Bind-time fidelity: node-sqlite3 throws on object/array/boolean binds
    // ("Invalid data type") and the whole request 500s with driver text →
    // Node answers those; non-finite numbers ride the same forward (Node
    // binds Infinity/NaN as REAL, the driver text for rejects differs).
    // Standalone binds exactly like node-sqlite3 (node_bind); a JSON body
    // can never carry a non-finite number.
    if !ctx.standalone && has_unbindable_binds(&buckets.prepared) {
        return ctx.replay().await;
    }

    commit_import(
        &ctx,
        &pool,
        user_id,
        buckets.authoritative,
        &buckets.prepared,
    )
    .await
}

/// Auth gate (authMiddleware runs before the big body reader in server.js)
/// plus the body read; answers before body parsing.
async fn authorize_and_read(st: AppState, req: Request) -> Result<PreparedBody, Box<Response>> {
    let Some(pool) = st.db.clone() else {
        return Err(Box::new(crate::proxy(State(st), req).await));
    };
    let headers: HeaderMap = req.headers().clone();
    let token = bearer_token(&headers).map(str::to_string);
    let user = match authenticate_async(&pool, token.as_deref(), false).await {
        Ok(u) => u,
        Err(res) => return Err(Box::new(res)),
    };
    let (body_req, early) = crate::precons::read_json_body(req, BIG_BODY_LIMIT).await;
    if let Some(res) = early {
        return Err(Box::new(res));
    }
    let body_obj: Map<String, Value> = body_req.as_object().cloned().unwrap_or_default();
    Ok(PreparedBody {
        pool,
        headers,
        user_id: user.id,
        body_req,
        body_obj,
    })
}

/// `const { format = 'internal', data } = req.body` and
/// `const isJson = format.toLowerCase() === 'json'` — the V8 type errors
/// answer verbatim.
fn inspect_payload(body_obj: &Map<String, Value>) -> Result<ImportPayload, Box<Response>> {
    let format: Option<Value> = body_obj.get("format").cloned();
    let payload_data = body_obj.get("data").cloned();
    if !payload_data.as_ref().is_some_and(truthy) {
        return Err(Box::new(crate::precons::json_error(
            StatusCode::BAD_REQUEST,
            "No data provided",
        )));
    }
    let is_json_mode = match &format {
        None => false,
        Some(Value::String(s)) => s.to_lowercase() == "json",
        Some(Value::Null) => {
            // V8: Cannot read properties of null (reading 'toLowerCase')
            return Err(Box::new(import_failed(
                "Cannot read properties of null (reading 'toLowerCase')",
            )));
        }
        Some(_) => {
            return Err(Box::new(import_failed(
                "format.toLowerCase is not a function",
            )));
        }
    };
    Ok(ImportPayload {
        format,
        data: payload_data,
        is_json_mode,
    })
}

/// Mode dispatch: JSON items or the CSV text parse.
async fn parse_raw_items(
    st: &AppState,
    headers: &HeaderMap,
    body_req: &Value,
    payload: &ImportPayload,
) -> Result<Vec<Value>, Box<Response>> {
    if payload.is_json_mode {
        parse_json_items(st.clone(), headers, body_req, payload.data.as_ref()).await
    } else {
        parse_csv_items(payload.data.as_ref(), payload.format.as_ref())
    }
}

/// JSON mode: `JSON.parse(data)` when data is a string (the V8 parse-failure
/// text is Node-authored in hybrid, synthesized standalone), else the value
/// itself; a non-array result is the 400 "Invalid data payload".
async fn parse_json_items(
    st: AppState,
    headers: &HeaderMap,
    body_req: &Value,
    input: Option<&Value>,
) -> Result<Vec<Value>, Box<Response>> {
    let parsed = match input {
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
            // V8's JSON.parse failure text: hybrid lets Node author
            // it; standalone synthesizes the V8 (Node 22) message.
            Err(_) if st.cfg.node_upstream.is_empty() => {
                let msg =
                    v8_json_parse_error(s).unwrap_or_else(|| "Unexpected end of JSON input".into());
                return Err(Box::new(import_failed(&msg)));
            }
            Err(_) => {
                return Err(Box::new(
                    replay_post(st, headers, "/api/import", body_req).await,
                ))
            }
            Ok(v) => v,
        },
        Some(v) => v.clone(),
        None => Value::Null,
    };
    match parsed {
        Value::Array(a) => Ok(a),
        _ => Err(Box::new(crate::precons::json_error(
            StatusCode::BAD_REQUEST,
            "Invalid data payload",
        ))),
    }
}

/// CSV mode: split lines, header row + value rows into String-valued maps,
/// then the one-shot third-party strategy mapping.
fn parse_csv_items(
    input: Option<&Value>,
    format: Option<&Value>,
) -> Result<Vec<Value>, Box<Response>> {
    let data_str = match input {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(), // lines = String(data).split('\n') — objects etc. never yield a usable CSV
    };
    let lines: Vec<String> = data_str
        .split('\n')
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() <= 1 {
        return Err(Box::new(crate::precons::json_error(
            StatusCode::BAD_REQUEST,
            "CSV file is empty or missing headers",
        )));
    }
    let header_fields: Vec<String> = parse_csv_line(&lines[0])
        .iter()
        .map(|h| strip_outer_quotes(h))
        .collect();
    let mut parsed_rows: Vec<Map<String, Value>> = Vec::new();
    for line in &lines[1..] {
        let values: Vec<String> = parse_csv_line(line)
            .iter()
            .map(|v| strip_outer_quotes(v))
            .collect();
        if values.len() < header_fields.len() {
            continue;
        }
        let mut row_obj = Map::new();
        for (idx, h) in header_fields.iter().enumerate() {
            row_obj.insert(h.clone(), Value::String(values[idx].clone()));
        }
        parsed_rows.push(row_obj);
    }
    Ok(parse_third_party_csv(
        &parsed_rows,
        &format.cloned().unwrap_or(Value::String("internal".into())),
    ))
}

/// The per-row game/printing validation: the pre-built rejected-row payload
/// when the row must be rejected, `None` to keep it.
fn row_rejection(item_obj: &Map<String, Value>, i: usize) -> Option<Value> {
    let game = str_or_empty_coalesce(item_obj.get("game")).to_lowercase();
    if !game.is_empty() && game != "mtg" {
        return Some(rejected_row(
            i,
            &format!(
                "game '{}' is not supported (this install is MTG-only)",
                js_to_string_opt(item_obj.get("game"))
            ),
        ));
    }
    // item.printing !== undefined && item.printing !== '' &&
    // !['Normal','Holofoil'].includes(item.printing)   (includes === /)
    // — null IS rejected (null !== undefined), only the exact '' skips.
    if let Some(p) = item_obj.get("printing") {
        let skip = matches!(p, Value::String(s) if s.is_empty());
        let allowed = matches!(p, Value::String(s) if ALLOWED_PRINTINGS.contains(&s.as_str()));
        if !skip && !allowed {
            return Some(rejected_row(
                i,
                &format!("printing '{}' is not supported", js_to_string_opt(Some(p))),
            ));
        }
    }
    None
}

/// The per-row `SELECT id FROM card_cache WHERE id = ?` probe (runs only
/// when the supplied id is truthy); driver failures answer per mode.
async fn probe_cached(ctx: &ReplayCtx<'_>, pool: &Arc<DbPool>, supplied: &Value) -> Probe {
    if !truthy(supplied) {
        return Probe::Absent;
    }
    let db = Arc::clone(pool);
    let sid = supplied.clone();
    let standalone = ctx.standalone;
    let got = tokio::task::spawn_blocking(
        move || -> Result<Option<Map<String, Value>>, rusqlite::Error> {
            let conn = db.get()?;
            let bind = if standalone {
                node_bind(&sid)
            } else {
                json_to_sql_value(&sid)
            };
            rows_map(&conn, "SELECT id FROM card_cache WHERE id = ?", &[bind]).map(|mut r| r.pop())
        },
    )
    .await;
    match got {
        Ok(Ok(Some(row))) => Probe::Cached(row),
        Ok(Ok(None)) => Probe::Absent,
        // node-sqlite3 rejects → outer catch → 500 with driver text.
        Ok(Err(e)) if standalone => Probe::Early(import_failed(&node_sqlite_message(&e))),
        Err(_) if standalone => Probe::Early(crate::collection_writes::internal_error()),
        _ => Probe::Early(ctx.replay().await),
    }
}

/// One row's identity resolution: the cached-id pass or the Scryfall bulk
/// lookup. Anything that 500s/replays the whole request comes back as
/// `RowOutcome::Early`.
async fn classify_row(
    ctx: &ReplayCtx<'_>,
    pool: &Arc<DbPool>,
    i: usize,
    item_obj: &Map<String, Value>,
    supplied: Value,
) -> RowOutcome {
    // node-sqlite3 rejects object/array/boolean binds at the probe too
    // (reject → outer catch → 500 driver text); nothing has been
    // written yet — Node answers those.
    // node-sqlite3 6.x actually binds them ('[object Object]' text,
    // bools 0/1 — see node_bind); standalone runs that natively.
    if !ctx.standalone
        && matches!(
            supplied,
            Value::Object(_) | Value::Array(_) | Value::Bool(_)
        )
    {
        return RowOutcome::Early(ctx.replay().await);
    }
    let lookup_present = truthy(&supplied);
    let cached = match probe_cached(ctx, pool, &supplied).await {
        Probe::Absent => None,
        Probe::Cached(c) => Some(c),
        Probe::Early(res) => return RowOutcome::Early(res),
    };
    if let Some(c) = &cached {
        // A cached id has already crossed the Scryfall boundary: use it
        // verbatim. NO cacheCards for this row — Node only caches
        // bulk-resolved matches.
        let id = c.get("id").cloned().unwrap_or(Value::Null);
        return if js_to_string_opt(Some(&id)).starts_with("mtg-") {
            RowOutcome::Prepared(id)
        } else {
            RowOutcome::Rejected(rejected_row(i, "cached card id is not an MTG printing"))
        };
    }
    let lookup_id = if lookup_present {
        supplied
    } else {
        Value::Null
    };
    resolve_uncached_row(ctx, i, item_obj, lookup_id).await
}

/// The Scryfall bulk leg for a row with no cache hit: build the lookup
/// identifier, validate it exists, match exactly one authoritative card.
async fn resolve_uncached_row(
    ctx: &ReplayCtx<'_>,
    i: usize,
    item_obj: &Map<String, Value>,
    lookup_id: Value,
) -> RowOutcome {
    // Uncached: resolve through Scryfall — the payload's name/set/number
    // are not evidence a card is Magic.
    let lookup_set = orf(
        item_obj,
        &["set_code", "set_id"],
        Value::String(String::new()),
    );
    let lookup_num = orf(
        item_obj,
        &["collector_number", "number"],
        Value::String(String::new()),
    );
    let lookup_name = orf(item_obj, &["name"], Value::String(String::new()));
    let has_setnum = truthy(&lookup_set) && truthy(&lookup_num);
    if !truthy(&lookup_id) && !has_setnum && !truthy(&lookup_name) {
        return RowOutcome::Rejected(rejected_row(
            i,
            "card has no MTG identifier Scryfall can validate",
        ));
    }
    let mut lookup = Map::new();
    lookup.insert("id".into(), lookup_id);
    lookup.insert("set_id".into(), lookup_set);
    lookup.insert("number".into(), lookup_num);
    lookup.insert("name".into(), lookup_name);

    let bulk = match bulk_fetch_by_identifier(&ctx.st, std::slice::from_ref(&lookup)).await {
        Ok(b) => b,
        // axios/scry client failure text: Node authors it in hybrid;
        // standalone synthesizes axios' message.
        Err(e) if ctx.standalone => return RowOutcome::Early(import_failed(&axios_message(&e))),
        Err(_) => return RowOutcome::Early(ctx.replay().await),
    };
    match bulk.pairs.first().cloned().map(|(_, card)| card) {
        Some(card) => {
            let id = card.get("id").cloned().unwrap_or(Value::Null);
            let id_str = js_to_string_opt(Some(&id));
            if id_str.starts_with("mtg-") {
                RowOutcome::Matched(MatchedRow { id, id_str, card })
            } else {
                RowOutcome::Rejected(rejected_row(
                    i,
                    "card was not recognized by Scryfall as an MTG printing",
                ))
            }
        }
        None => RowOutcome::Rejected(rejected_row(
            i,
            "card was not recognized by Scryfall as an MTG printing",
        )),
    }
}

/// The all-or-nothing rejection answer for the whole batch.
fn rejected_import_response(rejected: &[Value], total_rows: usize) -> Response {
    let message = format!(
        "Import rejected: {} of {} row(s) are not valid MTG printings. No rows were imported.",
        rejected.len(),
        total_rows
    );
    let mut m = Map::new();
    m.insert("error".into(), Value::String(message));
    m.insert("rejected".into(), Value::Array(rejected.to_vec()));
    crate::precons::json_response(StatusCode::BAD_REQUEST, &m)
}

/// Hybrid bind-time fidelity: would node-sqlite3 choke on (or bind
/// differently than we do for) any prepared row?
fn has_unbindable_binds(prepared: &[(Map<String, Value>, Value)]) -> bool {
    prepared.iter().any(|(item, card_id)| {
        let binds = [
            card_id.clone(),
            orf(item, &["quantity"], Value::from(1)),
            orf(item, &["condition"], Value::String("Near Mint".into())),
            orf(item, &["printing"], Value::String("Normal".into())),
            orf(item, &["language"], Value::String("English".into())),
            orf(item, &["purchase_price"], Value::from(0)),
        ];
        binds.into_iter().any(|b| match b {
            Value::Object(_) | Value::Array(_) | Value::Bool(_) => true,
            Value::Number(n) => !n.as_f64().is_some_and(f64::is_finite),
            _ => false,
        })
    })
}

/// The prepared rows' bind vectors (`card_id`, quantity, condition, printing,
/// language, `purchase_price`, `user_id`).
fn build_import_rows(
    prepared: &[(Map<String, Value>, Value)],
    uid: i64,
    bindf: BindFn,
) -> Vec<Vec<SqlValue>> {
    prepared
        .iter()
        .map(|(item, card_id)| {
            vec![
                bindf(card_id),
                bindf(&orf(item, &["quantity"], Value::from(1))),
                bindf(&orf(
                    item,
                    &["condition"],
                    Value::String("Near Mint".into()),
                )),
                bindf(&orf(item, &["printing"], Value::String("Normal".into()))),
                bindf(&orf(item, &["language"], Value::String("English".into()))),
                bindf(&orf(item, &["purchase_price"], Value::from(0))),
                SqlValue::Integer(uid),
            ]
        })
        .collect()
}

/// The write leg: bind the prepared rows, run the transaction, then either
/// answer with the driver text (standalone), replay to Node (hybrid), or
/// return the success payload.
async fn commit_import(
    ctx: &ReplayCtx<'_>,
    pool: &Arc<DbPool>,
    uid: i64,
    authoritative: Vec<(String, Map<String, Value>)>,
    prepared: &[(Map<String, Value>, Value)],
) -> Response {
    let count = prepared.len() as i64;
    let db = Arc::clone(pool);
    let cards: Vec<Map<String, Value>> = authoritative.into_iter().map(|(_, c)| c).collect();
    let bindf: BindFn = if ctx.standalone {
        node_bind
    } else {
        json_to_sql_value
    };
    let rows = build_import_rows(prepared, uid, bindf);
    let tx_ok =
        tokio::task::spawn_blocking(move || import_transaction(&db, &cards, &rows, None)).await;
    if !matches!(tx_ok, Ok(Ok(()))) {
        // Node's withTransaction rolls back and the catch 500s with the
        // sqlite3 error text — nothing persisted. Hybrid: Node answers for
        // real; standalone synthesizes node-sqlite3's message.
        if ctx.standalone {
            return match tx_ok {
                Ok(Err(msg)) => import_failed(&msg),
                _ => crate::collection_writes::internal_error(),
            };
        }
        return ctx.replay().await;
    }

    let mut out = Map::new();
    out.insert("success".into(), Value::Bool(true));
    out.insert("count".into(), Value::from(count));
    out.insert(
        "message".into(),
        Value::String(format!("Successfully imported {count} items.")),
    );
    // INFALLIBLE: serializing a serde_json::Value (string keys only) cannot fail
    let bytes = serde_json::to_vec(&Value::Object(out.clone())).expect("Value serializes");
    // statsCache.invalidateOnWrite twin on the native success response
    // (same established pattern as the other write groups).
    stats::on_proxied_write(&ctx.st, &Method::POST, "/api/import", &ctx.headers);
    crate::decks_reads::json_read_response(&ctx.headers, bytes, Vec::<(String, String)>::new())
}

/// The /import write transaction, extracted from the `spawn_blocking` leg so
/// the `COMMIT`-failure rollback is unit-testable. `Node`'s `withTransaction`
/// rolls back on a failing statement AND on a failing `COMMIT`; a pooled
/// connection returned to the pool inside an open transaction holds the WAL
/// write lock against every later writer (same class as the `admin_users`
/// DELETE pool-leak note).
///
/// `after_begin` exists only for the unit tests: it runs inside the opened
/// transaction (`PRAGMA defer_foreign_keys` is transaction-scoped, so a
/// COMMIT-time failure injection has to land after the BEGIN). Production
/// passes `None`.
fn import_transaction(
    db: &DbPool,
    cards: &[Map<String, Value>],
    rows: &[Vec<SqlValue>],
    after_begin: TxHook<'_>,
) -> Result<(), String> {
    let conn = db.get().map_err(|e| format!("SQLITE_ERROR: {e}"))?;
    conn.execute_batch("BEGIN IMMEDIATE TRANSACTION")
        .map_err(|e| node_sqlite_message(&e))?;
    let result = (|| -> rusqlite::Result<()> {
        if let Some(f) = after_begin {
            f(&conn)?;
        }
        cache_normalized_cards(&conn, cards)?;
        let mut stmt = conn.prepare_cached(
            "INSERT INTO collection (card_id, quantity, condition, printing, language, purchase_price, user_id, added_at) VALUES (?, ?, ?, ?, ?, ?, ?, CURRENT_TIMESTAMP)",
        )?;
        for r in rows {
            stmt.execute(rusqlite::params_from_iter(r.iter()))?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => match conn.execute_batch("COMMIT") {
            Ok(()) => Ok(()),
            Err(e) => {
                conn.execute_batch("ROLLBACK").ok();
                Err(node_sqlite_message(&e))
            }
        },
        Err(e) => {
            conn.execute_batch("ROLLBACK").ok();
            Err(node_sqlite_message(&e))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_csv_line_quotes_and_commas() {
        // quote chars are CONSUMED, commas inside quotes do not split,
        // every field is trimmed.
        assert_eq!(parse_csv_line("a, b ,\"c,d\""), vec!["a", "b", "c,d"]);
        // `""` toggles twice — the doubled quotes leave inQuotes TRUE, so
        // the comma after them is ABSORBED (naive-parser quirk, pinned).
        assert_eq!(
            parse_csv_line("\"He said \"\"hi\"\"\",x"),
            vec!["He said hi", "x"]
        );
        assert_eq!(parse_csv_line(""), vec![""]);
        // an unbalanced quote keeps quote mode ON: the comma never splits.
        assert_eq!(parse_csv_line("a\"b,c"), vec!["ab,c"]);
        assert_eq!(strip_outer_quotes("\"x\""), "x");
        assert_eq!(strip_outer_quotes("\"\"x\"\""), "\"x\"");
    }
}

#[cfg(test)]
mod import_tx_tests {
    //! LANE-B review H1/H2-writes (export.rs leg): the /import transaction
    //! must ROLLBACK when the COMMIT statement itself fails. Red before the
    //! fix: `Ok(()) => conn.execute_batch("COMMIT").map_err(|_| ())` left
    //! the pooled connection inside an open transaction, holding the WAL
    //! write lock against every later writer.

    use super::*;
    use crate::db::DbPool;

    fn pool_with_schema(tag: &str) -> (tempfile::TempDir, DbPool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{tag}.db"));
        // DbPool opens READ_WRITE without CREATE — the file must exist
        // (same convention as db.rs temp_db).
        rusqlite::Connection::open(&path).unwrap();
        let pool = DbPool::open(path, 1).unwrap();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                "CREATE TABLE users (id INTEGER PRIMARY KEY AUTOINCREMENT, username TEXT UNIQUE NOT NULL, password_hash TEXT NOT NULL);
                 CREATE TABLE card_cache (
                   id TEXT PRIMARY KEY, oracle_id TEXT, scryfall_search_eligible INTEGER,
                   name TEXT, supertype TEXT, subtypes TEXT, types TEXT, rarity TEXT,
                   set_id TEXT, set_name TEXT, number TEXT, image_url TEXT,
                   price_trend REAL, price_normal REAL, price_holofoil REAL, price_etched REAL,
                   cmc REAL, color_identity TEXT, language TEXT, printed_name TEXT,
                   tcgplayer_url TEXT, cardmarket_url TEXT, tcgplayer_product_id INTEGER,
                   price_currency TEXT, price_source TEXT, oracle_text TEXT, oracle_faces TEXT,
                   price_estimated INTEGER NOT NULL DEFAULT 0,
                   last_updated DATETIME DEFAULT CURRENT_TIMESTAMP
                 );
                 CREATE TABLE collection (
                   id INTEGER PRIMARY KEY AUTOINCREMENT,
                   card_id TEXT NOT NULL,
                   quantity INTEGER DEFAULT 1,
                   condition TEXT, printing TEXT, language TEXT,
                   purchase_price REAL,
                   user_id INTEGER REFERENCES users(id),
                   added_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                   FOREIGN KEY(card_id) REFERENCES card_cache(id)
                 );
                 INSERT INTO users (id, username, password_hash) VALUES (1, 'u', 'x');",
            )
            .unwrap();
        }
        (dir, pool)
    }

    fn import_row(card_id: &str) -> Vec<SqlValue> {
        vec![
            SqlValue::Text(card_id.into()),
            SqlValue::Integer(1),
            SqlValue::Text("Near Mint".into()),
            SqlValue::Text("Normal".into()),
            SqlValue::Text("English".into()),
            SqlValue::Real(0.0),
            SqlValue::Integer(1),
        ]
    }

    /// Failure injection (not a parity surface): `PRAGMA foreign_keys` is a
    /// no-op inside a transaction, and `PRAGMA defer_foreign_keys` is
    /// transaction-scoped (read at COMMIT time) — so BOTH are set on the
    /// pooled connection while it is idle, BEFORE `import_transaction` opens
    /// its BEGIN. With FK checks deferred, the dangling `card_id` insert
    /// succeeds and the violation surfaces from the COMMIT statement
    /// itself, leaving the transaction open — exactly like a `BUSY/IO`
    /// commit failure. (Verified against the same rusqlite 0.37/bundled
    /// build: COMMIT → `SQLITE_CONSTRAINT(787)`, `is_autocommit` stays false.)
    fn fail_the_commit(pool: &DbPool) {
        {
            let conn = pool.get().unwrap();
            conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        }
        // cards EMPTY on purpose: cache_normalized_cards would otherwise
        // insert 'dangling' into card_cache and the FK would be satisfied.
        let cards: Vec<Map<String, Value>> = Vec::new();
        let defer = |c: &rusqlite::Connection| c.execute_batch("PRAGMA defer_foreign_keys = ON;");
        assert!(
            import_transaction(pool, &cards, &[import_row("dangling")], Some(&defer)).is_err(),
            "deferred FK must fail the COMMIT"
        );
    }

    #[test]
    fn commit_failure_rolls_the_pooled_connection_back() {
        let (_d, pool) = pool_with_schema("commitfail");
        fail_the_commit(&pool);
        let conn = pool.get().unwrap();
        assert!(
            conn.is_autocommit(),
            "pooled conn still inside a transaction after failed COMMIT"
        );
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM collection", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "failed import must persist nothing");
        // Connection must be immediately usable for the next writer.
        conn.execute_batch("BEGIN IMMEDIATE; INSERT INTO users (username, password_hash) VALUES ('v','x'); COMMIT;")
            .unwrap();
    }

    #[test]
    fn positive_control_successful_import_commits_and_stays_clean() {
        // Guards the failure test above from passing vacuously: same rig,
        // FK satisfied → Ok, row persisted, card cached, autocommit ON.
        let (_d, pool) = pool_with_schema("importok");
        {
            let conn = pool.get().unwrap();
            conn.execute_batch("PRAGMA foreign_keys = ON; INSERT INTO card_cache (id, name) VALUES ('ok-1','Card');")
                .unwrap();
        }
        let cards: Vec<Map<String, Value>> = vec![Map::from_iter([(
            "id".to_string(),
            Value::String("ok-1".into()),
        )])];
        import_transaction(&pool, &cards, &[import_row("ok-1")], None).unwrap();
        let conn = pool.get().unwrap();
        assert!(conn.is_autocommit());
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM collection WHERE card_id = 'ok-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "successful import must persist the row");
    }
}
