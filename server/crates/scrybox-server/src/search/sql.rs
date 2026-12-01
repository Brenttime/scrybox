use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};

use rusqlite::{Connection, Row};
use serde_json::{json, Map, Value};

use crate::util::now_ms;
use crate::{
    collection::{parse_array_col, sqlite_value, truthy},
    db::DbPool,
    name_index::{self, NameIndex, OwnedCache, Txn},
    AppState,
};

use super::lang::to_name;
use super::plan::{CollectionOwned, SearchQuery};

/// `cardSearchSql.localCacheQuery` — same SQL text, same parameter order.
/// `candidates_json` (from the name index, when honoured) is a JSON array of
/// rowids: the predicate only *narrows the scan* — the LIKE clause stays, so
/// results are identical for a correct candidate set — and `ORDER BY rowid`
/// pins the output to the rowid-ascending order the plain full scan (the
/// proven plan: `SCAN card_cache`, no usable index) returns rows in.
pub(super) fn local_cache_query(
    p: &SearchQuery,
    candidates_json: Option<&str>,
) -> (String, Vec<rusqlite::types::Value>) {
    use rusqlite::types::Value as Sql;
    let mut sql = String::from("SELECT * FROM card_cache WHERE language = ?");
    let mut params = vec![Sql::Text(p.lang_name.clone())];
    if !p.name.is_empty() {
        sql.push_str(" AND (name LIKE ? OR printed_name LIKE ?)");
        let like = format!("%{}%", p.name);
        params.push(Sql::Text(like.clone()));
        params.push(Sql::Text(like));
    }
    if !p.number.is_empty() {
        sql.push_str(" AND number = ?");
        params.push(Sql::Text(p.number.clone()));
    }
    // parseSetList + setSqlFilter: any of the comma-separated sets, by
    // set_name LIKE or exact set_id.
    let set_list: Vec<String> = p
        .set
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if !set_list.is_empty() {
        let clause = set_list
            .iter()
            .map(|_| "(set_name LIKE ? OR set_id = ?)")
            .collect::<Vec<_>>()
            .join(" OR ");
        sql.push_str(" AND (");
        sql.push_str(&clause);
        sql.push(')');
        for s in &set_list {
            params.push(Sql::Text(format!("%{s}%")));
            params.push(Sql::Text(s.clone()));
        }
    }
    if let Some(cj) = candidates_json {
        sql.push_str(" AND rowid IN (SELECT value FROM json_each(?))");
        params.push(Sql::Text(cj.to_string()));
        sql.push_str(" ORDER BY rowid");
    }
    // offset = (page-1)*limit, saturating: JS computes it as a float and the
    // driver clamps; i64 saturating math keeps the same "past the end"
    // answer (empty rows) instead of wrapping.
    let offset = (p.page - 1).saturating_mul(p.limit);
    sql.push_str(" LIMIT ? OFFSET ?");
    params.push(Sql::Integer(p.limit));
    params.push(Sql::Integer(offset));
    (sql, params)
}

// ---------------------------------------------------------------------------
// collectionQuery (cardSearchSql.js) — the scope=collection field-filter leg
// ---------------------------------------------------------------------------

/// JS `\s` exactly (regex-crate `\s` also matches U+0085, JS's does not, and
/// JS's includes U+FEFF, Unicode `White_Space` does not).
pub(super) const JS_WS_CLASS: &str = r"[\t\n\x0b\x0c\r\x20\x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}]";

pub(super) fn number_re() -> &'static regex::Regex {
    static R: OnceLock<Option<regex::Regex>> = OnceLock::new();
    R.get_or_init(|| {
        regex::Regex::new(&format!(
            r"(?i)^#?([A-Z0-9★-]+)(?:{JS_WS_CLASS}*/{JS_WS_CLASS}*)?$"
        ))
        .ok()
    })
    .as_ref()
    // INFALLIBLE: the pattern is a constant splice of JS_WS_CLASS; it compiles (unit-tested)
    .expect("static regex")
}

