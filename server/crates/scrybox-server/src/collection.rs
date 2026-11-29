//! Port of `GET /api/collection` from `backend/src/routes/collection.js`.
//!
//! Parity contract (BRIEF rule 1): same status, same JSON after parsing —
//! same keys, values, key order, and array order as Node. The row shaping
//! mirrors `parseCardRow` + `applyProxyRarity` + `resolveCardPrice` from
//! `backend/src/utils/priceHelpers.js`, and the deck-allocation pass mirrors
//! `checkedOutAllocation` in `backend/src/utils/collectionHelpers.js`.
//!
//! Performance model: the serialized response (raw + gzip) is cached keyed by
//! the `collection_read_revision` trigger counter — Node owns writes and the
//! triggers bump the counter on every `collection`/`card_cache` change, so a
//! cached entry is dropped as soon as any write lands.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use tokio::sync::{OnceCell, Semaphore};

use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, HeaderValue, Method, StatusCode},
    response::Response,
};
use bytes::Bytes;
use rusqlite::Row;
use rusqlite::types::ValueRef;
use serde_json::{Map, Number, Value};

use crate::auth;
use crate::db::DbPool;
use crate::poison::LockExt;
use crate::AppState;

/// Best-effort readable text for a `std::thread::JoinHandle::join` panic
/// payload (`Box<dyn Any + Send>` has no `Display` impl).
fn panic_reason(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic payload".to_string())
}

/// Process boot id, formatted the way Node's `Date.now().toString(36)`.
fn boot_id() -> &'static str {
    static BOOT: OnceLock<String> = OnceLock::new();
    BOOT.get_or_init(|| {
        let ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        to_base36(ms)
    })
}

fn to_base36(mut n: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".into();
    }
    let mut out = Vec::new();
    while n > 0 {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    // INFALLIBLE: bytes come only from the ASCII DIGITS table
    String::from_utf8(out).expect("base36 digits are ASCII")
}

/// W/"col-{boot}-{rev}-{user}-{qh}" — same shape as
/// `utils/collectionEtag.js`. `qh_input` is what Node hashes: the
/// `originalUrl` sliced after the first
/// '?' (the whole URL when there is no '?').
fn collection_etag(rev: i64, user_id: i64, qh_input: &str) -> String {
    use sha1::{Digest, Sha1};
    let mut h = Sha1::new();
    h.update(qh_input.as_bytes());
    let enc = base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, h.finalize());
    let qh = &enc[..16.min(enc.len())];
    format!("W/\"col-{}-{rev}-{user_id}-{qh}\"", boot_id())
}

/// Express's *default* ETag, what `res.json()` stamps on every response
/// the route does not tag itself (the etag npm package, weak form):
/// `W/"{byteLength:hex}-{base64(sha1(body))[0..27]}"`. Reproduced exactly so a
/// conditional GET on an untagged path (notably the ~27 MB unpaginated read)
/// can be answered 304 from the cache instead of shipping the body.
pub fn body_etag(raw: &[u8]) -> String {
    use sha1::{Digest, Sha1};
    let mut h = Sha1::new();
    h.update(raw);
    etag_from_digest(raw.len(), h.finalize())
}

/// `body_etag` shared tail: base64(sha1 digest) → `W/"{len:x}-{27 chars}"`.
/// The streaming build (memory queue item 3) hashes incrementally and must
/// format the tag through this exact code path.
fn etag_from_digest(len: usize, digest: impl AsRef<[u8]>) -> String {
    let digest = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, digest.as_ref());
    format!("W/\"{:x}-{}\"", len, &digest[..27.min(digest.len())])
}

/// Node: `inm.split(',').some(t => t.trim() === tag || t.trim() === '*')`.
pub(crate) fn etag_matches(inm: Option<&str>, tag: &str) -> bool {
    let Some(inm) = inm else { return false };
    inm.split(',').any(|t| {
        let t = t.trim();
        t == tag || t == "*"
    })
}

// ---------------------------------------------------------------------------
// Query parsing (mirrors express req.query handling for this route)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CollectionParams {
    user_id: i64,
    /// `req.query.is_trade !== undefined` + the 'true'/'1' coercion.
    is_trade: Option<i64>,
    /// `if (req.query.card_id)` — only when present and non-empty.
    card_id: Option<String>,
    paginated: bool,
    limit: i64,
    offset: i64,
    alloc: bool,
    count_zero: bool,
    /// Raw (percent-encoded) query string, as the client sent it — hashed for
    /// the ETag exactly like Node hashes `req.originalUrl`.
    qs: String,
}

/// JS `parseInt(x, 10)`: leading whitespace, optional sign, ASCII digits,
/// stop at the first non-digit; None for NaN. Shared implementation lives in
/// `crate::util` (iter-41 consolidation).
pub(crate) use crate::util::js_parse_int;

pub fn parse_params(user_id: i64, raw_query: Option<&str>) -> CollectionParams {
    let pairs: Vec<(String, String)> = raw_query
        .map(|q| form_urlencoded::parse(q.as_bytes()).into_owned().collect())
        .unwrap_or_default();
    let first = |k: &str| pairs.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.clone());

    let is_trade = first("is_trade").map(|v| i64::from(v == "true" || v == "1"));
    let card_id = first("card_id").filter(|v| !v.is_empty());
    let paginated = pairs.iter().any(|(k, _)| k == "limit" || k == "offset");
    // Math.min(2000, Math.max(1, parseInt(limit,10) || 100))
    let limit_raw = first("limit").and_then(|v| js_parse_int(&v)).unwrap_or(0);
    let limit = if limit_raw == 0 { 100 } else { limit_raw }.clamp(1, 2000);
    // Math.max(0, parseInt(offset,10) || 0)
    let offset = first("offset").and_then(|v| js_parse_int(&v)).unwrap_or(0).max(0);
    let alloc = first("include_allocation").as_deref() == Some("1");
    let count_zero = first("count").as_deref() == Some("0");
    let qs = raw_query.unwrap_or("").to_string();
    CollectionParams { user_id, is_trade, card_id, paginated, limit, offset, alloc, count_zero, qs }
}

impl CollectionParams {
    /// Shapes whose body embeds `checked_out_qty`: the full (unpaginated)
    /// shape always, the paginated shape only with `include_allocation=1`.
    /// These cache entries carry a second validity key
    /// (`deck_list_revision`) — review 2026-11-13 C1.
    fn needs_alloc(&self) -> bool {
        !self.paginated || self.alloc
    }

    fn cache_key(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}|{}|{}",
            self.user_id,
            self.is_trade.map_or('-'.to_string(), |v| v.to_string()),
            self.card_id.as_deref().unwrap_or(""),
            self.alloc,
            self.count_zero,
            self.paginated,
            self.limit,
            self.offset,
        )
    }
}

// ---------------------------------------------------------------------------
// Row building — parity-critical JSON shaping
// ---------------------------------------------------------------------------

/// The SELECT list, in Node's exact order (collection part).
const COLLECT_COLS: &[&str] = &[
    "entry_id", "card_id", "quantity", "condition", "printing", "language", "purchase_price",
    "added_at", "is_trade", "notes", "is_proxy",
];
/// The SELECT list, in Node's exact order (the `card_cache` part).
const CARD_COLS: &[&str] = &[
    "name", "printed_name", "supertype", "subtypes", "types", "cmc", "color_identity", "rarity",
    "set_id", "set_name", "number", "image_url", "price_trend", "price_normal", "price_holofoil",
    "price_currency", "price_source", "price_estimated", "tcgplayer_url", "cardmarket_url",
    "tcgplayer_product_id",
];
const ALL_COLS: &[&str] = &{
    let mut cols: [&str; COLLECT_COLS.len() + CARD_COLS.len()] = [""; COLLECT_COLS.len() + CARD_COLS.len()];
    let mut i = 0;
    while i < COLLECT_COLS.len() {
        cols[i] = COLLECT_COLS[i];
        i += 1;
    }
    let mut j = 0;
    while j < CARD_COLS.len() {
        cols[COLLECT_COLS.len() + j] = CARD_COLS[j];
        j += 1;
    }
    cols
};

pub(crate) fn sqlite_value(row: &Row<'_>, idx: usize) -> rusqlite::Result<Value> {
    Ok(match row.get_ref(idx)? {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::from(i),
        ValueRef::Real(f) => json_num(f),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        // No selected column is a BLOB; render Buffer JSON the way Node's
        // sqlite3 driver + JSON.stringify would, rather than silently 500.
        ValueRef::Blob(b) => Value::Object(
            Map::from_iter([
                ("type".to_string(), Value::String("Buffer".into())),
                ("data".to_string(), Value::Array(b.iter().map(|&x| Value::from(u64::from(x))).collect())),
            ]),
        ),
        })
}

/// `JSON.stringify` formatting for doubles: integral values print without a
/// fraction ("-0" prints as "0", NaN/Infinity as null — like Node).
pub(crate) fn json_num(f: f64) -> Value {
    if f.is_nan() || f.is_infinite() {
        return Value::Null;
    }
    if f == 0.0 {
        return Value::from(0);
    }
    if f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15 {
        return Value::from(f as i64);
    }
    Number::from_f64(f).map_or(Value::Null, Value::Number)
}

/// JS truthiness for the raw SQLite values this route touches.
pub(crate) fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0 && !f.is_nan()
            } else {
                true
            }
        }
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// JS `Number(x) > 0` style comparison used by `resolveCardPrice`.
pub(crate) fn gt_zero(v: &Value) -> bool {
    match v {
        Value::Number(n) => n.as_f64().is_some_and(|f| f > 0.0 && !f.is_nan()),
        Value::String(s) => !s.trim().is_empty() && s.trim().parse::<f64>().is_ok_and(|f| f > 0.0),
        _ => false,
    }
}

/// `resolveCardPrice(row)` from `utils/priceHelpers.js`, over raw row values.
pub(crate) fn resolve_card_price(is_proxy: &Value, printing: &Value, pt: &Value, pn: &Value, ph: &Value) -> Value {
    if truthy(is_proxy) {
        return Value::from(0);
    }
    if printing.as_str() == Some("Holofoil") && !ph.is_null() && gt_zero(ph) {
        return ph.clone();
    }
    if printing.as_str() == Some("Normal") && !pn.is_null() && gt_zero(pn) {
        return pn.clone();
    }
    if truthy(pt) {
        pt.clone()
    } else {
        Value::from(0)
    }
}

/// `JSON.parse(row.col || '[]')` from `parseCardRow`.
pub(crate) fn parse_array_col(v: &Value) -> Result<Value, String> {
    if v.is_null() {
        return Ok(Value::Array(Vec::new()));
    }
    let text = match v {
        Value::String(s) if s.is_empty() => return Ok(Value::Array(Vec::new())),
        Value::String(s) => s.clone(),
        other => other.to_string(), // JSON.parse coerces non-strings via String()
    };
    serde_json::from_str(&text).map_err(|e| format!("bad array column: {e}"))
}

const SELECT_BODY: &str = "
      SELECT
        c.id as entry_id,
        c.card_id,
        c.quantity,
        c.condition,
        c.printing,
        c.language,
        c.purchase_price,
        c.added_at,
        c.is_trade,
        c.notes,
        c.is_proxy,
        cc.name,
        -- The localized name for a non-English printing, so every view that
        -- renders a collection card can show it as the card actually reads.
        cc.printed_name,
        cc.supertype,
        cc.subtypes,
        cc.types,
        cc.cmc,
        cc.color_identity,
        cc.rarity,
        cc.set_id,
        cc.set_name,
        cc.number,
        cc.image_url,
        cc.price_trend,
        cc.price_normal,
        cc.price_holofoil,
        cc.price_currency,
        cc.price_source,
        cc.price_estimated,
        cc.tcgplayer_url,
        cc.cardmarket_url,
        cc.tcgplayer_product_id
      FROM collection c
      JOIN card_cache cc ON c.card_id = cc.id";

fn filter_clause(p: &CollectionParams) -> (String, Vec<rusqlite::types::Value>) {
    let mut sql = String::from("WHERE c.user_id = ?");
    let mut params = vec![rusqlite::types::Value::Integer(p.user_id)];
    if let Some(t) = p.is_trade {
        sql.push_str(" AND c.is_trade = ?");
        params.push(rusqlite::types::Value::Integer(t));
    }
    if let Some(cid) = &p.card_id {
        sql.push_str(" AND c.card_id = ?");
        params.push(rusqlite::types::Value::Text(cid.clone()));
    }
    (sql, params)
}

fn card_key(alias: &str) -> String {
    format!("LOWER(TRIM(COALESCE({alias}.name, '')))")
}

/// Step 1 of `checkedOutAllocation`: the per-card requirement totals of the
/// user's checked-out decks (basic lands excluded).
fn query_required_quantities(conn: &rusqlite::Connection, user_id: i64) -> rusqlite::Result<Vec<(String, f64)>> {
    let key = card_key("needed_cc");
    let required_sql = format!(
        "
    SELECT {key} AS card_key, SUM(dc.quantity) AS req
    FROM deck_cards dc
    JOIN card_cache needed_cc ON needed_cc.id = dc.card_id
    JOIN decks d ON dc.deck_id = d.id
    WHERE d.user_id = ?
      AND d.checked_out = 1
      AND dc.quantity > 0
      AND NOT ((LOWER(COALESCE(needed_cc.supertype, '')) = 'land' OR INSTR(LOWER(COALESCE(needed_cc.subtypes, '')), '\"land\"') > 0) AND ({key} IN ('plains', 'island', 'swamp', 'mountain', 'forest', 'wastes') OR INSTR(LOWER(COALESCE(needed_cc.subtypes, '')), '\"basic\"') > 0))
    GROUP BY {key}
  "
    );
    let mut stmt = conn.prepare_cached(&required_sql)?;
    let rows = stmt.query_map([user_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<f64>>(1)?.unwrap_or(0.0)))
    })?;
    rows.collect()
}

/// Step 2 of `checkedOutAllocation`: walk the user's owned entries for the
/// required keys newest-first, greedily reserving quantity per entry until
/// each card's requirement is satisfied.
fn accumulate_allocation(
    conn: &rusqlite::Connection,
    user_id: i64,
    keys_json: &str,
    mut remaining: HashMap<String, f64>,
) -> rusqlite::Result<HashMap<i64, f64>> {
    let key = card_key("owned_cc");
    let entries_sql = format!(
        "
    SELECT
      c.id AS entry_id,
      c.quantity,
      {key} AS card_key
    FROM card_cache owned_cc
    CROSS JOIN collection c
    WHERE c.card_id = owned_cc.id
      AND c.user_id = ?
      AND c.quantity > 0
      AND {key} IN (SELECT value FROM json_each(?))
    ORDER BY c.added_at DESC, c.id DESC
  "
    );
    let mut stmt = conn.prepare_cached(&entries_sql)?;
    let rows = stmt.query_map(rusqlite::params![user_id, keys_json], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, Option<f64>>(1)?.unwrap_or(0.0), r.get::<_, String>(2)?))
    })?;
    let mut alloc = HashMap::new();
    for row in rows {
        let (entry_id, qty, key) = row?;
        let need = remaining.get(&key).copied().unwrap_or(0.0);
        if need <= 0.0 {
            continue;
        }
        let take = qty.min(need);
        if take <= 0.0 {
            continue;
        }
        remaining.insert(key, need - take);
        alloc.insert(entry_id, take);
    }
    Ok(alloc)
}

/// `checkedOutAllocation` from `utils/collectionHelpers.js` (SQL expanded
/// from `sqlCardKey`/`sqlIsBasicLand` verbatim).
fn checked_out_allocation(conn: &rusqlite::Connection, user_id: i64) -> rusqlite::Result<HashMap<i64, f64>> {
    let required = query_required_quantities(conn, user_id)?;
    if required.is_empty() {
        return Ok(HashMap::new());
    }
    let keys_json = serde_json::to_string(&required.iter().map(|(k, _)| k).collect::<Vec<_>>())
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    accumulate_allocation(conn, user_id, &keys_json, required.into_iter().collect())
}

/// Run the full query + shaping for one cache miss. Errors surface as the
/// route's 500 body, matching Node's catch block.
///
/// Sequential reference implementation — the parallel fast path
/// (`build_body_parallel`) must stay byte-identical to this; that identity is
/// what the collection test suite pins.
pub fn build_body(
    pool: &DbPool,
    p: &CollectionParams,
) -> Result<(Vec<u8>, Option<u64>), String> {
    let (values, total) = build_values(pool, p)?;
    let body = serde_json::to_vec(&values).map_err(|e| e.to_string())?;
    Ok((body, total))
}

