//! Native port of the card-list READ routes from `backend/src/routes/lists.js`:
//! `GET /` (list collection, routes/lists.js:33), `GET /card-matches` (:71),
//! `GET /:id` (detail, :153) and `GET /:id/cardlist` (text export, :233).
//! Mounted under the `lists_reads` name in `RUST_ROUTES`; every other
//! /api/lists route (POSTs, PUTs, DELETEs, /order, cheapest-printings,
//! printing, bulk, remove-from-collection) stays proxied to Node untouched —
//! the /api/lists/{id} dispatcher answers GET natively and forwards every
//! other method, so shapes are never 405'd here.
//!
//! Every status, body and message was written against the actual Node source
//! (routes/lists.js, utils/deckPricing.js getListMinimumValues/computeMinimumValues/
//! deckCurrentPrintValues, utils/priceHelpers.js parseCardRow,
//! shared/cardListText.js buildCardListText, utils/cardIdentity.js sqlCardKey)
//! plus live byte-pinning against the :3312 container (lr_* parity cases).
//!
//! Key JS semantics reproduced deliberately:
//!   * `res.json`'s Express-default weak `ETag` + `If-None-Match/304` with the
//!     `fresh@0.5.2` standalone-no-cache gate (shared twin in `decks_reads`).
//!   * `GET /card-matches`' answer object is keyed by numeric `list_id` — a JS
//!     object orders integer-like keys ASCENDING NUMERICALLY regardless of
//!     insertion order, so the Rust build sorts keys as i64 before serialise.
//!   * `short/absent` `q` (<2 chars after trim) answers `{}` without touching
//!     the DB; LIKE metacharacters in q are backslash-escaped (ESCAPE '\').
//!   * detail: no parseInt gate (a non-numeric id simply finds no row -> 404);
//!     the unresolved gate answers 422 with the LIST wording, not the deck's;
//!     totals come from getListMinimumValues over [Number(id)] (raw param,
//!     JS Number semantics, non-safe-integers filtered) plus
//!     deckCurrentPrintValues over the PER-ROW (unfolded) `list_cards` rows.
//!   * cardlist: `res.type('text/plain').send(text)` — text/plain ETag/304
//!     path; `?missing=1` gates the owned CTE (`WHERE ? = 1`) so quantities
//!     become requested-minus-owned and covered lines drop out; detailed
//!     style renders `qty Name (SET) num` from `cc.set_id/cc.number`.
//!   * buildCardListText: `parseInt(quantity,10)` NaN -> qty 1, qty<=0 line
//!     dropped (filter(Boolean)); name is norm(String(v).trim()) — a null
//!     name still emits "3 " with trailing space (truthy line, kept).

use std::collections::HashMap;

use axum::body::Body;
use axum::extract::Request;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use rusqlite::types::Value as SqlValue;
use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::collection::{body_etag, etag_matches, gzip_bytes, json_num, wants_encoding};
use crate::collection_writes::{js_parse_int_v, js_to_string, json_error, tr};
use crate::decks_reads::{
    chunked, current_printing_price, deck_current_print_values, empty_deck_minimum_value,
    fresh_allows_304, get_cheapest_prices, guard_get, js_number, json_read_response, one_row,
    parse_card_row, round_cents, rows_map, sql_card_key,
};
use crate::AppState;

// ---------------------------------------------------------------------------
// Route entries
// ---------------------------------------------------------------------------

/// GET /api/lists (routes/lists.js:33). Anything else on the shape proxies.
pub async fn handle_collection(State(st): State<AppState>, req: Request) -> Response {
    guard_get(st, req, "lists_reads", |pool, headers, user| async move {
        let outcome = tokio::task::spawn_blocking(move || {
            let conn = pool.get().map_err(|e| {
                tracing::error!(error = %e, "lists_reads: pool");
            })?;
            build_list_collection(&conn, user.id).map_err(|e| {
                tracing::error!(error = %e, "lists_reads: collection build");
            })
        })
        .await;
        match outcome {
            Ok(Ok(raw)) => json_read_response(&headers, raw, Vec::<(String, String)>::new()),
            _ => json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to retrieve lists",
            ),
        }
    })
    .await
}

/// GET /api/lists/card-matches (routes/lists.js:71).
pub async fn handle_card_matches(State(st): State<AppState>, req: Request) -> Response {
    card_matches(st, req, "lists_reads", LIST_MATCH_SQL).await
}

/// GET /api/decks/card-matches: same contract as the list twin, keyed by deck
/// id, so the Decks index search also finds decks holding a card.
pub async fn handle_deck_card_matches(State(st): State<AppState>, req: Request) -> Response {
    card_matches(st, req, "decks_reads", DECK_MATCH_SQL).await
}