pub(super) fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// `cardSearchSql.numberClause` — same accept regex (JS `/i`), the same
/// leading-zero strip, and the same OR-list of exact / cleaned / stripped /
/// CAST-numeric terms. Operates on the already-normalized number (runSearch's
/// `clean_number` ran first), so its own `String(number || '').trim()` is the
/// no-op it is in JS.
pub(super) fn number_clause(column: &str, number: &str) -> Option<(String, Vec<String>)> {
    let exact = number.trim().to_string();
    if exact.is_empty() {
        return None;
    }
    let clean = number_re()
        .captures(&exact)
        .and_then(|c| c.get(1))
        .map_or_else(|| exact.clone(), |m| m.as_str().to_string());
    let stripped = clean.trim_start_matches('0').to_string();
    let mut terms = vec![format!("{column} = ?")];
    let mut params = vec![exact.clone()];
    if clean != exact {
        terms.push(format!("{column} = ?"));
        params.push(clean.clone());
    }
    if stripped != clean && !stripped.is_empty() && stripped != exact {
        terms.push(format!("{column} = ?"));
        params.push(stripped);
    }
    if all_digits(&clean) || all_digits(&exact) {
        terms.push(format!("CAST({column} AS INTEGER) = CAST(? AS INTEGER)"));
        params.push(clean);
    }
    Some((format!("({})", terms.join(" OR ")), params))
}

/// The collectionQuery FILTER (WHERE ...) fragments: nameClause,
/// numberClause and setSqlFilter, in Node's order, each with its SQL-side
/// parameters.
fn collection_owned_filters(o: &CollectionOwned) -> Vec<(String, Vec<String>)> {
    let mut filters: Vec<(String, Vec<String>)> = Vec::new();
    // nameClause('owned.', name)
    if !o.name.is_empty() {
        let like = format!("%{}%", o.name);
        filters.push((
            "(owned.name LIKE ? OR owned.printed_name LIKE ?)".to_string(),
            vec![like.clone(), like],
        ));
    }
    // numberClause('owned.number', number)
    if let Some((clause, params)) = number_clause("owned.number", &o.number) {
        filters.push((clause, params));
    }
    // parseSetList + setSqlFilter(setList, 'owned')
    let set_list: Vec<String> = o
        .set
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if !set_list.is_empty() {
        let inner = set_list
            .iter()
            .map(|_| "(owned.set_name LIKE ? OR owned.set_id = ?)")
            .collect::<Vec<_>>()
            .join(" OR ");
        let params = set_list
            .iter()
            .flat_map(|s| [format!("%{s}%"), s.clone()])
            .collect();
        filters.push((format!("({inner})"), params));
    }
    filters
}

/// `cardSearchSql.collectionQuery` — same SQL text, same filter order
/// (name, number, sets) and parameter order. `sqlCardKey('owned_cc')` is
/// expanded inline (`LOWER(TRIM(COALESCE(owned_cc.name, '')))`), mirroring
/// the JS helper call.
pub(super) fn collection_owned_sql(o: &CollectionOwned) -> (String, Vec<rusqlite::types::Value>) {
    use rusqlite::types::Value as Sql;
    let filters = collection_owned_filters(o);
    let matching_filter = if filters.is_empty() {
        String::new()
    } else {
        format!(
            " FILTER (WHERE {})",
            filters
                .iter()
                .map(|(c, _)| c.as_str())
                .collect::<Vec<_>>()
                .join(" AND ")
        )
    };
    let sql = format!(
        "
    WITH owned_rows AS (
      SELECT
        c.card_id,
        c.quantity,
        LOWER(TRIM(COALESCE(owned_cc.name, ''))) AS card_key,
        owned_cc.name,
        owned_cc.printed_name,
        owned_cc.number,
        owned_cc.set_name,
        owned_cc.set_id
      FROM collection c
      JOIN card_cache owned_cc ON c.card_id = owned_cc.id
      WHERE c.user_id = ? AND c.quantity > 0
    ),
    logical_owned AS (
      SELECT
        card_key,
        SUM(quantity) AS owned_qty,
        json_group_array(DISTINCT card_id){matching_filter} AS matching_card_ids
      FROM owned_rows owned
      GROUP BY card_key
    ),
    matched AS (
      SELECT owned_printing.value AS card_id, logical_owned.owned_qty
      FROM logical_owned
      JOIN json_each(logical_owned.matching_card_ids) owned_printing
      ORDER BY owned_printing.value
      LIMIT ? OFFSET ?
    )
    SELECT cc.*, matched.owned_qty
    FROM matched
    JOIN card_cache cc ON matched.card_id = cc.id
    ORDER BY matched.card_id
  "
    );
    let mut params = vec![Sql::Integer(o.user_id)];
    params.extend(
        filters
            .iter()
            .flat_map(|(_, p)| p.iter())
            .map(|p| Sql::Text(p.clone())),
    );
    params.push(Sql::Integer(o.limit));
    params.push(Sql::Integer((o.page - 1).saturating_mul(o.limit)));
    (sql, params)
}