/// Query + parity-critical row shaping only (no serialization) — split out of
/// `build_body` so the perf probe can time the stages independently.
pub fn build_values(
    pool: &DbPool,
    p: &CollectionParams,
) -> Result<(Vec<Value>, Option<u64>), String> {
    let conn = pool.get().map_err(|e| e.to_string())?;
    let (filter_sql, params) = filter_clause(p);
    let total = count_total(&conn, p, &filter_sql, &params)?;
    let alloc = if !p.paginated || p.alloc {
        Some(checked_out_allocation(&conn, p.user_id).map_err(|e| e.to_string())?)
    } else {
        None
    };
    let raw = collect_raw_rows(&conn, p, &filter_sql, &params)?;
    let out = (0..raw.len())
        .map(|i| shape_row(raw.row(i), alloc.as_ref()))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((out, total))
}

/// The parallel fast path used by the handler on cache miss.
///
/// The SQLite cursor stays on one connection (one consistent snapshot) for
/// row collection; `checked_out_allocation` overlaps on a second pool
/// connection; shaping + per-row serialization run on scoped worker threads.
/// Each worker serializes its contiguous row range into ONE pooled chunk
/// buffer (iter-18 chunk arena) and the groups are stitched by hand —
/// byte-identical to `serde_json::to_vec` over the whole `Vec<Value>`
/// (`to_writer` shares the element formatter; comma joining is the same code
/// path), pinned by a test against the sequential oracle.
///
/// Kept for the byte-identity oracle, the incompressible-body fallback and
/// the perf probes; the route itself uses `build_body_stream` (memory queue
/// item 3) which never materializes the whole raw body.
pub fn build_body_parallel(
    pool: &Arc<DbPool>,
    p: &CollectionParams,
) -> Result<(Vec<u8>, Option<u64>), String> {
    let BuildInputs { raw_rows, alloc, total } = query_build_inputs(pool, p)?;
    let groups = serialize_groups(&raw_rows, alloc.as_ref())?;
    // RowStore released before stitching (queue item 3, second half): the
    // shaped group buffers are all that's needed from here on.
    drop(raw_rows);
    drop(alloc);
    Ok(shape_and_concat_parallel(groups, total))
}

/// Query stage shared by `build_body_parallel` and `build_body_stream`:
/// count + (overlapped) allocation + raw column collection on ONE connection.
struct BuildInputs {
    raw_rows: RowStore,
    alloc: Option<HashMap<i64, f64>>,
    total: Option<u64>,
}

fn query_build_inputs(pool: &Arc<DbPool>, p: &CollectionParams) -> Result<BuildInputs, String> {
    let conn = pool.get().map_err(|e| e.to_string())?;
    let (filter_sql, params) = filter_clause(p);
    let total = count_total(&conn, p, &filter_sql, &params)?;
    let need_alloc = !p.paginated || p.alloc;

    // Overlap the allocation queries with row collection: second connection,
    // same WAL snapshot semantics as running them sequentially (they were
    // already separate autocommit read statements).
    let alloc_pool = Arc::clone(pool);
    let user_id = p.user_id;
    let (raw_rows, alloc) = if need_alloc {
        std::thread::scope(|s| -> Result<(RowStore, Option<HashMap<i64, f64>>), String> {
            let alloc_handle = s.spawn(move || -> Result<HashMap<i64, f64>, String> {
                let conn = alloc_pool.get().map_err(|e| e.to_string())?;
                checked_out_allocation(&conn, user_id).map_err(|e| e.to_string())
            });
            let raw = collect_raw_rows(&conn, p, &filter_sql, &params)?;
            let a = alloc_handle
                .join()
                .map_err(|e| format!("alloc thread panicked: {}", panic_reason(&e)))??;
            Ok::<_, String>((raw, Some(a)))
        })?
    } else {
        (collect_raw_rows(&conn, p, &filter_sql, &params)?, None)
    };
    Ok(BuildInputs { raw_rows, alloc, total })
}

/// Shape + serialize one contiguous row range `[lo, hi)` into a single
/// pooled chunk buffer (`row,row,...`, no brackets). Shared by the
/// single-threaded and the scoped-worker paths of `serialize_groups`, which
/// keeps both byte-identical to the sequential oracle.
fn serialize_row_range(
    store: &RowStore,
    alloc: Option<&HashMap<i64, f64>>,
    lo: usize,
    hi: usize,
) -> Result<Vec<u8>, String> {
    let mut buf = take_chunk((hi - lo) * CHUNK_ROW_EST_BYTES + 64);
    for r in lo..hi {
        if r > lo {
            buf.push(b',');
        }
        let v = match shape_row(store.row(r), alloc) {
            Ok(v) => v,
            Err(e) => {
                give_chunk(buf);
                return Err(e);
            }
        };
        if let Err(e) = serde_json::to_writer(&mut buf, &v) {
            give_chunk(buf);
            return Err(format!("serialize row {r}: {e}"));
        }
    }
    Ok(buf)
}

/// Shape + serialize stage shared by both builders: worker threads each
/// serialize one contiguous row range into a single pooled chunk buffer.
fn serialize_groups(
    raw_rows: &RowStore,
    alloc: Option<&HashMap<i64, f64>>,
) -> Result<Vec<Vec<u8>>, String> {
    let nthreads = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .clamp(1, 4);
    let n = raw_rows.len();
    // Each group buffer holds `row,row,...` for one contiguous row range.
    if n < 4000 || nthreads == 1 {
        return Ok(vec![serialize_row_range(raw_rows, alloc, 0, n)?]);
    }
    let step = n.div_ceil(nthreads);
    let results = std::thread::scope(|s| {
        let handles: Vec<_> = (0..nthreads)
            .map(|t| {
                let lo = t * step;
                let hi = (lo + step).min(n);
                s.spawn(move || serialize_row_range(raw_rows, alloc, lo, hi))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().map_err(|e| format!("shape thread panicked: {}", panic_reason(&e)))?)
            .collect::<Vec<Result<Vec<u8>, String>>>()
    });
    let mut groups: Vec<Vec<u8>> = Vec::with_capacity(results.len());
    for g in results {
        match g {
            Ok(g) => groups.push(g),
            Err(e) => {
                for done in groups {
                    give_chunk(done);
                }
                return Err(e);
            }
        }
    }
    Ok(groups)
}

/// Concatenate the group buffers into the whole-array serialization and
/// return every buffer to the arena. `serde_json` writes elements back-to-back
/// separated by ',' inside the brackets, so concatenating the group buffers
/// (with ',' between non-empty groups) reproduces the whole-array
/// serialization byte for byte.
fn shape_and_concat_parallel(groups: Vec<Vec<u8>>, total: Option<u64>) -> (Vec<u8>, Option<u64>) {
    let mut body = Vec::with_capacity(groups.iter().map(|g| g.len() + 1).sum::<usize>() + 2);
    body.push(b'[');
    let mut first = true;
    for g in &groups {
        if g.is_empty() {
            continue;
        }
        if !first {
            body.push(b',');
        }
        body.extend_from_slice(g);
        first = false;
    }
    body.push(b']');
    for g in groups {
        give_chunk(g);
    }
    (body, total)
}

/// Outcome of the streaming build (BRIEF memory queue item 3, owner ruling
/// 2026-11-14): the full-collection body is never materialized.
pub enum StreamedBody {
    /// Body stayed under the single-encoding threshold: store raw + lazy gz
    /// exactly like the classic `put` path.
    Small { raw: Vec<u8>, total: Option<u64> },
    /// Body reached the threshold: the multi-member gzip and the Express
    /// body ETag were produced straight from the group stream (no raw body,
    /// no materialized members, no concat).
    Encoded { gz: Vec<u8>, etag: String, raw_len: usize, members: usize, total: Option<u64> },
}

/// Streaming full-body build: query + parallel serialize (identical buffers
/// to `build_body_parallel`, so identical bytes), then the group buffers are
/// consumed one at a time — each slice goes to the incremental SHA1 (the
/// Express-default ETag, same code path as `body_etag`) and to a rolling
/// 4 `MiB-member` gzip encoder (same flate2 write encoder and level 6 as
/// `gzip_at`, so single-member output is byte-identical to a one-shot
/// compression), and the buffer returns to the arena immediately. Peak
/// transient is one full set of group buffers + the retained gz output; the
/// old path also materialized the raw concat and the member copies.
pub fn build_body_stream(
    pool: &Arc<DbPool>,
    p: &CollectionParams,
    single_enc_min: u64,
) -> Result<StreamedBody, String> {
    let BuildInputs { raw_rows, alloc, total } = query_build_inputs(pool, p)?;
    // Cheap estimate of the serialized size (rows × ~1.1 KB) picks the
    // stream path; a shape that ends up under the threshold after all just
    // yields its buffered raw bytes — behaviour is threshold-exact either
    // way, this only avoids compressing bodies `put` would not pre-encode.
    let est = (raw_rows.len() as u64).saturating_mul(CHUNK_ROW_EST_BYTES as u64);
    let groups = serialize_groups(&raw_rows, alloc.as_ref())?;
    // Drop the raw column store before consuming the groups (queue item 3
    // "drop RowStore before stitching"): every worker Arc is joined here, so
    // this frees the whole Value store while the stitcher still has work.
    drop(raw_rows);
    drop(alloc);
    if est < single_enc_min {
        let (body, total) = shape_and_concat_parallel(groups, total);
        return Ok(StreamedBody::Small { raw: body, total });
    }
    Ok(stream_feed(groups, single_enc_min, total))
}

/// Size of one gzip member in the streamed multi-member encoding. Same as
/// `gzip_members`: each member is an independent flate2 gzip stream, so the
/// concatenation gunzips to the raw body and one-member output is
/// byte-identical to a one-shot `gzip_at`.
const MEMBER: usize = 4 << 20;

/// Incremental raw-body sink for `stream_feed`: every fed slice goes to the
/// incremental SHA1 (the Express-default ETag, same code path as `body_etag`)
/// and to a rolling 4 `MiB-member` gzip encoder (same flate2 write encoder and
/// level 6 as `gzip_at`), while the raw bytes stay buffered only as long as
/// the body could still land under the single-encoding threshold.
///
/// Encapsulates the hash/compress/threshold state machine so `stream_feed`
/// itself stays a simple group walk.
struct BodyStitcher {
    total: Option<u64>,
    threshold: usize,
    hasher: sha1::Sha1,
    raw_len: usize,
    /// Buffered raw bytes while the body could still land under `threshold`
    /// (the classic raw + lazy-gz storage shape); dropped once exceeded.
    small: Option<Vec<u8>>,
    gz: Vec<u8>,
    enc: Option<flate2::write::GzEncoder<Vec<u8>>>,
    member_bytes: usize,
    members: usize,
}

impl BodyStitcher {
    fn new(threshold: u64, total: Option<u64>) -> Self {
        use flate2::write::GzEncoder;
        Self {
            total,
            threshold: threshold as usize,
            hasher: <sha1::Sha1 as sha1::Digest>::new(),
            raw_len: 0,
            small: Some(Vec::new()),
            gz: Vec::new(),
            enc: Some(GzEncoder::new(Vec::new(), flate2::Compression::new(6))),
            member_bytes: 0,
            members: 0,
        }
    }

    /// Feed one slice of the logical raw body to hash + compress + small.
    fn feed(&mut self, slice: &[u8]) {
        use sha1::Digest;
        use std::io::Write;
        self.hasher.update(slice);
        let new_len = self.raw_len + slice.len();
        if let Some(s) = self.small.as_mut() {
            if new_len < self.threshold {
                s.extend_from_slice(slice);
            } else {
                self.small = None;
            }
        }
        let mut off = 0usize;
        while off < slice.len() {
            self.ensure_encoder();
            // INFALLIBLE: ensure_encoder guarantees an encoder right above
            let e = self.enc.as_mut().expect("encoder started above");
            let take = (MEMBER - self.member_bytes).min(slice.len() - off);
            // INFALLIBLE: writing into an in-memory Vec<u8> cannot fail
            e.write_all(&slice[off..off + take]).expect("vec write");
            self.member_bytes += take;
            off += take;
            if self.member_bytes == MEMBER {
                self.close_member();
            }
        }
        self.raw_len = new_len;
    }

    fn ensure_encoder(&mut self) {
        use flate2::write::GzEncoder;
        if self.enc.is_none() {
            self.enc = Some(GzEncoder::new(Vec::new(), flate2::Compression::new(6)));
            self.member_bytes = 0;
        }
    }

    fn close_member(&mut self) {
        // INFALLIBLE: a member is only closed while its encoder is open
        let done = self.enc.take().expect("encoder open");
        // INFALLIBLE: GzEncoder over Vec<u8> cannot hit an IO error
        self.gz.extend(done.finish().expect("gzip"));
        self.members += 1;
    }

    /// Finish the stream and classify: `Small` while under threshold, else
    /// `Encoded` with the body ETag computed from the incremental hash.
    fn finish(mut self) -> StreamedBody {
        if let Some(e) = self.enc.take() {
            // Final partial member; none is emitted after an exact MEMBER
            // boundary (matches `raw.chunks(MEMBER)` — no trailing empty chunk).
            // INFALLIBLE: GzEncoder over Vec<u8> cannot hit an IO error
            self.gz.extend(e.finish().expect("gzip"));
            self.members += 1;
        }
        if self.raw_len < self.threshold {
            // INFALLIBLE: small is only dropped once raw_len reaches threshold
            let raw = self.small.expect("raw_len < threshold ⇒ buffer never dropped");
            StreamedBody::Small { raw, total: self.total }
        } else {
            StreamedBody::Encoded {
                gz: self.gz,
                etag: etag_from_digest(self.raw_len, <sha1::Sha1 as sha1::Digest>::finalize(self.hasher)),
                raw_len: self.raw_len,
                members: self.members,
                total: self.total,
            }
        }
    }
}

/// Stitch groups straight into (etag, gzip) — see `build_body_stream`.
fn stream_feed(groups: Vec<Vec<u8>>, threshold: u64, total: Option<u64>) -> StreamedBody {
    let mut stitcher = BodyStitcher::new(threshold, total);
    stitcher.feed(b"[");
    let mut first = true;
    for g in &groups {
        if g.is_empty() {
            continue;
        }
        if !first {
            stitcher.feed(b",");
        }
        stitcher.feed(g.as_slice());
        first = false;
    }
    stitcher.feed(b"]");
    for g in groups {
        give_chunk(g);
    }
    stitcher.finish()
}

/// COUNT(*) companion for paginated shapes (same SQL as Node's count query).
fn count_total(
    conn: &rusqlite::Connection,
    p: &CollectionParams,
    filter_sql: &str,
    params: &[rusqlite::types::Value],
) -> Result<Option<u64>, String> {
    if !p.paginated || p.count_zero {
        return Ok(None);
    }
    let sql = format!(
        "SELECT COUNT(*) AS count
         FROM collection c
         JOIN card_cache cc ON c.card_id = cc.id
         {filter_sql}"
    );
    let mut stmt = conn.prepare_cached(&sql).map_err(|e| e.to_string())?;
    let n: i64 = stmt
        .query_row(rusqlite::params_from_iter(params.iter()), |r| r.get(0))
        .map_err(|e| e.to_string())?;
    Ok(Some(n as u64))
}

// ---------------------------------------------------------------------------
// Row store + chunk arena (iter 18)
// ---------------------------------------------------------------------------

/// Row-major strided store of the raw (unshaped) column values, one row of
/// `ALL_COLS.len()` values per stride. The old `Vec<Vec<Value>>` cost one
/// heap block per row (~27k blocks per full-collection build, all freed back
/// to glibc on every invalidation); the stride makes it one. `Arc` keeps the
/// shared-build `Clone` cheap.
#[derive(Clone)]
struct RowStore {
    vals: Arc<Vec<Value>>,
    width: usize,
}

impl RowStore {
    fn len(&self) -> usize {
        self.vals.len() / self.width
    }
    fn row(&self, r: usize) -> &[Value] {
        let off = r * self.width;
        &self.vals[off..off + self.width]
    }
}

/// Chunk arena (iter 18): a full-collection build serializes ~27k rows. It
/// used to allocate one `Vec<u8>` per row part; instead each worker
/// serializes its whole row range into ONE buffer borrowed from this pool,
/// which survives across builds. That kills the ~54k short-lived allocations
/// per invalidation behind the `collection_full` write-mix p99 tail (656–977 ms
/// at iter 17) and feeds the RSS ratchet (iter 15/16) far less: only the
/// final stitched body the cache keeps is a fresh allocation.
const CHUNK_KEEP_MAX_CAP: usize = 32 << 20;
// Memory queue item 3 (BRIEF, owner ruling 2026-11-14): the arena holds at
// most ONE full-build set (4 workers × a full-collection body spread across
// them, ≈28 MB) — with one build in flight there is no second build to feed,
// and hoarding two sets was pure retained ratchet.
const CHUNK_POOL_MAX_BUFFERS: usize = 4;
const CHUNK_POOL_MAX_BYTES: u64 = 32 << 20;
/// Per-row serialization-size estimate used to pre-size buffers (full
/// collection runs ≈1 KB/row).
const CHUNK_ROW_EST_BYTES: usize = 1152;

static CHUNK_POOL: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
static CHUNK_POOL_BYTES: AtomicU64 = AtomicU64::new(0);

/// Borrow a serialize buffer with at least `desired` capacity, preferring the
/// smallest pooled buffer that fits (best fit) so the big full-build buffers
/// stay reserved for full-build shapes.
fn take_chunk(desired: usize) -> Vec<u8> {
    let mut pool = CHUNK_POOL.guard();
    let mut best: Option<usize> = None;
    for (i, b) in pool.iter().enumerate() {
        if b.capacity() >= desired && !best.is_some_and(|j| b.capacity() >= pool[j].capacity()) {
            best = Some(i);
        }
    }
    match best {
        Some(i) => {
            let mut b = pool.swap_remove(i);
            CHUNK_POOL_BYTES.fetch_sub(b.capacity() as u64, Ordering::Relaxed);
            b.clear();
            b
        }
        None => Vec::with_capacity(desired),
    }
}

/// Return a serialize buffer for a later build to reuse. Oversized buffers
/// and retention beyond the pool budget are dropped to the allocator instead
/// of being hoarded.
fn give_chunk(mut buf: Vec<u8>) {
    let cap = buf.capacity();
    if cap == 0 || cap > CHUNK_KEEP_MAX_CAP {
        return;
    }
    if CHUNK_POOL_BYTES.fetch_add(cap as u64, Ordering::Relaxed) + cap as u64 > CHUNK_POOL_MAX_BYTES {
        CHUNK_POOL_BYTES.fetch_sub(cap as u64, Ordering::Relaxed);
        return;
    }
    buf.clear();
    let mut pool = CHUNK_POOL.guard();
    if pool.len() >= CHUNK_POOL_MAX_BUFFERS {
        drop(pool);
        CHUNK_POOL_BYTES.fetch_sub(cap as u64, Ordering::Relaxed);
        return;
    }
    pool.push(buf);
}

#[cfg(test)]
fn chunk_pool_len() -> usize {
    CHUNK_POOL.guard().len()
}

/// Step the main SELECT, returning the raw (unshaped) column values per row.
fn collect_raw_rows(
    conn: &rusqlite::Connection,
    p: &CollectionParams,
    filter_sql: &str,
    params: &[rusqlite::types::Value],
) -> Result<RowStore, String> {
    let mut sql = format!("{SELECT_BODY}\n      {filter_sql}\n      ORDER BY c.added_at DESC, c.id DESC");
    let mut params: Vec<rusqlite::types::Value> = params.to_vec();
    if p.paginated {
        sql.push_str("\n      LIMIT ? OFFSET ?");
        params.push(rusqlite::types::Value::Integer(p.limit));
        params.push(rusqlite::types::Value::Integer(p.offset));
    }
    let mut stmt = conn.prepare_cached(&sql).map_err(|e| e.to_string())?;
    let mut rows = stmt.query(rusqlite::params_from_iter(params.iter())).map_err(|e| e.to_string())?;
    let mut vals: Vec<Value> = Vec::with_capacity(ALL_COLS.len() * 512);
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        for i in 0..ALL_COLS.len() {
            vals.push(sqlite_value(row, i).map_err(|e| e.to_string())?);
        }
    }
    Ok(RowStore { vals: Arc::new(vals), width: ALL_COLS.len() })
}