async fn card_matches(
    st: AppState,
    req: Request,
    group: &'static str,
    sql: &'static str,
) -> Response {
    let uri = req.uri().clone();
    guard_get(st, req, group, move |pool, headers, user| async move {
        // const q = String(req.query.q || '').trim(); if (q.length < 2) return res.json({});
        let q = qs_string(uri.query(), "q").trim().to_string();
        // JS string length counts UTF-16 code units — one astral char
        // (surrogate pair) is length 2 and DOES reach the LIKE query.
        if q.encode_utf16().count() < 2 {
            return json_read_response(&headers, b"{}".to_vec(), Vec::<(String, String)>::new());
        }
        // const like = `%${q.replace(/[\\%_]/g, ch => `\\${ch}`)}%`
        let mut escaped = String::new();
        for ch in q.chars() {
            if ch == '\\' || ch == '%' || ch == '_' {
                escaped.push('\\');
            }
            escaped.push(ch);
        }
        let like = format!("%{escaped}%");
        let outcome = tokio::task::spawn_blocking(move || {
            let conn = pool.get().map_err(|e| {
                tracing::error!(error = %e, "lists_reads: pool");
            })?;
            build_card_matches(&conn, sql, user.id, &like).map_err(|e| {
                tracing::error!(error = %e, "lists_reads: card-matches build");
            })
        })
        .await;
        match outcome {
            Ok(Ok(raw)) => json_read_response(&headers, raw, Vec::<(String, String)>::new()),
            _ => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to search lists"),
        }
    })
    .await
}

/// Dispatcher for `/api/lists/{id}`: GET is owned by `lists_reads`, PUT/DELETE by
/// `lists_writes` (iter-32); every other method forwards, so shapes never 405.
pub async fn route_entry(
    Path(id): Path<String>,
    State(st): State<AppState>,
    req: Request,
) -> Response {
    if req.method() == Method::GET && st.owns("lists_reads") {
        return handle_detail(Path(id), State(st), req).await;
    }
    if st.owns("lists_writes") {
        match *req.method() {
            Method::PUT => {
                return crate::lists_writes::handle_update(Path(id), State(st), req).await
            }
            Method::DELETE => {
                return crate::lists_writes::handle_delete(Path(id), State(st), req).await
            }
            _ => {}
        }
    }
    crate::proxy(State(st), req).await
}

/// GET /api/lists/:id (routes/lists.js:153).
pub async fn handle_detail(
    Path(id): Path<String>,
    State(st): State<AppState>,
    req: Request,
) -> Response {
    guard_get(st, req, "lists_reads", move |pool, headers, user| async move {
        let outcome = tokio::task::spawn_blocking(move || {
            let conn = pool.get().map_err(|e| {
                tracing::error!(error = %e, "lists_reads: pool");
                ListError::Db
            })?;
            build_list_detail(&conn, &id, user.id)
        })
        .await;
        match outcome {
            Ok(Ok(raw)) => json_read_response(&headers, raw, Vec::<(String, String)>::new()),
            Ok(Err(ListError::NotFound)) => json_error(StatusCode::NOT_FOUND, "List not found"),
            Ok(Err(ListError::Unresolved)) => json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "This list contains cards whose details are unavailable. Remove or re-import them before continuing.",
            ),
            Ok(Err(ListError::Db)) | Err(_) => {
                json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to retrieve list details")
            }
        }
    })
    .await
}

/// GET /api/lists/:id/cardlist (routes/lists.js:233).
pub async fn handle_cardlist(
    Path(id): Path<String>,
    State(st): State<AppState>,
    req: Request,
) -> Response {
    let uri = req.uri().clone();
    guard_get(st, req, "lists_reads", move |pool, headers, user| async move {
        // Node: style = req.query.style === 'detailed' ? 'detailed' : 'plain';
        //       missingOnly = req.query.missing === '1'.
        let style = if qs_equals(uri.query(), "style", "detailed") {
            CardListStyle::Detailed
        } else {
            CardListStyle::Plain
        };
        let owned = if qs_equals(uri.query(), "missing", "1") { OwnedGate::On } else { OwnedGate::Off };
        let outcome = tokio::task::spawn_blocking(move || {
            let conn = pool.get().map_err(|e| {
                tracing::error!(error = %e, "lists_reads: pool");
                ListError::Db
            })?;
            build_list_cardlist(&conn, &id, user.id, style, owned)
        })
        .await;
        match outcome {
            Ok(Ok(text)) => text_read_response(&headers, text.as_bytes()),
            Ok(Err(ListError::NotFound)) => json_error(StatusCode::NOT_FOUND, "List not found"),
            Ok(Err(ListError::Unresolved)) => json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "This list contains cards whose details are unavailable. Remove or re-import them before exporting.",
            ),
            Ok(Err(ListError::Db)) | Err(_) => {
                json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to build card list")
            }
        }
    })
    .await
}

// ---------------------------------------------------------------------------
// Query-string helper — qs (express default 'extended') twin for the three
// keys this group reads. Live-pinned against the container's own qs:
//   repeated `key=` -> ARRAY, so `style === 'detailed'` / `missing === '1'`
//   are FALSE for arrays (a repeated key can never select a mode);
//   `q[]=v` pushes; scalar+`q[]=` mixes into one array (qs merges);
//   `q[k]=v` -> object -> String() = '[object Object]' (still searched);
//   array q stringifies through Array.join(',') before the trim/length gate;
//   ';' is NOT a delimiter; valueless `key` -> '' (falsy, not '1').
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
pub(crate) enum QsVal {
    Missing,
    Scalar(String),
    Array(Vec<String>),
    Obj,
}