/// One collection-leg build: run the query, shape rows with the parseCardRow
/// twin. Node wraps the WHOLE route in try/catch → any SQL error is a 500
/// 'Search failed' (the collection branch returns before runSearch's
/// live-path try, so there is no fall-through to swallow it).
pub(super) fn build_owned_body(pool: &DbPool, o: &CollectionOwned) -> Result<Vec<u8>, String> {
    let conn = pool.get().map_err(|e| e.to_string())?;
    let (sql, params) = collection_owned_sql(o);
    let mut stmt = conn
        .prepare_cached(&sql)
        .map_err(|e| format!("prepare: {e}"))?;
    let mut rows = stmt
        .query(rusqlite::params_from_iter(params.iter()))
        .map_err(|e| format!("collection query: {e}"))?;
    let mut out: Vec<Value> = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        out.push(Value::Object(row_to_object(row)?));
    }
    serde_json::to_vec(&out).map_err(|e| e.to_string())
}

/// Raw rows → the `parseCardRow` object shape: every column in table order
/// (`SELECT *`, so the statement's own column list is the contract), with
/// the JSON array columns parsed; a missing array column is appended, which
/// is what the JS object spread does.
pub(super) fn row_to_object(row: &Row<'_>) -> Result<Map<String, Value>, String> {
    let ncols = row.as_ref().column_count();
    let names: Vec<String> = (0..ncols)
        .map(|i| row.as_ref().column_name(i).unwrap_or("").to_string())
        .collect();
    let mut obj = Map::with_capacity(ncols + 3);
    for (i, name) in names.iter().enumerate() {
        let v = sqlite_value(row, i).map_err(|e| e.to_string())?;
        let v = match name.as_str() {
            "subtypes" | "types" | "color_identity" => parse_array_col(&v)?,
            _ => v,
        };
        obj.insert(name.clone(), v);
    }
    for name in ["subtypes", "types", "color_identity"] {
        if !obj.contains_key(name) {
            obj.insert(name.to_string(), parse_array_col(&Value::Null)?);
        }
    }
    Ok(obj)
}

/// SQL twin of `attachOwnedQty`'s query (verbatim).
const OWNED_QTY_SQL: &str = "
     WITH target_cards AS (
       SELECT
         CAST(key AS INTEGER) AS target_index,
         json_extract(value, '$.card_id') AS card_id,
         json_extract(value, '$.name') AS name
       FROM json_each(?)
     ),
     target_identity AS (
       SELECT
         target_cards.target_index,
         COALESCE(
           NULLIF(LOWER(TRIM(COALESCE(cached_target.name, ''))), ''),
           NULLIF(LOWER(TRIM(target_cards.name)), '')
         ) AS card_key
       FROM target_cards
       LEFT JOIN card_cache cached_target
         ON cached_target.id = target_cards.card_id
     ),
     owned AS MATERIALIZED (
       SELECT LOWER(TRIM(COALESCE(owned_cc.name, ''))) AS card_key, SUM(c.quantity) AS qty
       FROM collection c
       JOIN card_cache owned_cc ON owned_cc.id = c.card_id
       WHERE c.user_id = ? AND c.quantity > 0
       GROUP BY LOWER(TRIM(COALESCE(owned_cc.name, '')))
     )
     SELECT target_identity.target_index, COALESCE(owned.qty, 0) AS qty
     FROM target_identity
     LEFT JOIN owned ON owned.card_key = target_identity.card_key
     ORDER BY target_identity.target_index";