/// Parity-critical single-row shaping (`parseCardRow` + `applyProxyRarity` +
/// `resolveCardPrice` + `checkedOutAllocation`). Shared by the sequential and
/// parallel paths so the shaping logic lives in exactly one place.
fn shape_row(raw: &[Value], alloc: Option<&HashMap<i64, f64>>) -> Result<Value, String> {
    // INFALLIBLE: names are literals drawn from ALL_COLS, so they always hit.
    let idx = |name: &str| ALL_COLS.iter().position(|c| *c == name).expect("column in ALL_COLS");
    let is_proxy = &raw[idx("is_proxy")];
    let printing = &raw[idx("printing")];
    let rarity_raw = &raw[idx("rarity")];

    let mut obj = Map::with_capacity(ALL_COLS.len() + 2);
    for (i, name) in ALL_COLS.iter().enumerate() {
        let v = match *name {
            "is_proxy" => Value::from(i64::from(truthy(is_proxy))),
            "rarity" => {
                if truthy(is_proxy) {
                    Value::String("Proxy".into())
                } else {
                    rarity_raw.clone()
                }
            }
            "subtypes" | "types" | "color_identity" => parse_array_col(&raw[i])?,
            "price_trend" => resolve_card_price(
                is_proxy,
                printing,
                &raw[idx("price_trend")],
                &raw[idx("price_normal")],
                &raw[idx("price_holofoil")],
            ),
            _ => raw[i].clone(),
        };
        obj.insert((*name).to_string(), v);
    }
    // applyProxyRarity appends base_rarity as a brand-new key (the SELECT
    // has no base_rarity column), landing it after the row keys.
    obj.insert("base_rarity".to_string(), rarity_raw.clone());
    if let Some(alloc) = &alloc {
        obj.insert(
            "checked_out_qty".to_string(),
            alloc
                .get(&raw[idx("entry_id")].as_i64().unwrap_or(-1))
                .map_or(Value::from(0), |q| json_num(*q)),
        );
    }
    Ok(Value::Object(obj))
}

// ---------------------------------------------------------------------------
// Cache
// ---------------------------------------------------------------------------

/// Background pre-warm (iter 14, owner hint "`collection_full` write-mix
/// rebuild could be incremental/pre-warmed"): poll the revision counter and
/// pre-build the post-bump body for recently-requested shapes, so the first
/// request after an invalidation never rides the ~400 ms full-body compute
/// path. Purely an optimization: the request-path miss build is untouched
/// and the refresher produces the identical body through the same code, so
/// strict parity (BRIEF rule 1) is unaffected.
const REFRESH_TICK: Duration = Duration::from_millis(250);
/// Only shapes requested within this window are pre-built; a shape nobody
/// asks for must not cost background query work (Node does no unrequested
/// work either).
const REFRESH_ACTIVE: Duration = Duration::from_secs(30);
/// Debounce: the revision must be observed stable across two consecutive
/// ticks before the fan-out — keeps in-flight edit+revert write pairs from
/// spawning builds for the intermediate state.
const REFRESH_DEBOUNCE_TICKS: u8 = 2;
/// After a failed pre-build, back off per key instead of retrying every tick.
const REFRESH_COOLDOWN: Duration = Duration::from_secs(5);
/// Soft cap on the recently-requested-shape map (params variety × users).
const RECENT_MAX: usize = 256;

/// Byte budget for stored bodies (raw + lazy gz). The 64-shape cap alone is
/// not a memory bound: six ~27 MB full-collection shapes plus allocator-
/// retained freed blocks ratcheted RSS to ~3 GB over a realistic run
/// (iter-15). Above this budget `put` LRU-evicts (least-recently-served
/// first) until the stored bytes fit.
///
/// Gate D iter-22: the 1 GiB default was chosen to stop the 3 GB runaway,
/// not as a target — per-leg bench attribution showed this budget alone
/// (+379 MB `VmHWM` on `collection_full_varied`) overshoots the idle-66/
/// peak-110 Gate D envelope. Default 256 MiB at iter-22; memory queue
/// item 7 (`MEMORY.md` #10) lowers it to 64 MiB: the realistic mix never
/// used more than a fraction of 256 while the number doubled the
/// worst-case retained store. Env-tunable
/// (`SCRYBOX_COLLECTION_CACHE_MAX_MB`) for hosts that want the old headroom.
const STORE_MAX_BYTES_DEFAULT: u64 = 64 << 20; // 64 MiB

/// Soft cap on the number of distinct cached shapes (review cj L5). The old
/// implementation `clear()`ed the whole map above it — flushing hot shapes
/// and inviting rebuild stampedes; `evict_over_count` now enforces the same
/// bound by LRU. Kept in sync with the shape cap the map was designed for;
/// the byte budget, not this, is the memory bound.
const ENTRY_MAX: usize = 64;

fn store_max_bytes() -> u64 {
    std::env::var("SCRYBOX_COLLECTION_CACHE_MAX_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .map_or(STORE_MAX_BYTES_DEFAULT, |mb| mb << 20)
}

/// Review M4 (memory design): bodies at least this large are cached in ONE
/// encoding — the gzip copy — instead of raw + lazy gz. The full-collection
/// shape is ~27 MB raw / ~3 MB gz, so the double copy cost ~30 MB per cached
/// shape while every realistic client (and the bench) asks for gzip.
/// Identity-encoded requests re-inflate on demand (deterministic: the bytes
/// are identical; the Express-default ETag is computed over raw at build).
/// Below the threshold entries keep raw + lazy gz: a lazy compress costs
/// ~1 ms for small shapes, and pre-compressing every cheap paged shape would
/// charge the (bench-critical) first-hit latency for no real memory win.
const SINGLE_ENC_MIN_BYTES: u64 = 4 << 20; // 4 MiB

/// Freed bytes (pruned/evicted) in one `put` before the refresher tick is
/// asked to return heap to the OS (`malloc_trim`). Small churn is left for
/// the allocator to reuse; the refresher swaps this flag off the request
/// path so the trim never lands on a serving thread.
pub(crate) const TRIM_DIRTY_BYTES: u64 = 64 << 20; // 64 MiB
/// Cost gate for the pre-warm fan-out (iter 15). Unbudgeted fan-out over
/// every recent shape — cheap paged builds included — kept 2 of the 4 cores
/// busy on every write-mix tick, starved the `search_db` request path
/// (realistic rps collapsed 5136 → 32–186) and grew RSS to ~3.5 GB vs
/// iter-12's 1147 MB. Only shapes whose LAST successful build cost at least
/// this many ms are worth pre-warming; cheap shapes rebuild lazily for free.
/// Overridable per-process via `AppState::prewarm_min_cost_ms`
/// (`SCRYBOX_PREWARM_MIN_COST_MS`).
pub(crate) const PREWARM_MIN_COST_MS_DEFAULT: u64 = 40;
/// Per-generation estimate-time budget (iter 15): a settled revision fans out
/// at most this much estimated build time (summed from last-build costs),
/// most-recently-requested first. Bounds the blast radius when many expensive
/// shapes are all recent at once.
const PREWARM_GEN_BUDGET_MS: u64 = 2_000;
/// Recent entries older than this are dropped when the reaper runs.
const RECENT_WINDOW: Duration = Duration::from_secs(120);

/// Cache validity key. `coll` is `collection_read_revision` (bumped by
/// `collection/card_cache` triggers); `deck` is `deck_list_revision` (bumped
/// by `decks/deck_cards` triggers) and is only meaningful for shapes with
/// `needs_alloc()` — every other shape stores and compares `NO_DECK` so a
/// deck edit never invalidates plain pages (review 2026-11-13 C1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RevPair {
    coll: i64,
    deck: i64,
}

/// Deck-revision value for shapes that do not embed `checked_out_qty`.
pub const NO_DECK: i64 = 0;
/// Deck-revision value when the counter row is missing on an alloc shape —
/// distinct from every real revision so the entry self-heals once the
/// counter exists (mirrors `rev_i` = -1 for a missing collection counter).
pub const DECK_MISSING: i64 = i64::MIN;

impl RevPair {
    /// Validity key for one shape. Non-alloc shapes ignore the deck
    /// counter entirely; alloc shapes must rebuild when EITHER counter moves.
    pub fn for_shape(p: &CollectionParams, coll: Option<i64>, deck: Option<i64>) -> RevPair {
        RevPair {
            coll: coll.unwrap_or(-1),
            deck: if p.needs_alloc() { deck.unwrap_or(DECK_MISSING) } else { NO_DECK },
        }
    }
}

impl From<i64> for RevPair {
    /// Plain-collection-revision construction (non-alloc shapes, tests).
    fn from(coll: i64) -> Self {
        RevPair { coll, deck: NO_DECK }
    }
}

/// Single-flight slot key: cache key + validity pair (review 2026-11-13 H1,
/// same pattern as `search.rs`'s `format!("{key}\u{0}{rev_i}")`). Without the
/// revision in the slot key, a build started at R1 owns the coalescing cell;
/// a request that already probed R2 calls `slot(key)`, gets handed the R1
/// cell by `get_or_try_init`, and can serve the stale R1 body under the
/// route ETag computed from R2 — sticky in the browser cache until the next
/// write. Keying the slot by the pair makes each revision a separate
/// coalescing group; stale in-flight builds simply lose the race.
fn slot_key(key: &str, rp: RevPair) -> String {
    format!("{key}\u{0}{}\u{0}{}", rp.coll, rp.deck)
}

pub struct CacheEntry {
    rev: i64,
    deck_rev: i64,
    /// Raw JSON body. Large shapes (>= `CollectionCache::single_enc_min`)
    /// store ONLY the gzip copy (review M4) and keep this `None` — identity
    /// clients re-inflate on demand via [`CacheEntry::raw_body`].
    raw: Option<Bytes>,
    /// Uncompressed body length, retained even when `raw` is dropped: the
    /// 1 KB compression threshold and the identity-encode path need it.
    raw_len: usize,
    total: Option<u64>,
    /// Express-default body ETag, computed once with the body (over RAW —
    /// stable regardless of which encoding is stored).
    etag: String,
    /// gzip is filled lazily on the first gzip-demanding hit for small
    /// shapes; large shapes have it pre-filled at `put` (single-encoding,
    /// review M4). Node pays for compression inside each response that asks
    /// for it; precomputing small shapes at build time charged ~300 ms per
    /// rebuild even on clients (and the bench) that never send
    /// Accept-Encoding.
    gz: OnceCell<Bytes>,
    /// Monotonic LRU clock value: stamped at `put`, refreshed on every cache
    /// hit in `get`. Eviction under `STORE_MAX_BYTES` drops the smallest.
    seen: AtomicU64,
}

impl CacheEntry {
    /// Heap held by this entry: whichever encoding(s) are actually stored
    /// (small shapes: raw + lazily-built gz; large shapes: gz only, M4).
    fn bytes(&self) -> u64 {
        self.raw.as_ref().map_or(0, |r| r.len() as u64)
            + self.gz.get().map_or(0, |g| g.len() as u64)
    }

    /// Body for an identity-encoded client: the stored raw copy, or — for
    /// gz-only (M4) entries — a fresh inflate of the stored gzip. Inflating
    /// is deterministic, so the bytes are identical and the Express-default
    /// ETag (computed over raw at build) stays valid.
    async fn raw_body(&self) -> Result<Bytes, String> {
        if let Some(r) = &self.raw {
            return Ok(r.clone());
        }
        let gz = self
            .gz
            .get()
            .cloned()
            .ok_or_else(|| "gz-only entry has no gz (put invariant broken)".to_string())?;
        tokio::task::spawn_blocking(move || {
            gunzip_bytes(&gz).map(Bytes::from).map_err(|e| format!("gunzip: {e}"))
        })
        .await
        .map_err(|e| format!("gunzip task panicked: {e}"))?
    }

    /// Body for a gzip-encoded client: the stored gzip copy when present,
    /// else the lazy parallel compress of raw (coalesced through the
    /// `OnceCell`, as before).
    async fn gz_body(&self) -> Result<Bytes, String> {
        let raw = self.raw.clone();
        self.gz
            .get_or_try_init(move || async move {
                let raw = raw.ok_or_else(|| {
                    std::io::Error::other("gz-only entry must have gz pre-filled at put")
                })?;
                tokio::task::spawn_blocking(move || {
                    Ok::<_, std::io::Error>(Bytes::from(gzip_members(&raw, 6)))
                })
                .await
                .map_err(|e| std::io::Error::other(format!("gzip task panicked: {e}")))?
            })
            .await
            .cloned()
            .map_err(|e| e.to_string())
    }
}

/// Inflate a (possibly multi-member) gzip body back to the exact raw bytes.
/// Multi-member matters: [`gzip_members`] concatenates independently
/// compressed members, and a plain `GzDecoder` would stop after the first.
pub(crate) fn gunzip_bytes(gz: &[u8]) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut out = Vec::new();
    flate2::bufread::MultiGzDecoder::new(gz).read_to_end(&mut out)?;
    Ok(out)
}

/// Single-flight slot, same shape as the stats cache (`stats.rs`): every
/// concurrent miss on one key shares a single query+shape+serialize. Without
/// it, a write-mix bench stampede runs duplicate ~26 MB builds per shape.
type ComputeSlot = OnceCell<Result<Arc<CacheEntry>, String>>;