pub(crate) fn qs_get(query: Option<&str>, key: &str) -> QsVal {
    let Some(q) = query else {
        return QsVal::Missing;
    };
    let mut result: Option<QsVal> = None;
    for (k, v) in form_urlencoded::parse(q.as_bytes()) {
        // Bracket forms: `key[]` pushes onto the array; a numeric index
        // within qs's arrayLimit (`key[0]`..`key[20]`) pushes too (container
        // qs probe: q[0]=urza -> {q:['urza']} -> String() 'urza'); any other
        // `key[...]` makes the value an object. Sparse index holes
        // (q[5]=x -> ',,,,x' through Array.join on a holey array) are NOT
        // modelled — no route here distinguishes them and no parity case
        // uses them; pushing keeps the value a plain scalar/array slot.
        let (base, push) = match k.split_once('[') {
            None => (k.as_ref(), None),
            Some((base, rest)) => {
                let idx = rest.strip_suffix(']').unwrap_or("");
                let numeric = !idx.is_empty()
                    && idx.len() <= 2
                    && idx.chars().all(|c| c.is_ascii_digit())
                    && idx.parse::<u32>().is_ok_and(|n| n <= 20);
                if rest != "]" && !numeric {
                    if base == key {
                        result = Some(QsVal::Obj);
                    }
                    continue;
                }
                (base, Some(true))
            }
        };
        if base != key || result == Some(QsVal::Obj) {
            continue;
        }
        let push = push.unwrap_or(false);
        result = Some(match result.take() {
            None if push => QsVal::Array(vec![v.into_owned()]),
            None => QsVal::Scalar(v.into_owned()),
            Some(QsVal::Scalar(s)) => QsVal::Array(vec![s, v.into_owned()]),
            Some(QsVal::Array(mut a)) => {
                a.push(v.into_owned());
                QsVal::Array(a)
            }
            Some(QsVal::Obj) => QsVal::Obj,
            Some(QsVal::Missing) => QsVal::Missing,
        });
    }
    result.unwrap_or(QsVal::Missing)
}

/// `String(req.query[key] || '')` — arrays join with commas, objects stringify
/// to '[object Object]', absent/'' are empty.
pub(crate) fn qs_string(query: Option<&str>, key: &str) -> String {
    match qs_get(query, key) {
        QsVal::Scalar(s) => s,
        QsVal::Array(v) => v.join(","),
        QsVal::Obj => "[object Object]".to_string(),
        QsVal::Missing => String::new(),
    }
}

/// `req.query[key] === expected` — never true for arrays or objects.
pub(crate) fn qs_equals(query: Option<&str>, key: &str, expected: &str) -> bool {
    matches!(qs_get(query, key), QsVal::Scalar(v) if v == expected)
}

/// `key in req.query` — distinguishes an absent key (undefined) from an
/// empty-string value, which Number()/truthiness disagree about.
pub(crate) fn qs_has(query: Option<&str>, key: &str) -> bool {
    !matches!(qs_get(query, key), QsVal::Missing)
}

// ---------------------------------------------------------------------------
// Shared DB helpers
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum ListError {
    NotFound,
    Unresolved,
    Db,
}

/// Uniform DB-layer failure (H-ERR-3): the original error is logged with its
/// site, then collapsed to the single `ListError::Db` the routes already map
/// to a 500 — status codes and bodies are unchanged.
fn list_db_error(context: &str, error: impl std::fmt::Debug) -> ListError {
    tracing::error!(error = ?error, "lists_reads: {context}");
    ListError::Db
}

/// unresolvedListCardCount (routes/lists.js:14) — `Number(row && row.count) || 0`.
fn unresolved_list_card_count(conn: &Connection, list_id: &str) -> Result<f64, ListError> {
    let row = one_row(
        conn,
        "
    SELECT COUNT(*) AS count
    FROM list_cards lc
    LEFT JOIN card_cache cc ON cc.id = lc.card_id
    WHERE lc.list_id = ? AND lc.quantity > 0 AND cc.id IS NULL
  ",
        &[SqlValue::Text(list_id.to_string())],
    )
    .map_err(|e| list_db_error("unresolved card count", e))?;
    let n = row
        .as_ref()
        .and_then(|r| r.get("count"))
        .and_then(js_number_or)
        .unwrap_or(0.0);
    Ok(n)
}

fn js_number_or(v: &Value) -> Option<f64> {
    let n = js_number(Some(v));
    if n.is_nan() {
        None
    } else {
        Some(n)
    }
}

/// getListMinimumValues + computeMinimumValues (list flavour) — same fold as
/// `decks_reads::get_deck_minimum_values` over the `list_cards` table. `ids`
/// are already the JS `map(Number).filter(Number.isSafeInteger)` normalisation
/// results.
fn get_list_minimum_values(
    conn: &Connection,
    list_ids: &[i64],
) -> Result<HashMap<i64, Map<String, Value>>, rusqlite::Error> {
    let normalized = normalize_list_ids(list_ids);
    if normalized.is_empty() {
        return Ok(HashMap::new());
    }
    let requirements = list_requirements(conn, &normalized)?;
    let card_keys = distinct_requirement_keys(&requirements);
    let cheapest = get_cheapest_prices(conn, &card_keys)?;
    Ok(fold_minimum_values(&requirements, &cheapest, &normalized))
}