/// `attachOwnedQty` from routes/collection.js — verbatim SQL with the
/// `sqlCardKey` helper expanded (`LOWER(TRIM(COALESCE(alias.name, '')))`).
/// Assigns `owned_qty` on each card (appended key, JS assignment).
pub(super) fn attach_owned_qty(
    conn: &Connection,
    cards: &mut [Value],
    user_id: i64,
) -> Result<(), String> {
    if cards.is_empty() {
        return Ok(());
    }
    // targets: card_id = card.card_id || card.id, name = card.name (JS ||).
    let targets: Vec<Map<String, Value>> = cards
        .iter()
        .map(|c| {
            let o = c.as_object();
            let card_id = o
                .and_then(|m| m.get("card_id"))
                .filter(|v| truthy(v))
                .cloned()
                .or_else(|| o.and_then(|m| m.get("id")).cloned())
                .unwrap_or(Value::Null);
            let name = o
                .and_then(|m| m.get("name"))
                .filter(|v| truthy(v))
                .cloned()
                .unwrap_or(Value::Null);
            Map::from_iter([("card_id".to_string(), card_id), ("name".to_string(), name)])
        })
        .collect();
    let targets_json = serde_json::to_string(&targets).map_err(|e| e.to_string())?;

    let sql = OWNED_QTY_SQL;
    let mut stmt = conn.prepare_cached(sql).map_err(|e| e.to_string())?;
    let mut rows = stmt
        .query(rusqlite::params![targets_json, user_id])
        .map_err(|e| e.to_string())?;
    let mut owned: HashMap<i64, Value> = HashMap::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let idx = row.get::<_, i64>(0).map_err(|e| e.to_string())?;
        let qty = sqlite_value(row, 1).map_err(|e| e.to_string())?;
        owned.insert(idx, qty);
    }
    for (i, card) in cards.iter_mut().enumerate() {
        // `owned.get(i) || 0` — falsy (absent, 0, null) collapses to 0.
        let qty = owned
            .get(&(i as i64))
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(Value::from(0));
        if let Some(obj) = card.as_object_mut() {
            obj.insert("owned_qty".to_string(), qty);
        }
    }
    Ok(())
}