/// Bookkeeping attached to a stored body at `put`/`put_encoded` time: the
/// paginated `total` echoed by the count query and the measured build time
/// (the pre-warm cost gate's input).
struct StoreMeta {
    total: Option<u64>,
    cost: Duration,
}

/// A pre-encoded large shape handed to `put_encoded`: gz + body ETag straight
/// off the `build_body_stream` group stream.
struct EncodedBody {
    gz: Vec<u8>,
    etag: String,
    raw_len: usize,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<String, Arc<CacheEntry>>,
    inflight: HashMap<String, Arc<ComputeSlot>>,
    /// Shapes requested recently, with their parsed params — the candidate
    /// set for the background refresher (see `spawn_refresher`).
    recent: HashMap<String, (CollectionParams, Instant)>,
    /// Last successful build time (ms) per shape key — the pre-warm cost
    /// gate's input (iter 15). Absent = never built, so never pre-warmed.
    cost: HashMap<String, u64>,
    /// Per-key backoff after a failed pre-build (refresher only).
    cooldown: HashMap<String, Instant>,
}

/// Serialized responses keyed by (params, `collection_read_revision`).
/// Node's write triggers bump the revision, which invalidates every entry.
pub struct CollectionCache {
    inner: Mutex<Inner>,
    /// Number of full bodies actually computed (single-flight test + ops).
    computes: AtomicU64,
    /// Cross-key cap on concurrent full builds (a full shape is ~26 MB raw;
    /// unbounded builds under stampede drove RSS to ~4 GB in iter 4's
    /// realistic run).
    ///
    /// ONE full build at a time — memory queue item 3 (BRIEF, owner ruling
    /// 2026-11-14). The old permits=2 was a speed decision made while a
    /// build materialized raw + concat + members; with `build_body_stream`
    /// the dominant transients are gone (no whole-body concat, no member
    /// copies, `RowStore` dropped before stitching), the chunk pool is sized
    /// for exactly one build, and the second concurrent build only queued
    /// an identical ~600 ms build — halving the build-stampede transient is
    /// the point of the queue item.
    builds: Arc<Semaphore>,
    /// Monotonic LRU clock stamped into `CacheEntry::seen` (a clock, not a
    /// wall clock: tests get deterministic eviction order).
    clock: AtomicU64,
    /// Byte budget for `Inner::entries` bodies; settable in tests.
    max_bytes: AtomicU64,
    /// Bodies at least this large are stored gz-only (review M4: one
    /// encoding per body); settable in tests. Below it, entries keep raw and
    /// build gz lazily on first gzip demand (serve-latency trade).
    single_enc_min: AtomicU64,
    /// Freed-bytes threshold that arms `trim_dirty`; settable in tests.
    trim_dirty_bytes: AtomicU64,
    /// True once a `put` freed at least `trim_dirty_bytes` and the heap has
    /// not been returned yet (the refresher tick swaps it off).
    trim_dirty: AtomicBool,
    /// Highest revision any entry was built for. Entries from older
    /// generations are dead weight (`get` filters by exact rev) and get
    /// pruned on the next `put`.
    max_rev: AtomicI64,
}

impl Default for CollectionCache {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            computes: AtomicU64::new(0),
            builds: Arc::new(Semaphore::new(1)),
            clock: AtomicU64::new(0),
            max_bytes: AtomicU64::new(store_max_bytes()),
            single_enc_min: AtomicU64::new(SINGLE_ENC_MIN_BYTES),
            trim_dirty_bytes: AtomicU64::new(TRIM_DIRTY_BYTES),
            trim_dirty: AtomicBool::new(false),
            max_rev: AtomicI64::new(i64::MIN),
        }
    }
}

/// The inflight half of the single-flight (see [`crate::flight`]): the
/// explicit finish only ran on the linear path; the paired
/// [`crate::flight::SlotGuard`] reclaims the (rev-stamped) slot key on the
/// panic path too (refresher spawn, request path).
impl crate::flight::FlightCache for CollectionCache {
    type Slot = ComputeSlot;
    fn flight_slot(&self, key: &str) -> Arc<Self::Slot> {
        self.slot(key)
    }
    fn flight_remove(&self, key: &str, slot: &Arc<Self::Slot>) {
        if self.inner.guard().inflight.get(key).is_some_and(|c| Arc::ptr_eq(c, slot)) {
            self.finish(key);
        }
    }
    #[cfg(test)]
    fn flight_len(&self, key: &str) -> usize {
        usize::from(self.inner.guard().inflight.contains_key(key))
    }
}

impl CollectionCache {
    pub fn new() -> Self {
        Self::default()
    }
    fn get(&self, key: &str, rev: impl Into<RevPair>) -> Option<Arc<CacheEntry>> {
        let rp = rev.into();
        let e = self.inner.guard();
        let hit = e
            .entries
            .get(key)
            .filter(|e| e.rev == rp.coll && e.deck_rev == rp.deck)
            .cloned();
        if let Some(entry) = &hit {
            // Serve = most-recently-used; the byte-budget eviction reads
            // this clock to pick its victim.
            entry.seen.store(self.clock.fetch_add(1, Ordering::Relaxed), Ordering::Relaxed);
        }
        hit
    }
    /// Review cj L5: hold the map to `ENTRY_MAX` distinct shapes by evicting
    /// the least-recently-served entries first — the same seen-clock victim
    /// choice as the byte budget. Runs after the insert, so the newest shape
    /// (highest seen) is never self-evicted.
    fn evict_over_count(e: &mut Inner) -> u64 {
        let mut freed: u64 = 0;
        while e.entries.len() > ENTRY_MAX {
            let victim = e
                .entries
                .iter()
                .min_by_key(|(_, v)| v.seen.load(Ordering::Relaxed))
                .map(|(k, _)| k.clone());
            match victim {
                Some(k) => {
                    if let Some(v) = e.entries.remove(&k) {
                        freed += v.bytes();
                    }
                }
                None => break,
            }
        }
        freed
    }
    /// LRU-evict until stored bytes (raw + any gz copy) fit `max_bytes`;
    /// never evicts the last entry. Returns bytes freed.
    fn evict_over_budget(&self, e: &mut Inner) -> u64 {
        let mut freed: u64 = 0;
        let budget = self.max_bytes.load(Ordering::Relaxed);
        let mut total_bytes: u64 = e.entries.values().map(|v| v.bytes()).sum();
        while total_bytes > budget && e.entries.len() > 1 {
            let victim = e
                .entries
                .iter()
                .min_by_key(|(_, v)| v.seen.load(Ordering::Relaxed))
                .map(|(k, _)| k.clone());
            match victim {
                Some(k) => {
                    if let Some(v) = e.entries.remove(&k) {
                        total_bytes -= v.bytes();
                        freed += v.bytes();
                    }
                }
                None => break,
            }
        }
        freed
    }
    /// Review M3: the gz copy is filled lazily after `put`'s budget check, so
    /// re-run eviction once it lands to keep raw+gz inside `max_bytes`.
    fn account_encoded(&self) {
        let freed = {
            let mut e = self.inner.guard();
            self.evict_over_budget(&mut e)
        };
        if freed >= self.trim_dirty_bytes.load(Ordering::Relaxed) && freed > 0 {
            self.trim_dirty.store(true, Ordering::Relaxed);
        }
    }
    /// Store a freshly built entry and return it. `meta` carries the
    /// paginated `total` and the measured build time (permit acquired → body
    /// complete), recorded for the pre-warm cost gate (iter 15).
    ///
    /// Memory hygiene (iter 16), all under the entries lock:
    /// - bodies from superseded generations are dropped (`get` filters by
    ///   exact rev, so they are pure RSS weight);
    /// - total stored bytes are held under `max_bytes` by evicting the
    ///   least-recently-served entries first;
    /// - a big enough drop arms `trim_dirty` so the refresher tick returns
    ///   the freed heap to the OS off the request path (glibc keeps large
    ///   freed blocks in its arenas otherwise).
    fn put(&self, key: String, rev: impl Into<RevPair>, raw: Vec<u8>, meta: StoreMeta) -> Arc<CacheEntry> {
        let rp = rev.into();
        let StoreMeta { total, cost } = meta;
        let etag = body_etag(&raw);
        let raw_len = raw.len();
        let seen = self.clock.fetch_add(1, Ordering::Relaxed);
        // Review M4 (one encoding per body): large shapes are stored gz-only.
        // Compressing here (the build thread, never a runtime worker) costs
        // one ~150 ms parallel member-gzip per FULL build — a build happens
        // once per revision-generation per shape, while the raw+gz double
        // copy (~1.2x body size extra RSS per cached shape) was paid on every
        // generation the budget kept alive. Guard: gz must win >= 50% (JSON
        // always does; incompressible bodies keep raw + the lazy gz path so
        // an adversarial body can never grow the store).
        let (raw_keep, gz) = if raw_len as u64 >= self.single_enc_min.load(Ordering::Relaxed) {
            let gz = Bytes::from(gzip_members(&raw, 6));
            if gz.len().saturating_mul(2) < raw_len {
                (None, Some(gz))
            } else {
                (Some(Bytes::from(raw)), None)
            }
        } else {
            (Some(Bytes::from(raw)), None)
        };
        let gz_cell = match gz {
            Some(g) => OnceCell::new_with(Some(g)),
            None => OnceCell::new(),
        };
        let entry = Arc::new(CacheEntry {
            rev: rp.coll,
            deck_rev: rp.deck,
            raw: raw_keep,
            raw_len,
            total,
            etag,
            gz: gz_cell,
            seen: AtomicU64::new(seen),
        });
        self.store_entry(&key, Arc::clone(&entry), cost);
        entry
    }

    /// Store a pre-encoded large shape produced by `build_body_stream`
    /// (memory queue item 3): the gz and the body ETag came straight off the
    /// group stream, so the raw body never existed. Storage shape is exactly
    /// what `put` produces for a compressible large body (gz-only, raw None).
    fn put_encoded(
        &self,
        key: String,
        rev: impl Into<RevPair>,
        body: EncodedBody,
        meta: StoreMeta,
    ) -> Arc<CacheEntry> {
        let rp = rev.into();
        let StoreMeta { total, cost } = meta;
        let EncodedBody { gz, etag, raw_len } = body;
        let gz_cell = OnceCell::new_with(Some(Bytes::from(gz)));
        let entry = Arc::new(CacheEntry {
            rev: rp.coll,
            deck_rev: rp.deck,
            raw: None,
            raw_len,
            total,
            etag,
            gz: gz_cell,
            seen: AtomicU64::new(self.clock.fetch_add(1, Ordering::Relaxed)),
        });
        self.store_entry(&key, Arc::clone(&entry), cost);
        entry
    }

    /// Build + store one shape (the route/refresher hot path, memory queue
    /// item 3): stream the body, keep gz-only for large compressible shapes
    /// (the stream never materialized raw), raw + lazy gz for small ones.
    /// Incompressible large bodies (adversarial only — the same >= 50%
    /// guard as `put`) fall back to the classic whole-body path so the
    /// store can keep raw. Callers hold the build permit around this.
    pub fn build_and_store(
        &self,
        pool: &Arc<DbPool>,
        p: &CollectionParams,
        key: String,
        rev: impl Into<RevPair>,
    ) -> Result<Arc<CacheEntry>, String> {
        let t0 = Instant::now();
        let min = self.single_enc_min.load(Ordering::Relaxed);
        match build_body_stream(pool, p, min)? {
            StreamedBody::Small { raw, total } => {
                Ok(self.put(key, rev, raw, StoreMeta { total, cost: t0.elapsed() }))
            }
            StreamedBody::Encoded { gz, etag, raw_len, total, .. } => {
                if gz.len().saturating_mul(2) < raw_len {
                    Ok(self.put_encoded(
                        key,
                        rev,
                        EncodedBody { gz, etag, raw_len },
                        StoreMeta { total, cost: t0.elapsed() },
                    ))
                } else {
                    let (body, total) = build_body_parallel(pool, p)?;
                    Ok(self.put(key, rev, body, StoreMeta { total, cost: t0.elapsed() }))
                }
            }
        }
    }

    /// Shared bookkeeping tail of `put`/`put_encoded`, under the entries lock:
    /// - bodies from superseded generations are dropped (`get` filters by
    ///   exact rev, so they are pure RSS weight);
    /// - total stored bytes are held under `max_bytes` by evicting the
    ///   least-recently-served entries first;
    /// - a big enough drop arms `trim_dirty` so the refresher tick returns
    ///   the freed heap to the OS off the request path (glibc keeps large
    ///   freed blocks in its arenas otherwise).
    fn store_entry(&self, key: &str, entry: Arc<CacheEntry>, cost: Duration) {
        self.max_rev.fetch_max(entry.rev, Ordering::Relaxed);
        let live_rev = self.max_rev.load(Ordering::Relaxed);
        let mut freed: u64 = 0;
        {
            let mut e = self.inner.guard();
            e.cost.insert(key.to_string(), cost.as_millis() as u64);
            e.entries.insert(key.to_string(), entry);
            e.entries.retain(|_, v| {
                if v.rev == live_rev {
                    true
                } else {
                    freed += v.bytes();
                    false
                }
            });
            // Review cj L5: the pre-insert unconditional clear() at >64
            // shapes wiped hot entries too (periodic full-cache flushes +
            // rebuild stampedes under varied-shape traffic). Evict by LRU
            // count AFTER the insert instead — same seen-clock as the byte
            // budget, so the newest shape is never self-evicted.
            freed += Self::evict_over_count(&mut e);
            freed += self.evict_over_budget(&mut e);
        }
        if freed >= self.trim_dirty_bytes.load(Ordering::Relaxed) {
            self.trim_dirty.store(true, Ordering::Relaxed);
        }
        self.computes.fetch_add(1, Ordering::Relaxed);
    }
    /// Swap off the "heap was freed" flag (refresher tick → `malloc_trim`).
    fn take_trim(&self) -> bool {
        self.trim_dirty.swap(false, Ordering::Relaxed)
    }
    /// The coalescing slot for a key (created on first miss).
    fn slot(&self, key: &str) -> Arc<ComputeSlot> {
        self.inner.guard().inflight.entry(key.to_string()).or_default().clone()
    }
    /// Drop a finished slot so the NEXT miss starts a fresh computation.
    fn finish(&self, key: &str) {
        self.inner.guard().inflight.remove(key);
    }
    /// Record a request for this params shape (refresher candidate).
    fn touch(&self, p: &CollectionParams) {
        let key = p.cache_key();
        let mut e = self.inner.guard();
        if e.recent.len() > RECENT_MAX && !e.recent.contains_key(&key) {
            e.recent.retain(|_, (_, seen)| seen.elapsed() < RECENT_WINDOW);
            e.cooldown.retain(|_, t| t.elapsed() < REFRESH_COOLDOWN);
            let alive: std::collections::HashSet<String> = e.recent.keys().cloned().collect();
            e.cost.retain(|k, _| alive.contains(k));
        }
        e.recent.insert(key, (p.clone(), Instant::now()));
    }
    /// The refresher's fan-out set for one generation (iter 15): recent
    /// shapes that (a) were built at least once, (b) whose last build cost
    /// ≥ `min_cost_ms` (cheap shapes are cheaper to rebuild lazily than to
    /// pre-build on every bump), taken most-recently-requested first until
    /// `budget_ms` of estimated build time is spent. Never-built shapes are
    /// excluded — the request path pays their first build and records the
    /// cost for a later generation.
    fn prewarm_keys(&self, window: Duration, min_cost_ms: u64, budget_ms: u64) -> Vec<(String, CollectionParams)> {
        let e = self.inner.guard();
        let mut v: Vec<_> = e
            .recent
            .iter()
            .filter(|(_, (_, seen))| seen.elapsed() < window)
            .filter_map(|(k, (p, seen))| e.cost.get(k).map(|c| (k.clone(), p.clone(), *seen, *c)))
            .collect();
        v.sort_by_key(|(_, _, seen, _)| std::cmp::Reverse(*seen));
        let mut out = Vec::new();
        let mut spent: u64 = 0;
        for (k, p, _, c) in v {
            if c < min_cost_ms {
                continue;
            }
            if !out.is_empty() && spent + c > budget_ms {
                break;
            }
            spent += c;
            out.push((k, p));
        }
        out
    }
    /// True when the stored entry for `key` already carries the current rev.
    fn is_current(&self, key: &str, rev: impl Into<RevPair>) -> bool {
        let rp = rev.into();
        let e = self.inner.guard();
        e.entries
            .get(key)
            .is_some_and(|e| e.rev == rp.coll && e.deck_rev == rp.deck)
    }
    /// A build already in flight for this key (request-path or refresher) —
    /// the poller skips it this tick; the slot's owner will land the body.
    fn inflight_contains(&self, key: &str) -> bool {
        self.inner.guard().inflight.contains_key(key)
    }
    fn on_cooldown(&self, key: &str) -> bool {
        let e = self.inner.guard();
        match e.cooldown.get(key) {
            Some(t) => t.elapsed() < REFRESH_COOLDOWN,
            None => false,
        }
    }
    fn refresh_failed(&self, key: &str) {
        self.inner.guard().cooldown.insert(key.to_string(), Instant::now());
    }
    /// Observability for the single-flight test and ops dashboards.
    pub fn computes(&self) -> u64 {
        self.computes.load(Ordering::Relaxed)
    }
    async fn build_permit(&self) -> tokio::sync::OwnedSemaphorePermit {
        // INFALLIBLE: acquire_owned only fails once the semaphore is
        // closed, and this cache-owned semaphore is never closed.
        Arc::clone(&self.builds).acquire_owned().await.expect("build semaphore")
    }
}