/// `[...new Set(ids.filter(i => Math.abs(i) <= MAX_SAFE_INTEGER))]` (the
/// computeMinimumValues entry filter).
fn normalize_list_ids(list_ids: &[i64]) -> Vec<i64> {
    let mut normalized: Vec<i64> = Vec::new();
    for id in list_ids {
        if id.abs() <= 9_007_199_254_740_991 && !normalized.contains(id) {
            normalized.push(*id);
        }
    }
    normalized
}

/// getListRequirements verbatim (chunked IN-list over `list_cards`).
fn list_requirements(
    conn: &Connection,
    ids: &[i64],
) -> Result<Vec<Map<String, Value>>, rusqlite::Error> {
    let mut requirements: Vec<Map<String, Value>> = Vec::new();
    for chunk in chunked(ids, 500) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "
      SELECT
        lc.list_id,
        COALESCE(NULLIF({}, ''), 'missing:' || lc.card_id) AS card_key,
        SUM(lc.quantity) AS quantity
      FROM list_cards lc
      LEFT JOIN card_cache list_cc ON list_cc.id = lc.card_id
      WHERE lc.list_id IN ({placeholders})
        AND lc.quantity > 0
      GROUP BY lc.list_id, card_key
    ",
            sql_card_key("list_cc")
        );
        let params: Vec<SqlValue> = chunk.iter().map(|i| SqlValue::Integer(*i)).collect();
        requirements.extend(rows_map(conn, &sql, &params)?);
    }
    Ok(requirements)
}

/// `[...new Set(requirements.map(r => r.card_key).filter(k => k && !k.startsWith('missing:')))]`
fn distinct_requirement_keys(requirements: &[Map<String, Value>]) -> Vec<String> {
    let mut card_keys: Vec<String> = Vec::new();
    for r in requirements {
        if let Some(Value::String(k)) = r.get("card_key") {
            if !k.is_empty() && !k.starts_with("missing:") && !card_keys.contains(k) {
                card_keys.push(k.clone());
            }
        }
    }
    card_keys
}

/// computeMinimumValues fold: priced lines accrue `quantity * cheapest`,
/// unpriced lines accrue quantity + one unpriced-card-type (per row).
fn fold_minimum_values(
    requirements: &[Map<String, Value>],
    cheapest: &HashMap<String, f64>,
    normalized: &[i64],
) -> HashMap<i64, Map<String, Value>> {
    let mut values: HashMap<i64, (f64, f64, i64)> =
        normalized.iter().map(|id| (*id, (0.0, 0.0, 0))).collect();
    for r in requirements {
        let Some(owner) = r.get("list_id").and_then(Value::as_i64) else {
            continue;
        };
        let Some(value) = values.get_mut(&owner) else {
            continue;
        };
        let quantity = {
            let q = js_number(r.get("quantity"));
            if q.is_nan() {
                0.0
            } else {
                q
            }
        };
        if quantity <= 0.0 {
            continue;
        }
        match r
            .get("card_key")
            .and_then(|v| v.as_str())
            .and_then(|k| cheapest.get(k))
        {
            None => {
                value.1 += quantity;
                value.2 += 1;
            }
            Some(price) => value.0 += quantity * price,
        }
    }
    values
        .into_iter()
        .map(|(id, (minimum, unpriced_cards, unpriced_types))| {
            let mut m = empty_deck_minimum_value();
            m.insert("minimum_value".into(), round_cents(minimum));
            m.insert("unpriced_cards".into(), json_num(unpriced_cards));
            m.insert("unpriced_card_types".into(), Value::from(unpriced_types));
            (id, m)
        })
        .collect()
}