/// One native cache miss: run the local query (rows found is a precondition
/// checked by the caller via the same call), shape the cards, attach owned
/// quantities, serialize. `Ok(None)` means "Node would not answer from the
/// cache" — the caller must proxy. Any local-cache *query* failure also maps
/// to `Ok(None)` because `runSearch` swallows it into an empty result and
/// falls through to the live path; only post-cache (attachOwnedQty/serialize)
/// errors mirror Node's 500, surfaced as `Err`.
pub(super) fn build_body(
    pool: &DbPool,
    idx: &NameIndex,
    owned: &OwnedCache,
    p: &SearchQuery,
) -> Result<Option<CachedBuild>, String> {
    let conn = pool.get().map_err(|e| e.to_string())?;
    // Pin one read transaction over probe + card query + owned attach: WAL
    // fixes every statement's view at the probe, so the revision we compare
    // snapshot revs against is the state the response is built from
    // (name_index.rs documents why that equality is sufficient). BEGIN
    // failure proxies (same as a query error).
    let txn = match Txn::begin(&conn) {
        Ok(t) => t,
        Err(e) => {
            tracing::debug!(error = %e, "search build: BEGIN failed → proxy");
            return Ok(None);
        }
    };
    let now = crate::db::current_revision(&conn).ok().flatten();
    // Name-index fast path: any miss (cold index, metacharacter pattern,
    // revision moved mid-build) falls through to today's plain scan.
    let candidates_json = match name_index_probe(idx, pool, now, &p.name) {
        IndexProbe::Empty => return Ok(None), // LIKE finds nothing either → Node's live path
        IndexProbe::Candidates(cj) => Some(cj),
        IndexProbe::Unusable => None,
    };
    let (sql, params) = local_cache_query(p, candidates_json.as_deref());
    let mut cards: Vec<Value> = {
        let mut stmt = conn
            .prepare_cached(&sql)
            .map_err(|e| format!("prepare: {e}"))?;
        let mut rows = match stmt.query(rusqlite::params_from_iter(params.iter())) {
            Ok(r) => r,
            // runSearch: `catch (e) { localResults = []; }` → live path.
            Err(e) => {
                tracing::debug!(error = %e, sql = %sql, "search build: cache query failed → proxy");
                return Ok(None);
            }
        };
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|e| format!("cache scan failed: {e}"))? {
            out.push(Value::Object(row_to_object(row)?));
        }
        out
    };
    if cards.is_empty() {
        return Ok(None); // Node keeps going: specific/broad Scryfall query.
    }
    // Stale background refresh (see is_stale_row). The identifier rows ride
    // to `handle`, which spawns the fetch — Node re-fires per request while
    // rows stay stale; the response cache serves this entry only until the
    // refresh's card_cache write bumps the revision (trigger) and the entry
    // rebuilds on fresh rows, which bounds the divergence to the
    // failing-fetch case.
    let now_ms = now_ms();
    let stale: Vec<Value> = cards
        .iter()
        .filter(|c| c.as_object().is_some_and(|m| is_stale_row(now_ms, m)))
        .cloned()
        .collect();
    // Owned quantities from the per-rev snapshot when it holds; any
    // deviation (row shape, non-integer SUM, build race) → original SQL.
    let mut attached = false;
    if let Some(r) = now {
        if let Some(map) = owned.owned_map(pool, p.user_id, r) {
            attached = name_index::attach_owned_from_snapshot(&mut cards, &map);
        }
    }
    if !attached {
        attach_owned_qty(&conn, &mut cards[..], p.user_id)?;
    }
    txn.commit().map_err(|e| e.to_string())?;
    let body = serde_json::to_vec(&cards).map_err(|e| e.to_string())?;
    // This path never sets meta.total (only the live paths do) → no
    // X-Total-Count header on the native response.
    Ok(Some(CachedBuild { body, stale }))
}

/// Serialized payload of one native cache build (named instead of a
/// 3-tuple so the call sites read).
pub(super) struct CachedBuild {
    pub(super) body: Vec<u8>,
    pub(super) stale: Vec<Value>,
}

/// Outcome of the [`build_body`] name-index fast path.
pub(super) enum IndexProbe {
    /// Index unusable (cold, metacharacter pattern, revision moved
    /// mid-build): fall through to the plain scan.
    Unusable,
    /// The index found no candidates — LIKE finds nothing either, so Node
    /// would take its live path.
    Empty,
    /// Candidate rowids as the JSON array literal the scan consumes.
    Candidates(String),
}

/// One shot at the name index for a build (extracted so the probe's four
/// guard conditions are guard clauses, not a nesting pyramid).
pub(super) fn name_index_probe(
    idx: &NameIndex,
    pool: &DbPool,
    now: Option<i64>,
    name: &str,
) -> IndexProbe {
    if name.is_empty() {
        return IndexProbe::Unusable;
    }
    let Some(pat) = name_index::indexable_pattern(name) else {
        return IndexProbe::Unusable;
    };
    let Some(r) = now else {
        return IndexProbe::Unusable;
    };
    idx.ensure_fresh(pool, r);
    let Some(snap) = idx.snapshot_for(r) else {
        return IndexProbe::Unusable;
    };
    let ids = snap.candidate_rowids(&pat);
    tracing::debug!(name = %name, candidates = ids.len(), "search build: name index");
    if ids.is_empty() {
        return IndexProbe::Empty;
    }
    let mut cj = String::with_capacity(ids.len() * 8 + 2);
    cj.push('[');
    for (i, id) in ids.iter().enumerate() {
        if i > 0 {
            cj.push(',');
        }
        cj.push_str(&id.to_string());
    }
    cj.push(']');
    IndexProbe::Candidates(cj)
}