/// glibc holds freed multi-MB blocks in its arenas (dynamic mmap threshold
/// climbs to 32 MB, and `free` only trims the heap top), so a run that
/// repeatedly rebuilds the ~27 MB full-collection body ratchets RSS upward
/// even when the cache map holds only a few live bodies (iter-15: ~3 GB
/// against a live set well under 1 GB). Three levers, set once at boot
/// (memory queue item 2 / review `MEMORY.md` #4, owner ruling 2026-11-13
/// 20:25): allocations ≥ `ALLOC_MMAP_THRESHOLD_BYTES` always go through mmap
/// (munmapped on free — covers the 27-32 MB full-collection bodies, gz
/// members and the 32 MB chunk-pool buffers, which at the old 64 MB ceiling
/// lived in the brk/arena heap and fragmented it — the 224 MB `[heap]`
/// region in `MEMORY.md`'s a2mmap0 sample); the trim threshold is pinned so
/// `malloc_trim` can return the rest; and the arena count defaults to
/// `ARENA_MAX_DEFAULT` IN CODE so the win no longer depends on the launcher
/// exporting `MALLOC_ARENA_MAX` (an explicit, valid env value still wins —
/// it is glibc's own boot-time setting and the operator's intent).
pub fn tune_allocator() {
    #[cfg(target_env = "gnu")]
    {
        // SAFETY: mallopt is safe to call at runtime for these M_* commands;
        // each call sets one independent glibc allocator knob to a constant,
        // in-range value, and glibc serialises mallopt internally.
        #[expect(
            clippy::multiple_unsafe_ops_per_block,
            reason = "three independent mallopt knobs, all set together once at boot"
        )]
        unsafe {
            libc::mallopt(libc::M_MMAP_THRESHOLD, ALLOC_MMAP_THRESHOLD_BYTES);
            libc::mallopt(libc::M_TRIM_THRESHOLD, 1 << 20);
            if arena_max_from_env().is_none() {
                libc::mallopt(libc::M_ARENA_MAX, ARENA_MAX_DEFAULT);
            }
        }
    }
}

/// Owner-bound 4-8 MB (`MEMORY.md` #4: measured with no speed cost; the mmap/
/// munmap per 27 MB build adds ~1 ms, negligible against the build cost).
/// 8 MB keeps sub-body-sized working sets (search pages, chunk pieces)
/// arena-side while every full build lands in mmap'd, free()-returned pages.
pub(crate) const ALLOC_MMAP_THRESHOLD_BYTES: libc::c_int = 8 << 20;
/// Matches the `MALLOC_ARENA_MAX`=2 both lanes already run (`MEMORY.md` #1:
/// the single biggest env lever, −345 MB peak on this 4-core box).
pub(crate) const ARENA_MAX_DEFAULT: libc::c_int = 2;

/// `MALLOC_ARENA_MAX` honoured when set to a positive integer (glibc reads
/// it itself at boot; the in-code default must not silently override an
/// operator's value). Garbage/0/negative/unset → None → apply the default.
fn arena_max_from_env() -> Option<libc::c_int> {
    std::env::var("MALLOC_ARENA_MAX")
        .ok()?
        .trim()
        .parse::<libc::c_int>()
        .ok()
        .filter(|v| *v > 0)
}

/// Idle-heap return (`MEMORY.md` #4): trim used to run ONLY when a prune or
/// eviction freed ≥ `TRIM_DIRTY_BYTES` (64 MB), so during quiet periods the
/// freed multi-MB blocks just sat in the arenas — `MEMORY.md` measured settle
/// stuck at 388-443 MB because the trim never fired. This timer trims every
/// 30 s while NEITHER cache has produced a body (both `computes` counters
/// unchanged), i.e. only when no request-path compute is in flight or just
/// landed; a full `malloc_trim` costs well under a ms at these heap sizes
/// (iter-24 measurement), so a quiet 2 s poll is the whole cost.
const IDLE_TRIM_TICK: Duration = Duration::from_secs(2);
const IDLE_TRIM_QUIET_TICKS: u32 = 15;

pub fn spawn_idle_trim_timer(state: &AppState) {
    let collection = Arc::clone(&state.collection_cache);
    let search = Arc::clone(&state.search_cache);
    tune_allocator(); // idempotent; runs even when the collection/search groups are off
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(IDLE_TRIM_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last: Option<(u64, u64)> = None;
        let mut quiet_ticks: u32 = 0;
        loop {
            tick.tick().await;
            if idle_trim_due(&mut last, (collection.computes(), search.computes()), &mut quiet_ticks) {
                trim_heap();
            }
        }
    });
}

/// Decision core of `spawn_idle_trim_timer`, pure for testing: returns true
/// once per `IDLE_TRIM_QUIET_TICKS` consecutive ticks during which the
/// computes pair was unchanged, resetting the streak whenever it fires or
/// the counters move.
fn idle_trim_due(last: &mut Option<(u64, u64)>, now: (u64, u64), quiet_ticks: &mut u32) -> bool {
    if *last == Some(now) {
        *quiet_ticks = quiet_ticks.saturating_add(1);
    } else {
        *last = Some(now);
        *quiet_ticks = 0;
    }
    if *quiet_ticks >= IDLE_TRIM_QUIET_TICKS {
        *quiet_ticks = 0;
        true
    } else {
        false
    }
}

/// Return free heap pages to the OS. Runs on the refresher timer only
/// (never a serving thread); armed by `put` freeing ≥ `TRIM_DIRTY_BYTES`.
pub(crate) fn trim_heap() {
    #[cfg(target_env = "gnu")]
    {
        // SAFETY: malloc_trim(0) is safe from any thread at any time; glibc
        // serialises it internally and it only releases unused heap pages.
        unsafe {
            libc::malloc_trim(0);
        }
    }
}

/// Background pre-warm (iter 14, owner hint): poll the `collection_read_revision`
/// counter and, after a bump settles, pre-build the current body for every
/// recently-requested shape through the SAME single-flight slot and build
/// semaphore as the request path. Requests landing after an invalidation are
/// then answered from the cache instead of waiting on a ~400 ms (full shape)
/// blocking build. Bodies are produced by the streaming build
/// (`build_and_store` → `build_body_stream`), so the refresher takes the
/// same path, and this cannot change any response — strict parity is preserved
/// (unlike the stats route's bounded-SWR exception, this route needs none).
///
/// Costs are bounded: only shapes requested within `REFRESH_ACTIVE`, only
/// shapes whose last build cost ≥ the cost gate (cheap shapes rebuild
/// lazily — unbudgeted fan-out of 50+ cheap shapes per write-mix tick
/// starved the request path and ballooned RSS, iter-15 fix), at most
/// `PREWARM_GEN_BUDGET_MS` of estimated build time per settled revision, only
/// after the revision has been observed stable for `REFRESH_DEBOUNCE_TICKS`
/// ticks (edit+revert write-mix pairs must not fan out builds for
/// intermediate states), a failed pre-build backs off per key for
/// `REFRESH_COOLDOWN`, and concurrent builds never exceed the cross-key
/// semaphore the request path already enforces.
pub fn spawn_refresher(state: &AppState) {
    let Some(pool) = state.db.clone() else { return };
    let cache = Arc::clone(&state.collection_cache);
    let min_cost_ms = state.prewarm_min_cost_ms;
    tune_allocator();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(REFRESH_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut debounce = RevisionDebounce::default();
        loop {
            tick.tick().await;
            // Heap hygiene: a big prune/eviction above arms the flag; the
            // trim runs here on the timer, never on a serving thread.
            if cache.take_trim() {
                trim_heap();
            }
            let active = cache.prewarm_keys(REFRESH_ACTIVE, min_cost_ms, PREWARM_GEN_BUDGET_MS);
            if active.is_empty() {
                continue;
            }
            let (rev, deck_rev) = match tick_revisions(&pool).await {
                Ok(pair) => pair,
                Err(_) => return, // runtime shutting down
            };
            let Some(rev) = rev else {
                debounce.reset();
                continue;
            };
            let observed = (rev, deck_rev.unwrap_or(DECK_MISSING));
            if !debounce.note(observed) {
                continue;
            }
            let mut retry_next_tick = false;
            for (key, p) in active {
                let rp = RevPair::for_shape(&p, Some(rev), deck_rev);
                if cache.is_current(&key, rp) || cache.on_cooldown(&key) {
                    continue;
                }
                retry_next_tick |= prewarm_shape(&cache, &pool, key, p, rp);
            }
            if !retry_next_tick {
                debounce.mark_built(observed);
            }
        }
    });
}

/// Debounce state of the revision poller: the fan-out fires only once a
/// revision has been observed stable for `REFRESH_DEBOUNCE_TICKS` ticks and
/// has not been built yet.
#[derive(Default)]
struct RevisionDebounce {
    last_observed: Option<(i64, i64)>,
    stable_ticks: u8,
    built_rev: Option<(i64, i64)>,
}

impl RevisionDebounce {
    /// True when `observed` is settled (stable long enough, not yet built).
    fn note(&mut self, observed: (i64, i64)) -> bool {
        if self.built_rev == Some(observed) {
            return false;
        }
        if self.last_observed == Some(observed) {
            self.stable_ticks = self.stable_ticks.saturating_add(1);
        } else {
            self.last_observed = Some(observed);
            self.stable_ticks = 1;
        }
        self.stable_ticks >= REFRESH_DEBOUNCE_TICKS
    }
    /// Forget the debounce after a tick with no collection counter at all.
    fn reset(&mut self) {
        self.last_observed = None;
        self.stable_ticks = 0;
    }
    fn mark_built(&mut self, observed: (i64, i64)) {
        self.built_rev = Some(observed);
    }
}

/// One revision read per tick (both counters on one connection), kept off
/// the runtime workers. `Err` = the runtime is shutting down.
async fn tick_revisions(pool: &Arc<DbPool>) -> Result<(Option<i64>, Option<i64>), tokio::task::JoinError> {
    let pool2 = Arc::clone(pool);
    let read = tokio::task::spawn_blocking(move || {
        pool2.get().ok().map(|c| {
            (
                crate::db::current_revision(&c).ok().flatten(),
                crate::db::current_deck_revision(&c).ok().flatten(),
            )
        })
    })
    .await?;
    Ok(read.unwrap_or((None, None)))
}

/// Fan out one pre-warm build for `key`, sharing the coalescing slot with
/// any concurrent request-path miss on the same (key, rev) pair (`slot_key`,
/// review 2026-11-13 H1). Returns true when a build for THIS revision is
/// already in flight (request path or an earlier tick) — it lands shortly
/// and the poller retries next tick; old-revision in-flights have their own
/// slot key and no longer mask this one (H1).
fn prewarm_shape(
    cache: &Arc<CollectionCache>,
    pool: &Arc<DbPool>,
    key: String,
    p: CollectionParams,
    rp: RevPair,
) -> bool {
    let skey = slot_key(&key, rp);
    if cache.inflight_contains(&skey) {
        return true;
    }
    let (slot, guard) = crate::flight::slot_guarded(cache, &skey);
    let cache2 = Arc::clone(cache);
    let pool3 = Arc::clone(pool);
    let key2 = key.clone();
    tokio::spawn(async move {
        let init_cache = Arc::clone(&cache2);
        let init_pool = Arc::clone(&pool3);
        let init_key = key2.clone();
        let init = move || async move {
            let _permit = init_cache.build_permit().await;
            let r = tokio::task::spawn_blocking(move || -> Result<Arc<CacheEntry>, String> {
                init_cache.build_and_store(&init_pool, &p, init_key, rp)
            })
            .await
            .map_err(|e| format!("collection refresh join: {e}"))?;
            Ok(r)
        };
        // Shared with any concurrent request-path miss on the same key:
        // whoever gets here first computes, everyone else awaits the same
        // OnceCell. (Type annotation pins the nested Result like the
        // request-path call in `handle`.)
        let res: Result<&Result<Arc<CacheEntry>, String>, String> = slot.get_or_try_init(init).await;
        let error = match res {
            Ok(Ok(_)) => None,
            Ok(Err(e)) => Some(e.clone()),
            Err(e) => Some(e),
        };
        if let Some(error) = error {
            tracing::warn!(error = %error, "collection refresher build failed");
            cache2.refresh_failed(&key2);
        }
        drop(guard);
    });
    false
}

pub(crate) fn gzip_bytes(raw: &[u8]) -> Bytes {
    Bytes::from(gzip_at(raw, 6))
}

fn gzip_at(raw: &[u8], level: u32) -> Vec<u8> {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;
    let mut enc = GzEncoder::new(Vec::new(), Compression::new(level));
    // INFALLIBLE: the writer is an in-memory Vec<u8>, writes cannot fail
    enc.write_all(raw).expect("vec write");
    // INFALLIBLE: GzEncoder over Vec<u8> cannot hit an IO error
    enc.finish().expect("gzip")
}

/// Multi-member gzip (the pigz technique): independently compressed
/// members concatenated. Any conformant gunzip (browsers, curl, undici)
/// transparently decompresses the concatenation, and the members compress
/// in parallel — 26 MB of full-collection JSON drops from ~310 ms to ~150 ms
/// on 4 cores while keeping the same deflate level (6) as Node's zlib default.
fn gzip_members(raw: &[u8], level: u32) -> Vec<u8> {
    const MEMBER: usize = 4 << 20; // 4 MB per member
    if raw.len() <= MEMBER {
        return gzip_at(raw, level);
    }
    let nthreads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(8);
    let chunks: Vec<&[u8]> = if raw.len() / nthreads >= MEMBER {
        raw.chunks(MEMBER).collect()
    } else {
        raw.chunks(raw.len().div_ceil(nthreads)).collect()
    };
    let members: Vec<Vec<u8>> = std::thread::scope(|s| {
        let handles: Vec<_> = chunks.iter().map(|c| s.spawn(move || gzip_at(c, level))).collect();
        handles.into_iter().map(|h| h.join().expect("gzip member thread")).collect()
    });
    let total: usize = members.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(total);
    for m in members {
        out.extend_from_slice(&m);
    }
    out
}


/// compression@1.x behaviour: gzip when Accept-Encoding offers it and the
/// body clears the 1 KB threshold.
pub(crate) fn wants_encoding(ae: Option<&str>, needle: &str, len: usize) -> bool {
    len >= 1024 && ae.is_some_and(|a| a.to_ascii_lowercase().contains(needle))
}

use crate::util::json_error;

// ---------------------------------------------------------------------------
// Handler
// ---------------------------------------------------------------------------

/// Revision probe: single indexed read; also the cache invalidator.
/// Alloc shapes (full, include_allocation=1) additionally probe the deck
/// counter on the SAME connection — their checked_out_qty comes from
/// decks/deck_cards, which bump deck_list_revision only (C1).
/// REVIEW M5: async checkout so the probe never parks the worker.
async fn probe_revisions(pool: &Arc<DbPool>, p: &CollectionParams) -> (Option<i64>, Option<i64>) {
    match pool.get_async().await {
        Ok(c) => (
            crate::db::current_revision(&c).ok().flatten(),
            p.needs_alloc()
                .then(|| crate::db::current_deck_revision(&c).ok().flatten())
                .flatten(),
        ),
        Err(_) => (None, None),
    }
}