/// JS `Number(str)` then `[...new Set(map(Number).filter(Number.isSafeInteger))]`
/// for a single raw path param (detail's `[Number(id)]`).
fn number_param(id: &str) -> Option<i64> {
    let n = js_number(Some(&Value::String(id.to_string())));
    if n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991f64 {
        Some(n as i64)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// GET /api/lists — list collection (routes/lists.js:33 verbatim SQL)
// ---------------------------------------------------------------------------

const LIST_SQL: &str = "
       SELECT
         l.id, l.name, l.description, l.accent_color, l.icon, l.created_at,
         COUNT(DISTINCT CASE
           WHEN lc.quantity > 0 THEN CASE
             WHEN list_cc.id IS NULL THEN 'missing:' || lc.card_id
             ELSE LOWER(TRIM(COALESCE(list_cc.name, '')))
           END
         END) AS total_card_types,
         COALESCE(SUM(CASE WHEN lc.quantity > 0 THEN lc.quantity ELSE 0 END), 0) AS total_cards,
         COUNT(DISTINCT CASE WHEN lc.quantity > 0 AND list_cc.id IS NULL THEN lc.card_id END) AS unresolved_card_types
       FROM card_lists l
       LEFT JOIN list_cards lc ON l.id = lc.list_id
       LEFT JOIN card_cache list_cc ON list_cc.id = lc.card_id
       WHERE l.user_id = ?
       GROUP BY l.id
       ORDER BY (l.sort_order IS NULL) DESC, l.sort_order ASC, l.created_at DESC
    ";

/// Copy the four minimum-value fields from a fold result onto a response
/// body (missing source/keys answer `null`, like the JS spread of a
/// possibly-empty row).
fn merge_fields<const N: usize>(
    target: &mut Map<String, Value>,
    source: Option<&Map<String, Value>>,
    keys: [&str; N],
) {
    for k in keys {
        target.insert(
            k.into(),
            source
                .and_then(|s| s.get(k))
                .cloned()
                .unwrap_or(Value::Null),
        );
    }
}

fn build_list_collection(conn: &Connection, user_id: i64) -> Result<Vec<u8>, rusqlite::Error> {
    let rows = rows_map(conn, LIST_SQL, &[SqlValue::Integer(user_id)])?;
    let ids: Vec<i64> = rows
        .iter()
        .filter_map(|r| r.get("id").and_then(Value::as_i64))
        .collect();
    let values = get_list_minimum_values(conn, &ids)?;
    let empty_mins = empty_deck_minimum_value();
    let out: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut body = r.clone();
            let mins = r
                .get("id")
                .and_then(Value::as_i64)
                .and_then(|i| values.get(&i));
            merge_fields(
                &mut body,
                Some(mins.unwrap_or(&empty_mins)),
                [
                    "minimum_value",
                    "minimum_value_currency",
                    "unpriced_cards",
                    "unpriced_card_types",
                ],
            );
            Value::Object(body)
        })
        .collect();
    Ok(serde_json::to_vec(&Value::Array(out)).unwrap_or_else(|_| b"[]".to_vec()))
}

// ---------------------------------------------------------------------------
// GET /api/lists/card-matches (routes/lists.js:71)
// ---------------------------------------------------------------------------

const LIST_MATCH_SQL: &str = "
         SELECT DISTINCT lc.list_id AS list_id, cc.name AS name
           FROM card_lists l
           JOIN list_cards lc ON lc.list_id = l.id AND lc.quantity > 0
           JOIN card_cache cc ON cc.id = lc.card_id
          WHERE l.user_id = ? AND cc.name LIKE ? ESCAPE '\\'
          ORDER BY cc.name";

const DECK_MATCH_SQL: &str = "
         SELECT DISTINCT dc.deck_id AS list_id, cc.name AS name
           FROM decks d
           JOIN deck_cards dc ON dc.deck_id = d.id AND dc.quantity > 0
           JOIN card_cache cc ON cc.id = dc.card_id
          WHERE d.user_id = ? AND cc.name LIKE ? ESCAPE '\\'
          ORDER BY cc.name";

fn build_card_matches(
    conn: &Connection,
    sql: &str,
    user_id: i64,
    like: &str,
) -> Result<Vec<u8>, rusqlite::Error> {
    let rows = rows_map(
        conn,
        sql,
        &[SqlValue::Integer(user_id), SqlValue::Text(like.to_string())],
    )?;
    // const out = {}; for (const r of rows) (out[r.list_id] ||= []).push(r.name);
    // JS object: integer-like keys enumerate ASCENDING NUMERICALLY.
    let mut buckets: Vec<(i64, Vec<String>)> = Vec::new();
    for r in &rows {
        let Some(list_id) = r.get("list_id").and_then(Value::as_i64) else {
            continue;
        };
        let name = r
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        match buckets.iter_mut().find(|(k, _)| *k == list_id) {
            Some((_, v)) => v.push(name),
            None => buckets.push((list_id, vec![name])),
        }
    }
    buckets.sort_by_key(|(k, _)| *k);
    let mut map = Map::new();
    for (k, names) in buckets {
        map.insert(
            k.to_string(),
            Value::Array(names.into_iter().map(Value::String).collect()),
        );
    }
    Ok(serde_json::to_vec(&Value::Object(map)).unwrap_or_else(|_| b"{}".to_vec()))
}

// ---------------------------------------------------------------------------
// GET /api/lists/:id — detail (routes/lists.js:153)
// ---------------------------------------------------------------------------

fn build_list_detail(conn: &Connection, list_id: &str, user_id: i64) -> Result<Vec<u8>, ListError> {
    let list = one_row(
        conn,
        "SELECT * FROM card_lists WHERE id = ? AND user_id = ?",
        &[
            SqlValue::Text(list_id.to_string()),
            SqlValue::Integer(user_id),
        ],
    )
    .map_err(|e| list_db_error("detail list row", e))?
    .ok_or(ListError::NotFound)?;

    if unresolved_list_card_count(conn, list_id)? > 0.0 {
        return Err(ListError::Unresolved);
    }

    let cards_rows = fetch_detail_cards(conn, list_id, user_id)?;
    let mut body = list;
    merge_minimum_values(&mut body, conn, list_id)?;
    merge_current_print_values(&mut body, conn, list_id)?;
    let cards: Vec<Value> = cards_rows
        .iter()
        .map(|r| {
            parse_card_row(r)
                .map(Value::Object)
                .map_err(|e| list_db_error("detail card row", e))
        })
        .collect::<Result<_, _>>()?;
    body.insert("cards".into(), Value::Array(cards));
    Ok(serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec()))
}