/// The queryLocal stale predicate (`scryfallApi.js`, `CACHE_AGE_LIMIT_MS` =
/// 3 days): rows older than 3 days get re-fetched AFTER the cached answer
/// is served. Unparseable/NULL `last_updated` is NaN in Node's comparison →
/// never stale.
pub(super) fn is_stale_row(now_ms: i64, row: &Map<String, Value>) -> bool {
    row.get("last_updated")
        .and_then(|v| v.as_str())
        .and_then(crate::card_cache::parse_sqlite_utc)
        .is_some_and(|at| now_ms - at.timestamp_millis() > 3 * 24 * 60 * 60 * 1000)
}

/// Node's identifier pick for one stale row: `scryfallUuid` → `{id}`, else
/// `set_id`+`number` → `{set, collector_number}`, else `{name}`.
fn stale_identifier(row: &Value) -> Value {
    let id = row
        .get("id")
        .and_then(|v| v.as_str())
        .or_else(|| row.get("card_id").and_then(|v| v.as_str()));
    if let Some(uuid) = crate::card_norm::scryfall_uuid(id) {
        return json!({ "id": uuid });
    }
    let set_id = match row.get("set_id") {
        Some(v) if !v.is_null() => crate::mfx_payload::js_to_string(v).to_lowercase(),
        _ => String::new(),
    };
    let num = match row.get("number") {
        Some(v) if !v.is_null() => crate::mfx_payload::js_to_string(v),
        _ => String::new(),
    };
    if !set_id.is_empty() && !num.is_empty() {
        json!({ "set": set_id, "collector_number": num })
    } else {
        json!({ "name": row.get("name").and_then(|v| v.as_str()).unwrap_or("") })
    }
}

/// `bulkFetchByIdentifier` (`scryfallApi.js`) as the queryLocal background
/// refresh uses it: 75-identifier batches sent to `/cards/collection` via
/// `POST`
/// through the shared Scry client (sidecar swap, paced upstream), then
/// `normalizeCard` + `cacheCards`. Identifier pick mirrors Node: `scryfallUuid`
/// → `{id}`, else `set_id`+`number` → `{set, collector_number}`, else `{name}`.
/// `pairs`/`not_found` are unused on this leg and dropped. A transport
/// failure after the retries is Node's caught error — log (its message
/// verbatim) and abandon the whole refresh.
pub(super) async fn bulk_refresh_stale(st: &AppState, rows: &[Value]) {
    const COLLECTION_BATCH: usize = 75;
    let Some(pool) = st.db.as_ref().map(Arc::clone) else {
        return;
    };
    let lang_name = to_name(None);
    for chunk in rows.chunks(COLLECTION_BATCH) {
        let identifiers: Vec<Value> = chunk.iter().map(stale_identifier).collect();
        let mut body = Map::new();
        body.insert("identifiers".into(), Value::Array(identifiers));
        let resp = st
            .scry
            .post_retried(
                "/cards/collection",
                Value::Object(body),
                &crate::scryfall::ScryOpts::default(),
                4,
            )
            .await;
        let batch_cards = match resp {
            Ok(Some(v)) => v
                .get("data")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default(),
            // Node guards `resp.data` (a non-JSON answer carries no cards for
            // this batch); a retry-exhausted transport is the caught-error.
            Ok(None) => Vec::new(),
            Err(e) => {
                tracing::error!("MTG background refresh failed: {e}");
                return;
            }
        };
        if batch_cards.is_empty() {
            continue;
        }
        let maps: Vec<Map<String, Value>> = batch_cards
            .iter()
            .map(|raw| crate::sidecar::normalize_card(raw, &lang_name))
            .collect();
        let pool_w = Arc::clone(&pool);
        let wrote = tokio::task::spawn_blocking(move || -> Result<(), String> {
            let conn = pool_w.get().map_err(|e| e.to_string())?;
            crate::card_cache::cache_normalized_cards(&conn, &maps).map_err(|e| e.to_string())
        })
        .await;
        if let Err(e) = wrote {
            tracing::error!("MTG background refresh failed: {e:?}");
        }
    }
}