/// Paginated non-alloc shapes carry the route's own revision ETag
/// (`utils/collectionEtag.js`); a match is answered 304 immediately. The
/// emitted headers are appended to `extra_headers` (consumed on 304).
fn route_revision_etag(
    p: &CollectionParams,
    rev: Option<i64>,
    user_id: i64,
    uri: &axum::http::Uri,
    raw_query: &Option<String>,
    inm: Option<&str>,
    extra_headers: &mut Vec<(header::HeaderName, HeaderValue)>,
) -> Option<Response> {
    if !p.paginated || p.alloc {
        return None;
    }
    let rev = rev?;
    let qh_input = match raw_query {
        Some(qs) => qs.clone(),
        None => uri.path().to_string(),
    };
    let tag = collection_etag(rev, user_id, &qh_input);
    // INFALLIBLE: tags are ASCII (`W/"col-..."` over base36/base64url only)
    extra_headers.push((header::ETAG, HeaderValue::from_str(&tag).expect("ascii etag")));
    // INFALLIBLE: static ASCII literal
    extra_headers.push((header::CACHE_CONTROL, HeaderValue::from_str("private, no-cache").expect("ascii literal")));
    if !etag_matches(inm, &tag) {
        return None;
    }
    let mut b = Response::builder().status(StatusCode::NOT_MODIFIED);
    for (k, v) in extra_headers.drain(..) {
        b = b.header(k, v);
    }
    // INFALLIBLE: empty body with static headers
    b.body(Body::empty()).ok()
}

/// Untagged paths still get Express's default body ETag, so a conditional
/// GET replays as a 304 from cache instead of resending (for the full
/// collection, ~27 MB). Node's `res.json()` does the same, minus the cost.
/// The tag is appended to `extra_headers` (consumed on 304).
fn body_etag_304(
    entry: &CacheEntry,
    inm: Option<&str>,
    extra_headers: &mut Vec<(header::HeaderName, HeaderValue)>,
) -> Option<Response> {
    let tag = entry.etag.clone();
    // INFALLIBLE: stored tags are ASCII (body_etag output)
    extra_headers.push((header::ETAG, HeaderValue::from_str(&tag).expect("ascii etag")));
    if !etag_matches(inm, &tag) {
        return None;
    }
    // INFALLIBLE: empty body with an ASCII static tag
    Response::builder()
        .status(StatusCode::NOT_MODIFIED)
        .header(header::ETAG, HeaderValue::from_str(&tag).expect("ascii etag"))
        .body(Body::empty())
        .ok()
}

/// Coalesced regeneration (stats.rs pattern): every concurrent miss on this
/// key awaits ONE build through a shared OnceCell slot, gated by the
/// cross-key build semaphore. Returns the entry, or the build error for the
/// route's 500.
async fn build_shared_entry(
    cache: &Arc<CollectionCache>,
    pool: &Arc<DbPool>,
    key: &str,
    p: &CollectionParams,
    rp: RevPair,
) -> Result<Arc<CacheEntry>, String> {
    let skey = slot_key(key, rp);
    let (slot, slot_guard) = crate::flight::slot_guarded(cache, &skey);
    let init_cache = Arc::clone(cache);
    let init_pool = Arc::clone(pool);
    let init_key = key.to_string();
    let init_p = p.clone();
    let res: Result<&Result<Arc<CacheEntry>, String>, String> = slot
        .get_or_try_init(move || async move {
            let _permit = init_cache.build_permit().await;
            let r = tokio::task::spawn_blocking(move || -> Result<Arc<CacheEntry>, String> {
                init_cache.build_and_store(&init_pool, &init_p, init_key, rp)
            })
            .await
            .map_err(|e| format!("collection build task panicked: {e}"))?;
            Ok(r)
        })
        .await;
    drop(slot_guard);
    // get_or_try_init nests: outer Err carries a clone of the init error,
    // outer Ok wraps the stored Result<Arc<CacheEntry>, String>.
    match res {
        Ok(Ok(e)) => Ok(Arc::clone(e)),
        Ok(Err(e)) => Err(e.clone()),
        Err(e) => Err(e),
    }
}

/// Body + encoding negotiation (compression@1.x behaviour): gzip when
/// `Accept-Encoding` offers it and the body clears the threshold, raw
/// otherwise; a gzip failure falls back to raw. `None` = even the raw body
/// failed (route 500).
async fn serve_body(st: &AppState, entry: &CacheEntry, ae: Option<&str>) -> Option<(Bytes, Option<&'static str>)> {
    let gz_attempted = wants_encoding(ae, "gzip", entry.raw_len);
    if gz_attempted {
        // Compressed on first demand (small shapes), then shared by every
        // later hit; large shapes already hold the stored gz copy (M4).
        // Members compress in parallel (see gzip_members).
        match entry.gz_body().await {
            Ok(gz) => {
                st.collection_cache.account_encoded();
                return Some((gz, Some("gzip")));
            }
            Err(e) => tracing::error!(error = %e, "collection gzip failed; serving raw"),
        }
    }
    match entry.raw_body().await {
        Ok(raw) => Some((raw, None)),
        Err(e) => {
            if gz_attempted {
                tracing::error!(error = %e, "collection raw fallback failed");
            } else {
                tracing::error!(error = %e, "collection identity inflate failed");
            }
            None
        }
    }
}