/// requested/owned CTE fold (verbatim): representative card per identity
/// with requested and owned quantities.
fn fetch_detail_cards(
    conn: &Connection,
    list_id: &str,
    user_id: i64,
) -> Result<Vec<Map<String, Value>>, ListError> {
    rows_map(
        conn,
        &format!(
            "
       WITH requested AS (
         SELECT
           {key} AS card_key,
           MIN(lc.card_id) AS representative_id,
           SUM(lc.quantity) AS quantity
         FROM list_cards lc
         JOIN card_cache list_cc ON list_cc.id = lc.card_id
         WHERE lc.list_id = ? AND lc.quantity > 0
         GROUP BY {key}
       ),
       owned AS (
         SELECT
           {own_key} AS card_key,
           SUM(collection_row.quantity) AS quantity
         FROM card_cache owned_cc
         CROSS JOIN collection collection_row
         WHERE collection_row.card_id = owned_cc.id
           AND collection_row.user_id = ? AND collection_row.quantity > 0
           AND {own_key} IN (SELECT card_key FROM requested)
         GROUP BY {own_key}
       )
       SELECT
         requested.quantity,
         cc.id, cc.name, cc.printed_name,
         cc.supertype, cc.subtypes, cc.types,
         cc.rarity, cc.set_id, cc.set_name, cc.number,
         cc.image_url, cc.price_trend, cc.price_estimated,
         COALESCE(owned.quantity, 0) AS owned_qty
       FROM requested
       JOIN card_cache cc ON cc.id = requested.representative_id
       LEFT JOIN owned ON owned.card_key = requested.card_key
       ORDER BY cc.name ASC",
            key = sql_card_key("list_cc"),
            own_key = sql_card_key("owned_cc"),
        ),
        &[
            SqlValue::Text(list_id.to_string()),
            SqlValue::Integer(user_id),
        ],
    )
    .map_err(|e| list_db_error("detail cards CTE", e))
}

/// `const values = await getListMinimumValues(db, [Number(id)])` folded onto
/// the body (raw param, JS Number semantics, non-safe integers filtered).
fn merge_minimum_values(
    body: &mut Map<String, Value>,
    conn: &Connection,
    list_id: &str,
) -> Result<(), ListError> {
    let values = match number_param(list_id) {
        Some(n) => get_list_minimum_values(conn, &[n])
            .map_err(|e| list_db_error("detail minimum values", e))?,
        None => HashMap::new(),
    };
    let mins = number_param(list_id)
        .and_then(|i| values.get(&i))
        .cloned()
        .unwrap_or_else(empty_deck_minimum_value);
    merge_fields(
        body,
        Some(&mins),
        [
            "minimum_value",
            "minimum_value_currency",
            "unpriced_cards",
            "unpriced_card_types",
        ],
    );
    Ok(())
}

/// currentRows: PER `list_cards` row (unfolded), priced through
/// currentPrintingPrice, folded by deckCurrentPrintValues.
fn merge_current_print_values(
    body: &mut Map<String, Value>,
    conn: &Connection,
    list_id: &str,
) -> Result<(), ListError> {
    let current_rows = rows_map(
        conn,
        "
      SELECT lc.quantity,
             cc.price_normal, cc.price_holofoil, cc.price_etched, cc.price_trend, cc.price_currency, cc.price_estimated
      FROM list_cards lc
      JOIN card_cache cc ON cc.id = lc.card_id
      WHERE lc.list_id = ? AND lc.quantity > 0
    ",
        &[SqlValue::Text(list_id.to_string())],
    )
    .map_err(|e| list_db_error("detail current-price rows", e))?;
    let current_inputs: Vec<Map<String, Value>> = current_rows
        .iter()
        .map(|row| {
            let mut m = Map::new();
            m.insert(
                "quantity".into(),
                row.get("quantity").cloned().unwrap_or(Value::Null),
            );
            m.insert(
                "current_price".into(),
                current_printing_price(row).map_or(Value::Null, json_num),
            );
            m.insert(
                "price_estimated".into(),
                row.get("price_estimated").cloned().unwrap_or(Value::Null),
            );
            m
        })
        .collect();
    let current_values = deck_current_print_values(&current_inputs);
    merge_fields(
        body,
        Some(&current_values),
        [
            "current_printing_value",
            "current_unpriced_cards",
            "current_estimated_cards",
        ],
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// GET /api/lists/:id/cardlist — text export (routes/lists.js:233)
// ---------------------------------------------------------------------------

/// `?style=` — the shared/cardListText.js renderer to use.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CardListStyle {
    Plain,
    Detailed,
}

/// `?missing=1` — whether the owned CTE gates quantities to
/// requested-minus-owned (covered lines drop out).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnedGate {
    Off,
    On,
}

impl OwnedGate {
    /// The `WHERE ? = 1` bind of the owned CTE gate.
    fn sql_flag(self) -> SqlValue {
        SqlValue::Integer(i64::from(u8::from(self == OwnedGate::On)))
    }
}

fn build_list_cardlist(
    conn: &Connection,
    list_id: &str,
    user_id: i64,
    style: CardListStyle,
    owned: OwnedGate,
) -> Result<String, ListError> {
    require_list_owner(conn, list_id, user_id)?;
    if unresolved_list_card_count(conn, list_id)? > 0.0 {
        return Err(ListError::Unresolved);
    }
    let rows = fetch_cardlist_rows(conn, list_id, user_id, owned)?;
    Ok(build_card_list_text(&rows, style))
}

/// Existence + ownership probe only (routes/lists.js:233) — the row itself
/// is never rendered here.
fn require_list_owner(conn: &Connection, list_id: &str, user_id: i64) -> Result<(), ListError> {
    let found = one_row(
        conn,
        "SELECT id FROM card_lists WHERE id = ? AND user_id = ?",
        &[
            SqlValue::Text(list_id.to_string()),
            SqlValue::Integer(user_id),
        ],
    )
    .map_err(|e| list_db_error("cardlist list check", e))?;
    if found.is_none() {
        return Err(ListError::NotFound);
    }
    Ok(())
}

/// The requested-minus-owned fold feeding the text export.
fn fetch_cardlist_rows(
    conn: &Connection,
    list_id: &str,
    user_id: i64,
    owned: OwnedGate,
) -> Result<Vec<Map<String, Value>>, ListError> {
    rows_map(
        conn,
        &format!(
            "
       WITH requested AS (
         SELECT
           {key} AS card_key,
           MIN(lc.card_id) AS representative_id,
           SUM(lc.quantity) AS quantity
         FROM list_cards lc
         JOIN card_cache list_cc ON list_cc.id = lc.card_id
         WHERE lc.list_id = ? AND lc.quantity > 0
         GROUP BY {key}
       ),
       owned AS (
         SELECT
           {own_key} AS card_key,
           SUM(collection_row.quantity) AS quantity
         FROM card_cache owned_cc
         CROSS JOIN collection collection_row
         WHERE ? = 1
           AND collection_row.card_id = owned_cc.id
           AND collection_row.user_id = ? AND collection_row.quantity > 0
           AND {own_key} IN (SELECT card_key FROM requested)
         GROUP BY {own_key}
       )
       SELECT requested.quantity - COALESCE(owned.quantity, 0) AS quantity, cc.name, cc.set_id, cc.number
       FROM requested
       JOIN card_cache cc ON cc.id = requested.representative_id
       LEFT JOIN owned ON owned.card_key = requested.card_key
       WHERE requested.quantity - COALESCE(owned.quantity, 0) > 0
       ORDER BY cc.name ASC",
            key = sql_card_key("list_cc"),
            own_key = sql_card_key("owned_cc"),
        ),
        &[
            SqlValue::Text(list_id.to_string()),
            owned.sql_flag(),
            SqlValue::Integer(user_id),
        ],
    )
    .map_err(|e| list_db_error("cardlist rows CTE", e))
}

/// shared/cardListText.js buildCardListText(rows, style).
fn build_card_list_text(rows: &[Map<String, Value>], style: CardListStyle) -> String {
    rows.iter()
        .filter_map(|row| card_list_line(row, style))
        .collect::<Vec<_>>()
        .join("\n")
}

/// One buildCardListText line: `parseInt(quantity,10)` NaN -> qty 1, qty<=0
/// line dropped; plain `qty Name`, detailed `qty Name (SET) num`.
fn card_list_line(row: &Map<String, Value>, style: CardListStyle) -> Option<String> {
    let qty = js_parse_int_v(row.get("quantity")).unwrap_or(1);
    if qty <= 0 {
        return None;
    }
    let name = norm(row.get("name"));
    if style == CardListStyle::Plain {
        return Some(format!("{qty} {name}"));
    }
    // norm(card.set_id || card.set_code).toUpperCase() — the rows only
    // carry set_id (no set_code column exists on this select).
    let set = match row.get("set_id") {
        Some(v) if tr(Some(v)) => norm(Some(v)).to_uppercase(),
        _ => String::new(),
    };
    let num = norm(row.get("number"));
    let mut l = name;
    if !set.is_empty() {
        l.push_str(" (");
        l.push_str(&set);
        l.push(')');
    }
    if !num.is_empty() {
        l.push(' ');
        l.push_str(&num);
    }
    Some(format!("{qty} {l}"))
}

/// `shared/cardListText.js` `norm`: `String(v == null ? '' : v).trim()`.
fn norm(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(x) => js_to_string(Some(x)).trim().to_string(),
    }
}

// ---------------------------------------------------------------------------
// Text response twin (res.type('text/plain').send(string)): text/plain
// charset=utf-8, express ETag, conditional-GET 304, compression.
// ---------------------------------------------------------------------------