pub async fn handle(method: Method, State(st): State<AppState>, req: Request) -> Response {
    // The port only owns GET; POST/PUT/DELETE keep their Node home.
    if method != Method::GET {
        return crate::proxy(State(st.clone()), req).await;
    }
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st.clone()), req).await;
    };
    let headers = req.headers();
    let uri = req.uri().clone();

    // authenticate (REVIEW M5: async checkout — idle pop on the worker,
    // blocking-pool hop when none is idle; never pins the worker).
    let token = auth::bearer_token(headers).map(|s| s.to_string());
    let user = match auth::authenticate_async(&pool, token.as_deref(), true).await {
        Ok(u) => u,
        Err(res) => return res,
    };

    let raw_query = uri.query().map(|s| s.to_string());
    let p = parse_params(user.id, raw_query.as_deref());
    let inm = headers.get("if-none-match").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
    let ae = headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).map(|s| s.to_string());

    let (rev, deck_rev) = probe_revisions(&pool, &p).await;

    let mut extra_headers: Vec<(header::HeaderName, HeaderValue)> = Vec::new();
    // True when the route's own revision tag was emitted; Express's default
    // body tag must not shadow it (Node sets ETag once, route-first).
    let route_tagged = p.paginated && !p.alloc && rev.is_some();
    if let Some(not_mod) = route_revision_etag(&p, rev, user.id, &uri, &raw_query, inm.as_deref(), &mut extra_headers) {
        return not_mod;
    }

    let key = p.cache_key();
    // Refresher candidate bookkeeping (see `spawn_refresher`).
    st.collection_cache.touch(&p);
    let rp = RevPair::for_shape(&p, rev, deck_rev);
    let entry: Arc<CacheEntry> = match st.collection_cache.get(&key, rp) {
        Some(e) => e,
        None => match build_shared_entry(&st.collection_cache, &pool, &key, &p, rp).await {
            Ok(e) => e,
            Err(e) => {
                tracing::error!(error = %e, "collection build failed");
                return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to fetch collection");
            }
        },
    };

    if !route_tagged {
        if let Some(not_mod) = body_etag_304(&entry, inm.as_deref(), &mut extra_headers) {
            return not_mod;
        }
    }

    let Some((body, encoding)) = serve_body(&st, &entry, ae.as_deref()).await else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to fetch collection");
    };

    let mut b = Response::builder().status(StatusCode::OK).header(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    if let Some(enc) = encoding {
        b = b.header(header::CONTENT_ENCODING, HeaderValue::from_static(enc))
            .header(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    for (k, v) in extra_headers {
        b = b.header(k, v);
    }
    if p.paginated && !p.count_zero {
        if let Some(total) = entry.total {
            b = b
                // INFALLIBLE: decimal digits are a valid header value
                .header("x-total-count", HeaderValue::from_str(&total.to_string()).expect("decimal total"))
                .header("access-control-expose-headers", HeaderValue::from_static("X-Total-Count"));
        }
    }
    // INFALLIBLE: Body::from(Vec<u8>/Bytes) never fails to build
    b.body(Body::from(body)).expect("infallible response body")
}

#[cfg(test)]
mod perf_probe {
    //! Ignored stage-timing probe for the full (unpaginated) collection build
    //! against the real DB copy: `SCRYBOX_DB_PATH=... cargo test --lib --
    //! --ignored --nocapture perf_probe`. Not part of `cargo test` default run.
    use super::*;
    use std::time::Instant;

    #[test]
    #[ignore = "perf probe: needs SCRYBOX_DB_PATH pointing at the prod DB copy"]
    fn full_build_stage_timings() {
        let Ok(path) = std::env::var("SCRYBOX_DB_PATH") else {
            eprintln!("skip: SCRYBOX_DB_PATH unset");
            return;
        };
        let pool = DbPool::open(&path, 4).expect("open pool");
        let user_id = std::env::var("SCRYBOX_PROBE_USER").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
        let p = CollectionParams {
            user_id,
            is_trade: None,
            card_id: None,
            paginated: false,
            limit: 100,
            offset: 0,
            alloc: false,
            count_zero: false,
            qs: String::new(),
        };
        for round in 0..3 {
            let t0 = Instant::now();
            let (vals, _total) = build_values(&pool, &p).unwrap();
            let t1 = Instant::now();
            let body = serde_json::to_vec(&vals).unwrap();
            let t2 = Instant::now();
            let _etag = body_etag(&body);
            let t3 = Instant::now();
            let gz6 = gzip_at(&body, 6);
            let t4 = Instant::now();
            let gz3 = gzip_at(&body, 3);
            let t5 = Instant::now();
            let gz1 = gzip_at(&body, 1);
            let t6 = Instant::now();
            let par = {
                let pool = Arc::new(DbPool::open(&path, 4).unwrap());
                let (b, _t) = build_body_parallel(&pool, &p).unwrap();
                assert_eq!(b, body, "parallel build must be byte-identical");
                b.len()
            };
            let t7 = Instant::now();
            println!(
                "round {round}: rows={} raw={}MB | values={:?} to_vec={:?} etag={:?} gz6={:?}({}MB) gz3={:?}({}MB) gz1={:?}({}MB) total={:?} | parallel_build={:?}",
                vals.len(),
                body.len() / 1_048_576,
                t1 - t0,
                t2 - t1,
                t3 - t2,
                t4 - t3,
                gz6.len() / 1_048_576,
                t5 - t4,
                gz3.len() / 1_048_576,
                t6 - t5,
                gz1.len() / 1_048_576,
                t6 - t0,
                t7 - t6,
            );
            let _ = par;
        }
    }

    #[test]
    #[ignore = "perf probe: needs SCRYBOX_DB_PATH pointing at the prod DB copy"]
    fn full_build_substage_timings() {
        let Ok(path) = std::env::var("SCRYBOX_DB_PATH") else { eprintln!("skip"); return };
        let pool = DbPool::open(&path, 8).expect("open pool");
        let user_id = std::env::var("SCRYBOX_PROBE_USER").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
        let p = CollectionParams { user_id, is_trade: None, card_id: None, paginated: false,
            limit: 100, offset: 0, alloc: false, count_zero: false, qs: String::new() };
        for round in 0..3 {
            let t0 = Instant::now();
            let (filter_sql, params) = filter_clause(&p);
            let conn = pool.get().unwrap();
            let mut sql = format!("{SELECT_BODY}\n      {filter_sql}\n      ORDER BY c.added_at DESC, c.id DESC");
            if p.paginated { sql.push_str("\n      LIMIT ? OFFSET ?"); }
            let mut stmt = conn.prepare_cached(&sql).unwrap();
            let mut raw_rows: Vec<Vec<Value>> = Vec::new();
            {
                let mut rows = stmt.query(rusqlite::params_from_iter(params.iter())).unwrap();
                while let Some(row) = rows.next().unwrap() {
                    let mut raw = Vec::with_capacity(ALL_COLS.len());
                    for i in 0..ALL_COLS.len() { raw.push(sqlite_value(row, i).unwrap()); }
                    raw_rows.push(raw);
                }
            }
            drop(stmt);
            let t1 = Instant::now();
            let _alloc = checked_out_allocation(&conn, p.user_id).unwrap();
            let t2 = Instant::now();
            // shape sequentially (copy of build_values loop)
            let idx = |name: &str| ALL_COLS.iter().position(|c| *c == name).unwrap();
            let shape_row = |raw: &Vec<Value>| -> Value {
                let is_proxy = &raw[idx("is_proxy")];
                let printing = &raw[idx("printing")];
                let rarity_raw = &raw[idx("rarity")];
                let mut obj = Map::with_capacity(ALL_COLS.len() + 2);
                for (i, name) in ALL_COLS.iter().enumerate() {
                    let v = match *name {
                        "is_proxy" => Value::from(if truthy(is_proxy) { 1 } else { 0 }),
                        "rarity" => if truthy(is_proxy) { Value::String("Proxy".into()) } else { rarity_raw.clone() },
                        "subtypes" | "types" | "color_identity" => parse_array_col(&raw[i]).unwrap(),
                        "price_trend" => resolve_card_price(is_proxy, printing, &raw[idx("price_trend")], &raw[idx("price_normal")], &raw[idx("price_holofoil")]),
                        _ => raw[i].clone(),
                    };
                    obj.insert((*name).to_string(), v);
                }
                obj.insert("base_rarity".to_string(), rarity_raw.clone());
                Value::Object(obj)
            };
            let vals: Vec<Value> = raw_rows.iter().map(shape_row).collect();
            let t3 = Instant::now();
            // parallel shape+serialize via thread::scope chunks
            let nthreads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(4);
            let chunk = raw_rows.len().div_ceil(nthreads);
            let parts: Vec<Vec<u8>> = std::thread::scope(|s| {
                let handles: Vec<_> = raw_rows.chunks(chunk).map(|chunk_rows| {
                    s.spawn(move || chunk_rows.iter().map(shape_row).map(|v| serde_json::to_vec(&v).unwrap()).collect::<Vec<_>>())
                }).collect();
                handles.into_iter().map(|h| h.join().unwrap()).flatten().collect()
            });
            let t4 = Instant::now();
            let mut par_body = Vec::new();
            par_body.push(b'[');
            for (i, part) in parts.iter().enumerate() {
                if i > 0 { par_body.push(b','); }
                par_body.extend_from_slice(part);
            }
            par_body.push(b']');
            let par_bytes = par_body;
            let seq_body = serde_json::to_vec(&vals).unwrap();
            let t5 = Instant::now();
            // parallel gzip members over seq_body
            let gz_par = {
                let chunk = seq_body.len().div_ceil(nthreads);
                let members: Vec<Vec<u8>> = std::thread::scope(|s| {
                    let handles: Vec<_> = seq_body.chunks(chunk).map(|c| s.spawn(move || gzip_at(c, 6))).collect();
                    handles.into_iter().map(|h| h.join().unwrap()).collect()
                });
                members.concat()
            };
            let t6 = Instant::now();
            assert_eq!(seq_body, par_bytes, "parallel body must be byte-identical");
            println!(
                "round {round}: raw_rows={:?} alloc={:?} shape_seq={:?} par_shape_tovec={:?} stitch_ser={:?} gzmulti={:?} (gz {}MB -> {}MB)",
                t1 - t0, t2 - t1, t3 - t2, t4 - t3, t5 - t4, t6 - t5,
                seq_body.len() / 1_048_576, gz_par.len() / 1_048_576,
            );
        }
    }
}

#[cfg(test)]
mod prewarm_gate {
    //! Iter-15 cost gate + per-generation budget for the refresher fan-out
    //! (unbudgeted fan-out of cheap shapes starved the request path).
    use super::*;

    fn params(offset: i64) -> CollectionParams {
        CollectionParams {
            user_id: 1,
            is_trade: None,
            card_id: None,
            paginated: true,
            limit: 100,
            offset,
            alloc: false,
            count_zero: false,
            qs: String::new(),
        }
    }

    fn seed(cache: &CollectionCache, p: &CollectionParams, cost_ms: u64) {
        cache.touch(p);
        let _ = cache.put(p.cache_key(), 1, b"{}".to_vec(), StoreMeta { total: None, cost: Duration::from_millis(cost_ms) });
    }

    #[test]
    fn cheap_and_never_built_shapes_never_fan_out() {
        let cache = CollectionCache::new();
        seed(&cache, &params(0), 2); // below the 40 ms gate
        cache.touch(&params(100)); // touched but never built
        let keys = cache.prewarm_keys(REFRESH_ACTIVE, PREWARM_MIN_COST_MS_DEFAULT, PREWARM_GEN_BUDGET_MS);
        assert!(keys.is_empty(), "cheap or never-built shapes must not fan out: {keys:?}");
    }

    #[test]
    fn expensive_shapes_fan_out_mru_first_until_budget_exhausts() {
        let cache = CollectionCache::new();
        // 2000 ms budget vs three 900 ms shapes: the third must not fit.
        seed(&cache, &params(0), 900);
        seed(&cache, &params(100), 900);
        seed(&cache, &params(200), 900);
        seed(&cache, &params(300), 5); // cheapest but freshest: must be skipped
        let keys = cache.prewarm_keys(REFRESH_ACTIVE, PREWARM_MIN_COST_MS_DEFAULT, PREWARM_GEN_BUDGET_MS);
        assert_eq!(keys.len(), 2, "budget must cut the third 900 ms shape: {keys:?}");
        assert_eq!(keys[0].1.offset, 200, "fan-out must be MRU-first");
        assert_eq!(keys[1].1.offset, 100);
    }
}

#[cfg(test)]
mod chunk_arena {
    //! Iter-18 chunk arena: pooled serialize buffers for `build_body_parallel`.

    use super::*;

    #[test]
    fn pooled_buffers_are_reused_empty_and_capped() {
        // The arena relies on `to_writer(&mut Vec<u8>)` producing the exact
        // bytes `to_vec` produces (the sequential oracle uses `to_vec`).
        let vs = vec![
            serde_json::json!(1.5),
            serde_json::json!(-0.125),
            serde_json::json!(1234.5678),
            serde_json::json!({"a": [1, null, true], "b": 0.0, "c": -0.0}),
            serde_json::json!("Ünïcode & \"quoted\" <c> — 東京"),
        ];
        for v in &vs {
            let mut buf = Vec::new();
            serde_json::to_writer(&mut buf, v).unwrap();
            assert_eq!(buf, serde_json::to_vec(v).unwrap(), "to_writer bytes must match to_vec");
        }
        // Returned buffers come back cleared with capacity intact (reuse),
        // best-fit preferring the smallest sufficient buffer.
        let big = take_chunk(1 << 20);
        let cap = big.capacity();
        let mut big = big;
        big.extend_from_slice(b"dirt-dirt-dirt");
        give_chunk(big);
        let reused = take_chunk(1024);
        assert!(reused.is_empty(), "returned buffers arrive cleared");
        assert!(reused.capacity() >= cap, "best-fit must hand back the pooled capacity");
        give_chunk(reused);
        // Retention stops at the buffer cap; extras drop to the allocator.
        for _ in 0..(CHUNK_POOL_MAX_BUFFERS + 4) {
            give_chunk(Vec::with_capacity(64));
        }
        assert!(
            chunk_pool_len() <= CHUNK_POOL_MAX_BUFFERS,
            "pool must stop at the buffer cap: {} > {}",
            chunk_pool_len(),
            CHUNK_POOL_MAX_BUFFERS
        );
    }
}

#[cfg(test)]
mod stream_build {
    //! Memory queue item 3 (BRIEF, owner ruling 2026-11-14): the streaming
    //! stitcher feeds the group buffers straight into the incremental SHA1
    //! (Express body ETag) and the rolling 4 `MiB-member` gzip encoder — the
    //! whole raw body, the member copies and the gz concat never exist.

    use super::*;
    use std::io::Write;

    fn one_shot_gzip(raw: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
        e.write_all(raw).unwrap();
        e.finish().unwrap()
    }

    fn groups_of(chunks: &[&[u8]]) -> Vec<Vec<u8>> {
        chunks.iter().map(|c| c.to_vec()).collect()
    }

    #[test]
    fn stitch_produces_oracle_bytes_etag_and_gz() {
        // Groups hold `row,row,...`; the stitcher adds [ ] and the commas
        // between non-empty groups (empty groups are skipped entirely).
        let groups = groups_of(&[br#"{"a":1}"#, b"", br#"{"b":2},{"c":3}"#]);
        let oracle = br#"[{"a":1},{"b":2},{"c":3}]"#;
        let s = stream_feed(groups, 1, Some(3));
        match s {
            StreamedBody::Encoded { gz, etag, raw_len, members, total } => {
                assert_eq!(raw_len, oracle.len());
                assert_eq!(total, Some(3));
                assert_eq!(members, 1);
                assert_eq!(gunzip_bytes(&gz).unwrap(), oracle, "streamed gz must inflate to the oracle bytes");
                assert_eq!(etag, body_etag(oracle), "streamed etag must equal body_etag(oracle)");
            }
            StreamedBody::Small { .. } => panic!("threshold 1 must yield the encoded arm"),
        }
    }

    #[test]
    fn threshold_edge_selects_small_vs_encoded_exactly() {
        // raw = "[ab,cd]" → 7 bytes.
        let mk = || groups_of(&[b"ab", b"cd"]);
        match stream_feed(mk(), 7, None) {
            StreamedBody::Encoded { raw_len, .. } => assert_eq!(raw_len, 7, "raw_len == threshold ⇒ encoded (matches put's >=)"),
            StreamedBody::Small { .. } => panic!("raw_len == threshold must take the encoded arm"),
        }
        match stream_feed(mk(), 8, None) {
            StreamedBody::Small { raw, total } => {
                assert_eq!(raw, b"[ab,cd]");
                assert_eq!(total, None);
            }
            StreamedBody::Encoded { .. } => panic!("raw_len < threshold must keep raw"),
        }
    }

    #[test]
    fn single_member_is_byte_identical_to_one_shot_gzip() {
        // Same flate2 write encoder + level ⇒ identical bytes whether the
        // member is fed slice-by-slice (stream) or in one write (gzip_at).
        let chunks: Vec<String> = (0..500).map(|i| format!("{{\"n\":{i},\"s\":\"{:0>40}\"}}", i * 7)).collect();
        let joined: Vec<&[u8]> = chunks.iter().map(|c| c.as_bytes()).collect();
        let oracle_str = format!("[{}]", chunks.join(","));
        let oracle = oracle_str.as_bytes();
        match stream_feed(groups_of(&joined), 1, None) {
            StreamedBody::Encoded { gz, .. } => assert_eq!(gz, one_shot_gzip(oracle), "single member must be byte-identical to one-shot gzip_at"),
            StreamedBody::Small { .. } => panic!(),
        }
    }

    #[test]
    fn members_split_at_4mib_boundaries_with_no_trailing_empty() {
        const M: usize = 4 << 20;
        // raw = "[" + a*(M-2) + "]" → exactly 4 MiB ⇒ ONE member (no trailing
        // empty member after an exact boundary, matching raw.chunks(MEMBER)).
        match stream_feed(groups_of(&[vec![b'a'; M - 2].as_slice()]), 1, None) {
            StreamedBody::Encoded { gz, members, raw_len, .. } => {
                assert_eq!(raw_len, M);
                assert_eq!(members, 1, "exact member multiple must not emit a trailing empty member");
                assert_eq!(gunzip_bytes(&gz).unwrap().len(), M);
            }
            StreamedBody::Small { .. } => panic!(),
        }
        // Two groups straddling the boundary: raw = 2M + 7 bytes ⇒ 3 members.
        let big = vec![b'a'; M - 1];
        let bigger = vec![b'b'; M + 5];
        let mut oracle = Vec::new();
        oracle.push(b'[');
        oracle.extend_from_slice(&big);
        oracle.push(b',');
        oracle.extend_from_slice(&bigger);
        oracle.push(b']');
        match stream_feed(vec![big, bigger], 1, None) {
            StreamedBody::Encoded { gz, members, raw_len, .. } => {
                assert_eq!(raw_len, oracle.len());
                assert_eq!(members, oracle.len().div_ceil(M), "members must split at exact 4 MiB raw boundaries");
                assert_eq!(gunzip_bytes(&gz).unwrap(), oracle, "multi-member concat must inflate to the exact raw bytes");
            }
            StreamedBody::Small { .. } => panic!(),
        }
    }

    #[test]
    fn empty_and_single_group_shapes() {
        match stream_feed(Vec::new(), 1, None) {
            StreamedBody::Encoded { gz, etag, raw_len, members, .. } => {
                assert_eq!(raw_len, 2);
                assert_eq!(members, 1);
                assert_eq!(gunzip_bytes(&gz).unwrap(), b"[]");
                assert_eq!(etag, body_etag(b"[]"));
            }
            StreamedBody::Small { .. } => panic!(),
        }
        // Empty groups with a generous threshold buffer the raw body (the
        // classic raw + lazy-gz storage shape).
        match stream_feed(vec![Vec::new()], 1 << 30, None) {
            StreamedBody::Small { raw, .. } => assert_eq!(raw, b"[]"),
            StreamedBody::Encoded { .. } => panic!(),
        }
    }

    #[tokio::test]
    async fn put_encoded_stores_gz_only_entry_with_identity_inflate() {
        let cache = CollectionCache::new();
        let unit = br#"{"card_id":"00000000-0000-0000-0000-000000000000","qty":1},"#;
        let mut raw = Vec::from(&b"["[..]);
        while raw.len() < 100_000 {
            raw.extend_from_slice(unit);
        }
        raw.pop(); // drop the trailing comma for valid JSON
        raw.push(b']');
        let gz = one_shot_gzip(&raw);
        let etag = body_etag(&raw);
        let e = cache.put_encoded(
            "k1".to_string(),
            5i64,
            EncodedBody { gz: gz.clone(), etag: etag.clone(), raw_len: raw.len() },
            StoreMeta { total: Some(9), cost: Duration::from_millis(10) },
        );
        assert!(e.raw.is_none(), "streamed large entry must not keep raw");
        assert_eq!(e.raw_len, raw.len());
        assert_eq!(e.etag, etag);
        assert_eq!(e.bytes(), gz.len() as u64, "budget counts only the stored encoding");
        assert_eq!(gunzip_bytes(&gz).unwrap(), raw);
        // Identity client path inflates deterministically to the raw bytes.
        assert_eq!(&e.raw_body().await.unwrap()[..], &raw[..]);
        assert_eq!(cache.computes(), 1, "put_encoded counts as one computed body");
        // LRU budget accounting sees the gz bytes: budget for exactly one
        // entry ⇒ the second evicts the first.
        cache.max_bytes.store(gz.len() as u64 + 64, Ordering::Relaxed);
        let _e2 = cache.put_encoded(
            "k2".to_string(),
            5i64,
            EncodedBody { gz: gz.clone(), etag: etag.clone(), raw_len: raw.len() },
            StoreMeta { total: None, cost: Duration::from_millis(10) },
        );
        let inner = cache.inner.guard();
        assert!(!inner.entries.contains_key("k1"), "gz bytes must count toward eviction");
        assert!(inner.entries.contains_key("k2"));
    }

    #[test]
    fn owner_bounds_guards() {
        // BRIEF memory queue item 3 (owner ruling 2026-11-14): one full
        // build at a time; the arena holds at most one full-build set.
        assert_eq!(CollectionCache::new().builds.available_permits(), 1, "one concurrent full build");
        assert!(CHUNK_POOL_MAX_BYTES <= 32 << 20, "chunk pool must stay ≤ one full set (32 MiB), got {}", CHUNK_POOL_MAX_BYTES);
        assert!(CHUNK_POOL_MAX_BUFFERS <= 4, "chunk pool must hold ≤ one 4-worker build set, got {}", CHUNK_POOL_MAX_BUFFERS);
        assert!(CHUNK_KEEP_MAX_CAP <= 32 << 20);
    }
}

#[cfg(test)]
mod store_budget {
    //! Iter-16 store RSS hygiene: superseded-generation bodies are dropped
    //! on the next put, stored bytes are held under a byte budget by
    //! least-recently-served eviction, and a big drop arms the deferred
    //! `malloc_trim` for the refresher tick.

    use super::*;

    fn params(offset: i64) -> CollectionParams {
        CollectionParams {
            user_id: 1,
            is_trade: None,
            card_id: None,
            paginated: true,
            limit: 100,
            offset,
            alloc: false,
            count_zero: false,
            qs: String::new(),
        }
    }

    #[test]
    fn default_budget_is_64_mib_and_env_tunable() {
        // Memory queue item 7 (MEMORY.md #10): the 256 MiB default was a
        // runaway stop, not a target — Gate D attribution never used more
        // than a fraction of it while it doubled the worst-case retained
        // store. Pin the lowered value so a silent re-raise is a test
        // failure, not a slow ratchet.
        assert_eq!(STORE_MAX_BYTES_DEFAULT, 64 << 20);
        std::env::set_var("SCRYBOX_COLLECTION_CACHE_MAX_MB", "5");
        assert_eq!(store_max_bytes(), 5 << 20);
        std::env::set_var("SCRYBOX_COLLECTION_CACHE_MAX_MB", "garbage");
        assert_eq!(store_max_bytes(), STORE_MAX_BYTES_DEFAULT);
        std::env::remove_var("SCRYBOX_COLLECTION_CACHE_MAX_MB");
    }

    #[test]
    fn superseded_generation_bodies_are_dropped() {
        let cache = CollectionCache::new();
        // Two bodies from generation 1.
        cache.put(params(0).cache_key(), 1, vec![1u8; 1000], StoreMeta { total: None, cost: Duration::from_millis(50) });
        cache.put(params(100).cache_key(), 1, vec![2u8; 1000], StoreMeta { total: None, cost: Duration::from_millis(50) });
        assert_eq!(cache.inner.guard().entries.len(), 2);
        // A generation-2 body lands: the generation-1 bodies are dead weight
        // (get filters by exact rev) and must be dropped, not just shadowed.
        cache.put(params(200).cache_key(), 2, vec![3u8; 32], StoreMeta { total: None, cost: Duration::from_millis(50) });
        let inner = cache.inner.guard();
        assert_eq!(inner.entries.len(), 1, "superseded-generation bodies must be dropped");
        assert_eq!(inner.entries.values().next().unwrap().rev, 2);
    }

    #[test]
    fn late_stale_put_does_not_resurrect_old_generation() {
        let cache = CollectionCache::new();
        cache.put(params(0).cache_key(), 2, vec![1u8; 64], StoreMeta { total: None, cost: Duration::from_millis(50) });
        // A slow generation-1 build lands after generation 2 settled: its
        // body is served to its own requester (returned Arc) but never
        // stored.
        let stale =
            cache.put(params(100).cache_key(), 1, vec![2u8; 1000], StoreMeta { total: None, cost: Duration::from_millis(50) });
        assert_eq!(stale.rev, 1, "the caller still gets its own body");
        let inner = cache.inner.guard();
        assert_eq!(inner.entries.len(), 1);
        assert_eq!(inner.entries.values().next().unwrap().rev, 2);
    }

    #[test]
    fn byte_budget_evicts_least_recently_served_first() {
        let cache = CollectionCache::new();
        // Budget fits exactly three 1000-byte bodies; the fourth forces one
        // eviction and the LRU clock picks the victim.
        cache.max_bytes.store(3000, Ordering::Relaxed);
        let body = vec![9u8; 1000];
        cache.put(params(0).cache_key(), 1, body.clone(), StoreMeta { total: None, cost: Duration::from_millis(50) });
        cache.put(params(100).cache_key(), 1, body.clone(), StoreMeta { total: None, cost: Duration::from_millis(50) });
        cache.put(params(200).cache_key(), 1, body.clone(), StoreMeta { total: None, cost: Duration::from_millis(50) });
        // Serving refreshes the LRU clock, so offset-0 must survive eviction
        // even though it was inserted first.
        assert!(cache.get(&params(0).cache_key(), 1).is_some());
        cache.put(params(300).cache_key(), 1, body, StoreMeta { total: None, cost: Duration::from_millis(50) });
        let inner = cache.inner.guard();
        let stored: usize = inner
            .entries
            .values()
            .map(|e| e.raw.as_ref().map_or(0, |b| b.len()))
            .sum();
        assert!(stored <= 3000, "stored bytes must fit the budget: {stored}");
        assert!(inner.entries.contains_key(&params(0).cache_key()), "recently served survives");
        assert!(inner.entries.contains_key(&params(300).cache_key()), "the new entry survives");
        assert!(
            !inner.entries.contains_key(&params(100).cache_key()),
            "oldest serve (unrefreshed) is the victim"
        );
    }

    #[test]
    fn big_evictions_arm_the_deferred_heap_trim() {
        let cache = CollectionCache::new();
        cache.max_bytes.store(2500, Ordering::Relaxed);
        cache.trim_dirty_bytes.store(1000, Ordering::Relaxed);
        let body = vec![7u8; 1000];
        cache.put(params(0).cache_key(), 1, body.clone(), StoreMeta { total: None, cost: Duration::from_millis(50) });
        cache.put(params(100).cache_key(), 1, body.clone(), StoreMeta { total: None, cost: Duration::from_millis(50) });
        assert!(!cache.take_trim(), "no big drop yet");
        // Third body forces one eviction (>= trim_dirty_bytes freed).
        cache.put(params(200).cache_key(), 1, body, StoreMeta { total: None, cost: Duration::from_millis(50) });
        assert!(cache.take_trim(), "evicting >= trim_dirty_bytes must arm the trim");
        assert!(!cache.take_trim(), "take_trim swaps the flag off");
    }

    #[test]
    fn count_cap_evicts_lru_instead_of_wiping_hot_entries() {
        // Review cj L5: crossing the 64-shape cap must NOT wipe the whole
        // map (that flushed hot entries and set rebuild stampedes); it must
        // evict least-recently-served shapes down to the cap.
        let cache = CollectionCache::new();
        let body = vec![5u8; 1000];
        for i in 0..64 {
            cache.put(params(i * 100).cache_key(), 1, body.clone(), StoreMeta { total: None, cost: Duration::from_millis(50) });
        }
        // Serve the FIRST shape so its LRU clock is fresher than every other
        // stored shape. (Under the old unconditional clear() this get is the
        // green half only; the breach below wipes everything.)
        assert!(cache.get(&params(0).cache_key(), 1).is_some(), "at-cap shapes all survive");
        for i in 64..71 {
            cache.put(params(i * 100).cache_key(), 1, body.clone(), StoreMeta { total: None, cost: Duration::from_millis(50) });
        }
        let inner = cache.inner.guard();
        assert!(inner.entries.contains_key(&params(0).cache_key()), "recently served survives the cap");
        assert!(inner.entries.contains_key(&params(7000).cache_key()), "the new entry survives");
        assert!(inner.entries.len() <= 64, "count cap holds: {}", inner.entries.len());
        assert!(
            !inner.entries.contains_key(&params(100).cache_key()),
            "oldest serve (unrefreshed) is the victim"
        );
    }

    #[test]
    fn lazily_built_gz_copy_counts_toward_budget() {
        let cache = CollectionCache::new();
        cache.max_bytes.store(2500, Ordering::Relaxed);
        let a = cache.put(params(0).cache_key(), 1, vec![1u8; 1000], StoreMeta { total: None, cost: Duration::from_millis(50) });
        cache.put(params(100).cache_key(), 1, vec![2u8; 1000], StoreMeta { total: None, cost: Duration::from_millis(50) });
        // gz for offset-0 lands after put (as in the serve path): 2000 + 800 > 2500.
        a.gz.set(Bytes::from(vec![0u8; 800])).unwrap();
        cache.account_encoded();
        let inner = cache.inner.guard();
        let stored: u64 = inner.entries.values().map(|e| e.bytes()).sum();
        assert!(stored <= 2500, "raw+gz must fit the budget: {stored}");
    }

    #[test]
    fn single_oversized_entry_is_never_self_evicted() {
        let cache = CollectionCache::new();
        cache.max_bytes.store(500, Ordering::Relaxed);
        cache.put(params(0).cache_key(), 1, vec![3u8; 4000], StoreMeta { total: None, cost: Duration::from_millis(50) });
        let inner = cache.inner.guard();
        assert!(
            inner.entries.contains_key(&params(0).cache_key()),
            "the only entry survives even over budget (hot full shape)"
        );
    }

    // --- review 2026-11-13 C1: deck counter keys allocation shapes only -----

    #[test]
    fn rev_pair_keys_deck_counter_only_for_alloc_shapes() {
        // Alloc shape: EITHER counter moving changes the validity key.
        let a = CollectionParams { alloc: true, ..params(0) };
        assert_ne!(
            RevPair::for_shape(&a, Some(1), Some(1)),
            RevPair::for_shape(&a, Some(1), Some(2)),
            "deck edit must invalidate allocation shapes (C1)"
        );
        assert_ne!(
            RevPair::for_shape(&a, Some(1), Some(1)),
            RevPair::for_shape(&a, Some(2), Some(1)),
        );
        // Missing deck counter is distinct from every real revision.
        assert_ne!(
            RevPair::for_shape(&a, Some(1), None),
            RevPair::for_shape(&a, Some(1), Some(0)),
        );
        // Plain paginated shape: deck counter ignored entirely.
        let page = params(0); // paginated=true, alloc=false
        assert_eq!(
            RevPair::for_shape(&page, Some(1), Some(1)),
            RevPair::for_shape(&page, Some(1), Some(999)),
            "deck edits must not invalidate plain pages"
        );
        // Full (unpaginated) shape needs alloc keying even without the flag.
        let full = CollectionParams { paginated: false, ..params(0) };
        assert_ne!(
            RevPair::for_shape(&full, Some(1), Some(1)),
            RevPair::for_shape(&full, Some(1), Some(2)),
        );
    }

    #[test]
    fn deck_revision_bump_misses_alloc_entries_only() {
        let cache = CollectionCache::new();
        let ka = CollectionParams { alloc: true, ..params(0) }.cache_key();
        let page = params(0);
        let kp = page.cache_key();
        cache.put(ka.clone(), RevPair { coll: 1, deck: 1 }, b"a".to_vec(), StoreMeta { total: None, cost: Duration::from_millis(50) });
        // Stored exactly the way the handler stores a plain page: NO_DECK.
        cache.put(kp.clone(), RevPair::for_shape(&page, Some(1), Some(1)), b"p".to_vec(), StoreMeta { total: None, cost: Duration::from_millis(50) });
        let a = CollectionParams { alloc: true, ..params(0) };
        assert!(
            cache.get(&ka, RevPair::for_shape(&a, Some(1), Some(2))).is_none(),
            "stale allocation body must not survive a deck edit"
        );
        assert!(
            cache.get(&kp, RevPair::for_shape(&page, Some(1), Some(2))).is_some(),
            "plain page survives deck traffic"
        );
        // Unmoved counter still hits.
        assert!(cache.get(&ka, RevPair::for_shape(&a, Some(1), Some(1))).is_some());
    }

    // --- review 2026-11-13 H1: single-flight slots keyed by revision --------

    #[test]
    fn in_flight_slot_is_keyed_by_revision() {
        let cache = CollectionCache::new();
        let p = params(0);
        let key = p.cache_key();
        let rp1 = RevPair::for_shape(&p, Some(1), Some(7));
        let rp2 = RevPair::for_shape(&p, Some(2), Some(7));
        let old_build = cache.slot(&slot_key(&key, rp1));
        // The refresher's guard: a build in flight for a DIFFERENT revision
        // must not mask this revision (checked before slot() creates the cell).
        assert!(
            !cache.inflight_contains(&slot_key(&key, rp2)),
            "old-revision in-flight must not mask a new-revision build (H1)"
        );
        assert!(cache.inflight_contains(&slot_key(&key, rp1)));
        // A write bumped coll 1->2 while the R1 build owns the coalescing
        // cell: the new-revision probe must NOT be handed the R1 cell by
        // get_or_try_init (that serves the R1 body under the R2 ETag).
        let fresh = cache.slot(&slot_key(&key, rp2));
        assert!(
            !Arc::ptr_eq(&old_build, &fresh),
            "stale-revision in-flight must not be shared with a new-revision request (H1)"
        );
        // Same revision still coalesces onto one cell.
        let same = cache.slot(&slot_key(&key, rp1));
        assert!(Arc::ptr_eq(&old_build, &same), "same-revision misses must coalesce");
    }
}

// ---------------------------------------------------------------------------
// Review M4 (memory design): one encoding stored per large body.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod single_encoding {
    use super::*;

    fn params(offset: i64) -> CollectionParams {
        CollectionParams {
            user_id: 1,
            is_trade: None,
            card_id: None,
            paginated: true,
            limit: 100,
            offset,
            alloc: false,
            count_zero: false,
            qs: String::new(),
        }
    }

    /// Highly compressible JSON-shaped filler so gzip wins big.
    fn compressible(len: usize) -> Vec<u8> {
        let unit = br#"{"card_id":"00000000-0000-0000-0000-000000000000","qty":1,"notes":""},"#;
        let mut v = Vec::with_capacity(len);
        while v.len() < len {
            v.extend_from_slice(unit);
        }
        v.truncate(len);
        v
    }

    #[test]
    fn large_bodies_store_gz_only() {
        let cache = CollectionCache::new();
        cache.single_enc_min.store(1 << 20, Ordering::Relaxed);
        let body = compressible(5 << 20); // 5 MiB -> multi-member gzip path
        let entry =
            cache.put(params(0).cache_key(), 1, body.clone(), StoreMeta { total: None, cost: Duration::from_millis(50) });
        assert!(entry.raw.is_none(), "M4: the raw copy must not be retained once gz exists");
        let gz = entry.gz.get().expect("M4: gz must be stored at put time for large shapes");
        assert!(
            (gz.len() as u64) < (body.len() / 4) as u64,
            "gzip should dominate JSON: gz={} raw={}",
            gz.len(),
            body.len()
        );
        assert_eq!(entry.bytes(), gz.len() as u64, "stored bytes count the ONE encoding");
        assert_eq!(entry.raw_len, body.len(), "raw_len survives the dropped copy");
        assert_eq!(entry.etag, body_etag(&body), "ETag is computed over RAW regardless");
        // Multi-member round-trip: gunzip must reassemble every member.
        assert_eq!(gunzip_bytes(gz).unwrap(), body, "identity re-inflate is byte-exact");
    }

    #[test]
    fn incompressible_large_bodies_keep_raw() {
        let cache = CollectionCache::new();
        cache.single_enc_min.store(1024, Ordering::Relaxed);
        // Pseudo-random bytes defeat gzip: gz must NOT be stored (no store growth).
        // (A multiplicative counter is NOT random: odd multipliers just permute
        // 0..255 with period 256 — compressible.)
        let mut s: u64 = 0x2545_F491_4F6C_DD1D;
        let body: Vec<u8> = (0..4096)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                s as u8
            })
            .collect();
        let entry =
            cache.put(params(0).cache_key(), 1, body.clone(), StoreMeta { total: None, cost: Duration::from_millis(50) });
        assert!(entry.raw.is_some(), "a losing gzip copy must not replace raw");
        assert!(entry.gz.get().is_none(), "no gz stored when compression does not win >= 2x");
        assert_eq!(entry.bytes(), body.len() as u64);
    }

    #[test]
    fn small_bodies_keep_raw_and_lazy_gz() {
        let cache = CollectionCache::new();
        let body = compressible(1000);
        let entry =
            cache.put(params(0).cache_key(), 1, body.clone(), StoreMeta { total: None, cost: Duration::from_millis(50) });
        assert!(entry.raw.is_some(), "below the threshold the serve-latency trade stands");
        assert!(entry.gz.get().is_none(), "gz stays lazy for small shapes");
    }

    #[tokio::test]
    async fn both_encodings_serve_byte_identical_bodies() {
        let cache = CollectionCache::new();
        cache.single_enc_min.store(1 << 20, Ordering::Relaxed);
        let body = compressible(5 << 20);
        let entry =
            cache.put(params(0).cache_key(), 1, body.clone(), StoreMeta { total: None, cost: Duration::from_millis(50) });
        // gzip client: the stored copy, no re-compression (pointer-stable).
        let gz1 = entry.gz_body().await.unwrap();
        let gz2 = entry.gz_body().await.unwrap();
        assert!(gz1.as_ptr() == gz2.as_ptr() && gz1.len() == gz2.len(), "one shared stored gz copy per entry");
        let decoded = gunzip_bytes(&gz1).unwrap();
        assert_eq!(decoded, body, "gzip client body decodes to the exact raw");
        // identity client: re-inflated on demand, byte-identical to Node's raw.
        let raw = entry.raw_body().await.unwrap();
        assert_eq!(&raw[..], &body[..], "identity body must be byte-identical");
        assert_eq!(entry.bytes(), gz1.len() as u64, "re-inflation must not store a second copy");
    }

    #[tokio::test]
    async fn small_entry_gz_fills_lazily_and_stays_shared() {
        let cache = CollectionCache::new();
        let body = compressible(2000);
        let entry =
            cache.put(params(0).cache_key(), 1, body.clone(), StoreMeta { total: None, cost: Duration::from_millis(50) });
        let (a, b) = tokio::join!(entry.gz_body(), entry.gz_body());
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(a.as_ptr() == b.as_ptr() && a.len() == b.len(), "concurrent first gzip hits coalesce on the OnceCell");
        assert_eq!(gunzip_bytes(&a).unwrap(), body);
    }
}

#[cfg(test)]
mod poison_m2 {
    //! REVIEW-errors-maint M2 (lane-A remainder): every path through the
    //! collection store's std Mutex locks via `crate::poison::LockExt`, so
    //! a panic unwinding under the guard recovers the data instead of
    //! turning one bug into a permanent cache outage (the pre-conversion
    //! `inner.lock().unwrap()` panicked for EVERY later get/put).
    use super::*;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    fn params(offset: i64) -> CollectionParams {
        CollectionParams {
            user_id: 1,
            is_trade: None,
            card_id: None,
            paginated: true,
            limit: 100,
            offset,
            alloc: false,
            count_zero: false,
            qs: String::new(),
        }
    }

    #[test]
    fn poisoned_store_still_serves_and_stores() {
        let cache = CollectionCache::new();
        let key = params(0).cache_key();
        cache.put(key.clone(), 1, vec![7u8; 64], StoreMeta { total: None, cost: Duration::from_millis(50) });
        // Poison the store WHILE HELD, without mutating: the panic unwinds
        // through the guard and the mutex is poisoned from then on.
        let poisoned = catch_unwind(AssertUnwindSafe(|| {
            std::thread::scope(|s| {
                s.spawn(|| {
                    let _g = cache.inner.lock().unwrap();
                    panic!("simulated panic under the collection store guard");
                });
            });
        }));
        assert!(poisoned.is_err(), "precondition: the poisoning thread must panic");
        // Pre-fix (`.lock().unwrap()`) BOTH of these panicked with "mutex is poisoned".
        assert!(cache.get(&key, 1).is_some(), "reads must survive a poisoned store");
        let k2 = params(100).cache_key();
        cache.put(k2.clone(), 1, vec![8u8; 64], StoreMeta { total: None, cost: Duration::from_millis(50) });
        assert!(
            cache.inner.guard().entries.contains_key(&k2),
            "writes must survive a poisoned store"
        );
    }
}

#[cfg(test)]
mod alloc_tune {
    //! Memory queue item 2 (`MEMORY.md` #4): `tune_allocator`'s glibc levers
    //! and the idle-trim timer's decision core.

    use super::{
        arena_max_from_env, idle_trim_due, ALLOC_MMAP_THRESHOLD_BYTES, ARENA_MAX_DEFAULT,
        IDLE_TRIM_QUIET_TICKS,
    };

    #[test]
    fn mmap_threshold_and_arena_cap_within_owner_bounds() {
        // Owner ruling 2026-11-13 20:25: mmap threshold 4-8 MB, arena cap 2
        // (the value both lanes already export). Guards against a silent
        // re-bump back to the old 64 MB that left a 224 MB [heap] region.
        assert!((4 << 20..=8 << 20).contains(&ALLOC_MMAP_THRESHOLD_BYTES));
        assert_eq!(ARENA_MAX_DEFAULT, 2);
    }

    #[test]
    fn arena_max_env_override() {
        // Single test owns MALLOC_ARENA_MAX (env is process-global; no
        // sibling test touches it). Explicit valid value wins over the
        // in-code default; garbage must fall through to the default.
        std::env::set_var("MALLOC_ARENA_MAX", "8");
        assert_eq!(arena_max_from_env(), Some(8));
        std::env::set_var("MALLOC_ARENA_MAX", " 3 ");
        assert_eq!(arena_max_from_env(), Some(3), "value is trimmed");
        std::env::set_var("MALLOC_ARENA_MAX", "0");
        assert_eq!(arena_max_from_env(), None, "0 is nonsense, use the default");
        std::env::set_var("MALLOC_ARENA_MAX", "-1");
        assert_eq!(arena_max_from_env(), None);
        std::env::set_var("MALLOC_ARENA_MAX", "abc");
        assert_eq!(arena_max_from_env(), None);
        std::env::remove_var("MALLOC_ARENA_MAX");
        assert_eq!(arena_max_from_env(), None, "unset -> in-code default applies");
    }

    #[test]
    fn idle_trim_fires_only_after_the_quiet_window() {
        let mut last = None;
        let mut q = 0;
        // Activity on either counter keeps resetting: never trim mid-traffic.
        for i in 0..(IDLE_TRIM_QUIET_TICKS * 2) {
            let now = (i as u64 / 3, 0);
            assert!(!idle_trim_due(&mut last, now, &mut q), "moving counters must not trim (tick {i})");
        }
        // Fully idle: fires exactly once per window, not every tick.
        let mut fired = 0;
        for _ in 0..(IDLE_TRIM_QUIET_TICKS * 2 + 1) {
            if idle_trim_due(&mut last, (99, 99), &mut q) {
                fired += 1;
            }
        }
        assert_eq!(fired, 2, "one trim per {IDLE_TRIM_QUIET_TICKS}-tick window");
        // A compute immediately after a trim re-arms the full window.
        assert!(!idle_trim_due(&mut last, (99, 100), &mut q));
    }
}