fn text_read_response(headers: &HeaderMap, bytes: &[u8]) -> Response {
    let tag = body_etag(bytes);
    if fresh_allows_304(headers) {
        if let Some(inm) = headers
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
        {
            if etag_matches(Some(inm), &tag) {
                return (
                    StatusCode::NOT_MODIFIED,
                    // INFALLIBLE: body/stat ETags are quoted hex/base64 (visible ASCII), always valid header values
                    [(
                        header::ETAG,
                        HeaderValue::from_str(&tag).expect("etag header"),
                    )],
                )
                    .into_response();
            }
        }
    }
    let ae = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok());
    let use_gzip = wants_encoding(ae, "gzip", bytes.len());
    let body = if use_gzip {
        Body::from(gzip_bytes(bytes))
    } else {
        Body::from(bytes.to_vec())
    };
    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::ETAG, tag);
    if use_gzip {
        resp = resp
            .header(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"))
            .header(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    // INFALLIBLE: constant status + visible-ASCII header values (ETag/static strings); Response::builder cannot fail
    resp.body(body).expect("valid response parts")
}

// ---------------------------------------------------------------------------
// Unit tests (route contract in tests/lists_reads.rs; live byte-parity in
// bench/parity.mjs lr_* cases)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn qs_twin_matches_live_qs_vectors() {
        // Scalars.
        assert!(qs_equals(Some("style=detailed"), "style", "detailed"));
        assert_eq!(qs_string(Some("q=Sol%20Ring"), "q"), "Sol Ring");
        assert_eq!(qs_string(Some("q=%25a%20b%2B"), "q"), "%a b+");
        assert_eq!(qs_get(Some("a=1"), "style"), QsVal::Missing);
        assert_eq!(qs_get(None, "style"), QsVal::Missing);
        // Valueless key -> '' (falsy, not '1').
        assert!(!qs_equals(Some("missing"), "missing", "1"));
        assert_eq!(qs_string(Some("missing=&q=ab"), "q"), "ab");
        // Repeated key -> ARRAY: === 'detailed'/'1' false, String() joins.
        assert!(!qs_equals(Some("style=a&style=b"), "style", "detailed"));
        assert!(!qs_equals(
            Some("style=detailed&style=x"),
            "style",
            "detailed"
        ));
        assert!(!qs_equals(Some("missing=1&missing=0"), "missing", "1"));
        assert_eq!(qs_string(Some("q=a&q=b"), "q"), "a,b");
        // Bracket forms.
        assert_eq!(qs_string(Some("q[]=Sol%20Ring"), "q"), "Sol Ring");
        assert_eq!(qs_string(Some("q=a&q[]=b"), "q"), "a,b");
        assert_eq!(qs_string(Some("q[a]=b"), "q"), "[object Object]");
        // Numeric index within qs arrayLimit -> ARRAY slot (live qs probe:
        // qs.parse('q[0]=urza') -> {q:['urza']}); beyond it -> object.
        assert_eq!(qs_string(Some("q%5B0%5D=urza"), "q"), "urza");
        assert_eq!(qs_string(Some("q[21]=urza"), "q"), "[object Object]");
        // ';' is NOT a delimiter (whole remainder is the value).
        assert_eq!(qs_string(Some("q=a;b=c"), "q"), "a;b=c");
    }

    #[test]
    fn like_escape_backslashes_metachars() {
        let q = "100%_x\\y";
        let mut escaped = String::new();
        for ch in q.chars() {
            if ch == '\\' || ch == '%' || ch == '_' {
                escaped.push('\\');
            }
            escaped.push(ch);
        }
        assert_eq!(format!("%{escaped}%"), "%100\\%\\_x\\\\y%");
    }

    #[test]
    fn number_param_matches_js_number_is_safe_integer() {
        assert_eq!(number_param("12"), Some(12));
        assert_eq!(number_param("0012"), Some(12));
        assert_eq!(number_param("12.0"), Some(12));
        assert_eq!(number_param(" 12 "), Some(12));
        assert_eq!(number_param("1e2"), Some(100));
        assert_eq!(number_param("abc"), None);
        assert_eq!(number_param("12.5"), None);
        assert_eq!(
            number_param(""),
            Some(0),
            "JS Number('') === 0 (safe integer)"
        );
    }

    #[test]
    fn card_list_line_plain_and_detailed() {
        // buildCardListText over {quantity, name, set_id, number} rows.
        let rows: Vec<Map<String, Value>> = [
            json!({"quantity": 4, "name": " Lightning Bolt ", "set_id": "jud", "number": "124"}),
            json!({"quantity": 0, "name": "Zero", "set_id": null, "number": null}),
            json!({"quantity": 1, "name": null, "set_id": "", "number": ""}),
            json!({"quantity": "2x", "name": "Weird", "set_id": null, "number": null}),
        ]
        .iter()
        .map(|v| v.as_object().unwrap().clone())
        .collect();
        // The route's own renderer, so the test pins the shipped code path.
        // parseInt('2x')=2; null name -> "1 " trailing space (truthy line kept).
        assert_eq!(
            build_card_list_text(&rows, CardListStyle::Plain),
            "4 Lightning Bolt\n1 \n2 Weird"
        );
        assert_eq!(
            build_card_list_text(&rows, CardListStyle::Detailed),
            "4 Lightning Bolt (JUD) 124\n1 \n2 Weird"
        );
    }
}
