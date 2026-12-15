use std::sync::OnceLock;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use rusqlite::types::Value as SqlValue;
use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::auth::{authenticate_async, bearer_token};
use crate::collection::js_parse_int;
use crate::collection::sqlite_value;
use crate::collection::truthy;
use crate::AppState;

pub(crate) use crate::util::{json_error_express as json_error, json_response};

// ---------------------------------------------------------------------------
// Constants mirroring routes/collection.js
// ---------------------------------------------------------------------------

/// routes/collection.js `PRINTING_VALUES` (also the collection.printing CHECK).
pub(crate) const PRINTING_VALUES: &[&str] = &["Normal", "Holofoil"];
/// routes/collection.js `BULK_ACTIONS` (line 852 — favorite is NOT in it).
pub(crate) const BULK_ACTIONS: &[&str] = &[
    "delete",
    "trade",
    "untrade",
    "condition",
    "printing",
    "purchase_split",
    "add_to_deck",
];
/// routes/collection.js `BULK_CONDITIONS`.
pub(crate) const BULK_CONDITIONS: &[&str] = &[
    "Near Mint",
    "Lightly Played",
    "Moderately Played",
    "Heavily Played",
    "Damaged",
];
/// routes/collection.js `BULK_PRINTINGS`.
pub(crate) const BULK_PRINTINGS: &[&str] = &["Normal", "Holofoil"];
/// deckRules.js `isBasicLand` canonical basic names.
pub(crate) const BASIC_NAMES: &[&str] =
    &["Plains", "Island", "Swamp", "Mountain", "Forest", "Wastes"];

/// Node's withAllocationLock is a per-process FIFO mutex. Rust mirrors it with
/// one async mutex around every allocation-guarded section (plus BEGIN
/// IMMEDIATE for cross-process serialisation against Node's own writes).
pub(crate) fn alloc_lock() -> &'static tokio::sync::Mutex<()> {
    static L: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    L.get_or_init(|| tokio::sync::Mutex::new(()))
}

// ---------------------------------------------------------------------------
// Response helpers (same Node-exact shape as auth_routes.rs: res.json emits
// application/json; charset=utf-8 + the Express default weak body ETag)
// ---------------------------------------------------------------------------

/// Re-stamp an error Response produced elsewhere (`auth.rs` builds `axum::Json`
/// bodies without the Express charset/ETag) into Node's exact res.json form,
/// keeping the JSON body byte-identical.
pub(crate) async fn node_exact(res: Response) -> Response {
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap_or_default();
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(v) => json_response(status, &v),
        Err(_) => (status, Body::from(bytes)).into_response(),
    }
}

// ---------------------------------------------------------------------------
// JS semantics helpers
// ---------------------------------------------------------------------------

/// JS `String(value)` for the JSON values that can arrive in a request body
/// (or come out of SQLite through `sqlite_value`).
pub(crate) fn js_to_string(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "null".to_string(), // `null` prints as null; undefined handled by callers passing None
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|e| match e {
                // Array.prototype.toString = join(","): null/undefined render
                // empty, nested arrays recurse, objects render as [object Object].
                Value::Null => String::new(),
                Value::Array(inner) => js_array_join(inner),
                _ => js_to_string(Some(e)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_string(),
    }
}

fn js_array_join(a: &[Value]) -> String {
    a.iter()
        .map(|e| match e {
            Value::Null => String::new(),
            Value::Array(inner) => js_array_join(inner),
            _ => js_to_string(Some(e)),
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// JS `Number(value)` for comparisons (`Number(owned_qty) - Number(x) <
/// Number(locked_qty)` and friends).
pub(crate) fn js_to_number(v: Option<&Value>) -> f64 {
    match v {
        None | Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(other) => {
            let s = js_to_string(Some(other)).trim().to_string();
            if s.is_empty() {
                0.0
            } else {
                s.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
    }
}

/// JS `parseInt(String(v), 10)` (NaN modelled as None).
pub(crate) fn js_parse_int_v(v: Option<&Value>) -> Option<i64> {
    js_parse_int(&js_to_string(v))
}

/// `Math.round` (closest integer, ties toward +Infinity), NaN/Infinity
/// passed through.
pub(crate) fn math_round(x: f64) -> f64 {
    if x.is_nan() || x.is_infinite() {
        return x;
    }
    let f = x.floor();
    if x - f >= 0.5 {
        f + 1.0
    } else {
        f
    }
}

/// JS `parseFloat(String(s))` — longest valid numeric prefix, leading
/// whitespace and sign allowed, "Infinity" recognised.
pub(crate) fn js_parse_float(s: &str) -> f64 {
    let trimmed = s.trim_start_matches(|c: char| c.is_whitespace());
    let (sign, rest) = match trimmed.as_bytes().first() {
        Some(b'+') => (1.0, &trimmed[1..]),
        Some(b'-') => (-1.0, &trimmed[1..]),
        _ => (1.0, trimmed),
    };
    if rest.starts_with("Infinity") {
        return sign * f64::INFINITY;
    }
    let bytes = rest.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() && bytes[pos].is_ascii_digit() {
        pos += 1;
    }
    let int_digits = pos;
    if pos < bytes.len() && bytes[pos] == b'.' {
        let mut scan = pos + 1;
        while scan < bytes.len() && bytes[scan].is_ascii_digit() {
            scan += 1;
        }
        let frac_digits = scan - (pos + 1);
        if int_digits == 0 && frac_digits == 0 {
            return f64::NAN;
        }
        pos = scan;
    } else if int_digits == 0 {
        return f64::NAN;
    }
    if pos < bytes.len() && (bytes[pos] == b'e' || bytes[pos] == b'E') {
        let mut scan = pos + 1;
        if scan < bytes.len() && (bytes[scan] == b'+' || bytes[scan] == b'-') {
            scan += 1;
        }
        let exp_start = scan;
        while scan < bytes.len() && bytes[scan].is_ascii_digit() {
            scan += 1;
        }
        if scan > exp_start {
            pos = scan;
        }
    }
    sign * rest[..pos].parse::<f64>().unwrap_or(f64::NAN)
}

/// `(total).toFixed(2)` for the `purchase_split` message. total >= 0 (or -0) is
/// validated before this runs; per the spec ladder it reduces to the closest
/// cent with ties toward +Infinity, i.e. `Math.round(total*100)` (brief +
/// ECMA-262 agree here).
pub(crate) fn js_fixed2(total: f64) -> String {
    if total.is_nan() {
        return "NaN".to_string();
    }
    if total.is_infinite() {
        // Only +Infinity survives the total >= 0 gate (-Infinity fails).
        return "Infinity".to_string();
    }
    let c = math_round(total * 100.0);
    if c == 0.0 {
        return "0.00".to_string(); // also the -0 case
    }
    if c.abs() >= 9.007_199_254_740_992e15 {
        return format!("{total:.2}"); // unrealistic money; keep digits
    }
    let ci = c as i64;
    format!("{}.{:02}", ci / 100, ci % 100)
}

/// Bind a JSON body value to SQLite the way Node's sqlite3 driver binds the
/// JS value. Objects/arrays are rejected: node-sqlite3 throws on binding
/// them, which the route's catch turns into the route's 500 — reproduced via
/// `WriteError::Bind`.
pub(crate) fn json_to_sql(v: Option<&Value>) -> Result<SqlValue, WriteError> {
    Ok(match v {
        None | Some(Value::Null) => SqlValue::Null,
        Some(Value::Bool(b)) => SqlValue::Integer(i64::from(*b)),
        Some(Value::Number(n)) => match n.as_i64() {
            Some(i) => SqlValue::Integer(i),
            None => SqlValue::Real(n.as_f64().unwrap_or(f64::NAN)),
        },
        Some(Value::String(s)) => SqlValue::Text(s.clone()),
        Some(_) => return Err(WriteError::Bind),
    })
}

pub(crate) fn json_to_sql_value(v: &Value) -> SqlValue {
    // For values read back out of SQLite (already normalised JSON) — no bind
    // errors possible.
    json_to_sql(Some(v)).unwrap_or(SqlValue::Null)
}

/// Row-map value with a JSON null default (rows come from SQLite, so they
/// can never contain the object/array forms `json_to_sql` rejects).
pub(crate) fn dv(m: &Map<String, Value>, k: &str) -> Value {
    m.get(k).cloned().unwrap_or(Value::Null)
}

/// JS truthiness over `Option<&Value>` (`collection::truthy` takes &Value).
pub(crate) fn tr(v: Option<&Value>) -> bool {
    v.is_some_and(truthy)
}

// ---------------------------------------------------------------------------
// SQL fragments — twins of utils/cardIdentity.js
// ---------------------------------------------------------------------------

pub(crate) fn sql_card_key(alias: &str) -> String {
    format!("LOWER(TRIM(COALESCE({alias}.name, '')))")
}

/// `cardIdentity.sqlIsBasicLand` — exposed for `decks_reads` (`deckOwnership`).
pub(crate) fn sql_is_basic_land_expr(alias: &str) -> String {
    sql_is_basic_land(alias)
}

fn sql_is_basic_land(alias: &str) -> String {
    let subtypes = format!("LOWER(COALESCE({alias}.subtypes, ''))");
    let is_land = format!(
        "(LOWER(COALESCE({alias}.supertype, '')) = 'land' OR INSTR({subtypes}, '\"land\"') > 0)"
    );
    let is_basic_type = format!(
        "({key} IN ('plains', 'island', 'swamp', 'mountain', 'forest', 'wastes') OR INSTR({subtypes}, '\"basic\"') > 0)",
        key = sql_card_key(alias)
    );
    format!("({is_land} AND {is_basic_type})")
}

// ---------------------------------------------------------------------------
// DB plumbing
// ---------------------------------------------------------------------------

pub(crate) enum WriteError {
    Sql(rusqlite::Error),
    /// node-sqlite3 refuses to bind an object/array — same 500 as its throw.
    Bind,
}

impl From<rusqlite::Error> for WriteError {
    fn from(e: rusqlite::Error) -> Self {
        WriteError::Sql(e)
    }
}

impl std::fmt::Debug for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteError::Sql(e) => write!(f, "sql: {e}"),
            WriteError::Bind => write!(f, "unsupported bind value"),
        }
    }
}

pub(crate) fn get_row_map(
    conn: &Connection,
    sql: &str,
    params: &[SqlValue],
) -> Result<Option<Map<String, Value>>, WriteError> {
    let mut stmt = conn.prepare_cached(sql)?;
    let cols: Vec<String> = stmt
        .column_names()
        .into_iter()
        .map(str::to_string)
        .collect();
    let mut rows = stmt.query(rusqlite::params_from_iter(params.iter()))?;
    match rows.next()? {
        None => Ok(None),
        Some(r) => {
            let mut m = Map::with_capacity(cols.len());
            for (i, c) in cols.iter().enumerate() {
                m.insert(c.clone(), sqlite_value(r, i)?);
            }
            Ok(Some(m))
        }
    }
}

pub(crate) fn get_rows_map(
    conn: &Connection,
    sql: &str,
    params: &[SqlValue],
) -> Result<Vec<Map<String, Value>>, WriteError> {
    let mut stmt = conn.prepare_cached(sql)?;
    let cols: Vec<String> = stmt
        .column_names()
        .into_iter()
        .map(str::to_string)
        .collect();
    let mut rows = stmt.query(rusqlite::params_from_iter(params.iter()))?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let mut m = Map::with_capacity(cols.len());
        for (i, c) in cols.iter().enumerate() {
            m.insert(c.clone(), sqlite_value(r, i)?);
        }
        out.push(m);
    }
    Ok(out)
}

pub(crate) fn get_i64(
    conn: &Connection,
    sql: &str,
    params: &[SqlValue],
) -> Result<Option<i64>, WriteError> {
    Ok(get_row_map(conn, sql, params)?
        .and_then(|m| m.values().next().cloned())
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))))
}

/// A BEGIN IMMEDIATE transaction with guaranteed finalisation. Node's
/// withAllocationLock is only an in-process mutex (no DB transaction); Rust
/// additionally needs a real write transaction so the multi-statement
/// allocate/read-check-write sequences are atomic and serialise against
/// Node's own writes on the shared WAL file.
pub(crate) struct Tx<'a> {
    conn: &'a Connection,
    done: bool,
}

impl<'a> Tx<'a> {
    pub(crate) fn begin(conn: &'a Connection) -> Result<Self, WriteError> {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        Ok(Self { conn, done: false })
    }
    pub(crate) fn commit(&mut self) -> Result<(), WriteError> {
        // done flips ONLY after COMMIT succeeds (name_index::Txn shape).
        // Setting it first turned a failed COMMIT (BUSY, I/O, deferred-FK)
        // into a swallowed rollback: Drop saw done==true, the pooled
        // connection went back to the pool still holding the WAL write
        // lock, and every later writer hit it.
        self.conn.execute_batch("COMMIT")?;
        self.done = true;
        Ok(())
    }
    pub(crate) fn rollback(&mut self) {
        if !self.done {
            let _rollback = self.conn.execute_batch("ROLLBACK");
            self.done = true;
        }
    }
}

impl Drop for Tx<'_> {
    fn drop(&mut self) {
        self.rollback();
    }
}

/// logicalInventoryStatus(database, userId, cardId) — collectionHelpers.js,
/// with sqlCardKey/sqlIsBasicLand expanded as in cardIdentity.js.
pub(crate) fn logical_inventory_status(
    conn: &Connection,
    user_id: i64,
    card_id: &Value,
) -> Result<Option<Map<String, Value>>, WriteError> {
    let sql = format!(
        "SELECT
           target.id AS card_id,
           {key} AS card_key,
           CASE WHEN {basic} THEN 1 ELSE 0 END AS is_basic_land,
           (
             SELECT COALESCE(SUM(c.quantity), 0)
             FROM collection c
             JOIN card_cache owned_cc ON owned_cc.id = c.card_id
             WHERE c.user_id = ?1
               AND c.quantity > 0
               AND {owned_key} = {key}
           ) AS owned_qty,
           (
             SELECT COALESCE(SUM(dc.quantity), 0)
             FROM ({play_cards}) dc
             JOIN card_cache locked_cc ON locked_cc.id = dc.card_id
             JOIN decks d ON d.id = dc.deck_id
             WHERE d.user_id = ?2
               AND d.checked_out = 1
               AND dc.quantity > 0
               AND NOT {locked_basic}
               AND {locked_key} = {key}
           ) AS locked_qty
         FROM card_cache target
         WHERE target.id = ?3",
        key = sql_card_key("target"),
        basic = sql_is_basic_land("target"),
        owned_key = sql_card_key("owned_cc"),
        locked_basic = sql_is_basic_land("locked_cc"),
        play_cards = crate::decks_reads::PLAY_CARDS_SQL,
        locked_key = sql_card_key("locked_cc"),
    );
    get_row_map(
        conn,
        &sql,
        &[
            SqlValue::Integer(user_id),
            SqlValue::Integer(user_id),
            json_to_sql_value(card_id),
        ],
    )
}

pub(crate) fn placeholders(n: usize) -> String {
    vec!["?"; n].join(",")
}

// ---------------------------------------------------------------------------
// Body parsing — normalJson (express.json {limit:'1mb', strict:true}) which
// server.js mounts globally ahead of the auth gate for non-large paths, so
// parse failures outrank auth errors exactly as in Node.
// ---------------------------------------------------------------------------

pub(crate) enum BodyOutcome {
    Parsed(Value),
    /// entity.parse.failed → the global error handler's 500.
    Invalid,
    /// entity.too.large → the global handler's 413.
    TooLarge,
}

pub(crate) fn is_json_ct(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            let main = ct
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            main == "application/json"
        })
}

pub(crate) fn parse_body(headers: &HeaderMap, bytes: &[u8]) -> BodyOutcome {
    if !is_json_ct(headers) {
        // body-parser leaves req.body undefined; Node's route would throw on
        // destructuring it (unhandled rejection). The port treats it as `{}`,
        // matching the auth_routes convention — documented deviation.
        return BodyOutcome::Parsed(Value::Object(Map::new()));
    }
    if bytes.len() > 1024 * 1024 {
        return BodyOutcome::TooLarge;
    }
    if bytes.is_empty() {
        return BodyOutcome::Parsed(Value::Object(Map::new()));
    }
    match serde_json::from_slice::<Value>(bytes) {
        // express.json({strict:true}): only objects (and arrays — which
        // destructure to nothing useful, like auth_routes) are legal.
        Ok(v) if v.is_object() => BodyOutcome::Parsed(v),
        Ok(v) if v.is_array() => BodyOutcome::Parsed(Value::Object(Map::new())),
        _ => BodyOutcome::Invalid,
    }
}

/// Size budget for [`json_parse_probe`]: a normal parse cap, or a stream
/// already abandoned over the cap (body-parser's entity.too.large).
enum Probe {
    Within(usize),
    Oversized,
}

/// THE standalone (no Node upstream) answer for any request no native
/// handler serves — the router fallback (`crate::proxy`) and every native
/// handler's unowned method/shape land here. Mirrors server.js order for a
/// request no Express route matches: the global `normalJson` parser (pre-auth,
/// for EVERY path; skipped only for the large-body paths, whose matcher is
/// the custom middleware's case-sensitive `req.path` test), then for `/api`
/// (Express mounts are case-insensitive) the admin router's
/// `authenticateToken, requireAdmin` under `/api/admin`, else the global
/// `authenticateToken` gate, then the post-auth bigJson parsers (mounted, so
/// case-insensitive; a body already parsed by normalJson is skipped), then
/// finalhandler's `Cannot METHOD /path` 404 — METHOD/path being the ORIGINAL
/// request's (HEAD stays HEAD, `/API/Foo/` stays as typed). Parser failures
/// land in the generic error handler (413 too-large / 500 `Internal server
/// error`).
pub(crate) async fn standalone_unmatched(st: &AppState, req: Request) -> Response {
    const LARGE: &[(&str, usize)] = &[
        ("/api/import", BODY_BIG),
        ("/api/scan-match", BODY_BIG),
        ("/api/search", BODY_BIG),
        ("/api/cardscan", BODY_BIG),
        ("/api/manabox-sync", BODY_MANABOX),
    ];
    let method = req
        .extensions()
        .get::<crate::OrigMethod>()
        .map_or_else(|| req.method().clone(), |m| m.0.clone());
    let path = req
        .extensions()
        .get::<axum::extract::OriginalUri>()
        .map_or_else(|| req.uri().path().to_string(), |u| u.0.path().to_string());
    let lower = path.to_ascii_lowercase();
    // server.js largeJsonPaths middleware: exact-case req.path test.
    let skip_normal = LARGE.iter().any(|(p, _)| path_under(p, &path));
    // app.use('/api/import', bigJson) etc.: case-insensitive mounts.
    let big = LARGE
        .iter()
        .find(|(p, _)| path_under(p, &lower))
        .map(|(_, cap)| *cap);
    let read_cap = if skip_normal {
        big.unwrap_or(BODY_NORMAL)
    } else {
        BODY_NORMAL
    };
    let (parts, bytes, oversize) = read_parts(req, read_cap).await;
    let probe = |cap: usize| {
        if oversize {
            Probe::Oversized
        } else {
            Probe::Within(cap)
        }
    };
    if !skip_normal {
        if let Some(r) = json_parse_probe(&parts.headers, &bytes, probe(BODY_NORMAL)) {
            return r;
        }
    }
    if path_under("/api", &lower) {
        if let Some(Err(r)) = api_gate(st, &method, &lower, &parts.headers).await {
            return r;
        }
        // Post-auth bigJson probe: runs even when there is no DB (api_gate
        // skipped), matching the original shape where this block sat OUTSIDE
        // `if let Some(pool)`.
        if skip_normal {
            if let Some(cap) = big {
                if let Some(r) = json_parse_probe(&parts.headers, &bytes, probe(cap)) {
                    return r;
                }
            }
        }
    }
    crate::static_assets::express_default_404(&method, &path)
}

/// Express mount-prefix test: `p` sits at `base` or below it.
fn path_under(base: &str, p: &str) -> bool {
    p == base || p.starts_with(&format!("{base}/"))
}

/// Try the JSON body parser on the buffered request: None = pass (non-JSON
/// content-type, empty body, or a legal object/array); Some = the parser's
/// failure response (413 over-cap / 500 malformed), matching the old
/// normalJson/bigJson probes.
#[expect(
    clippy::needless_pass_by_value,
    reason = "small by-value budget marker (Copy-shaped enum); taking &Probe only adds deref noise at the match"
)]
fn json_parse_probe(headers: &HeaderMap, bytes: &[u8], probe: Probe) -> Option<Response> {
    if !is_json_ct(headers) {
        return None;
    }
    match probe {
        Probe::Oversized => return Some(too_large()),
        Probe::Within(cap) if bytes.len() > cap => return Some(too_large()),
        Probe::Within(_) => {}
    }
    if bytes.is_empty() {
        return None;
    }
    match serde_json::from_slice::<Value>(bytes) {
        Ok(v) if v.is_object() || v.is_array() => None,
        _ => Some(internal_error()),
    }
}

/// The `/api` auth gate for fallback requests: `Some(Ok(()))` passed (admin
/// paths also cleared `requireAdmin`), `Some(Err)` is the rejection response,
/// `None` means no DB — the auth gate itself is skipped (the original
/// `if let Some(pool)` shape), but the caller still runs the post-auth
/// big-body probe afterwards, as it did outside the pool block.
async fn api_gate(
    st: &AppState,
    method: &Method,
    lower: &str,
    headers: &HeaderMap,
) -> Option<Result<(), Response>> {
    let pool = st.db.as_ref()?;
    let is_get = method == Method::GET;
    if path_under("/api/admin", lower) {
        let user = match authenticate_async(
            pool,
            bearer_token(headers).map(ToString::to_string).as_deref(),
            is_get,
        )
        .await
        {
            Ok(u) => u,
            Err(r) => return Some(Err(r)),
        };
        Some(crate::settings::admin_gate(&user).map_or(Ok(()), Err))
    } else {
        let token = bearer_token(headers).map(ToString::to_string);
        Some(
            authenticate_async(pool, token.as_deref(), is_get)
                .await
                .map(|_| ()),
        )
    }
}

/// Unowned method on a native route: hybrid forwards to Node; standalone
/// answers Node's no-route arms natively (see `standalone_unmatched`).
pub(crate) async fn unowned(st: AppState, req: Request) -> Response {
    if st.cfg.node_upstream.is_empty() {
        return standalone_unmatched(&st, req).await;
    }
    crate::proxy(State(st), req).await
}

pub(crate) fn too_large() -> Response {
    json_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "Upload too large. Try exporting/importing in smaller batches.",
    )
}

pub(crate) fn internal_error() -> Response {
    json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
}

// ---------------------------------------------------------------------------
// Router entries
// ---------------------------------------------------------------------------

/// Node's body-parser ceilings (`backend/src/server.js:204-205,460-464`,
/// `routes/cardscan.js:148`). `read_parts`/`read_body` stream AT MOST cap+1 bytes:
/// a hostile (or broken) client can never grow the front's RSS by streaming
/// an unbounded body — the old `to_bytes(.., usize::MAX)` reads buffered
/// everything before the size-check arms ran (`REVIEW-auth.md` H1).
pub(crate) const BODY_NORMAL: usize = 1024 * 1024; // express.json 1mb (pre-auth global)
pub(crate) const BODY_BIG: usize = 15 * 1024 * 1024; // bigJson 15mb (post-auth)
pub(crate) const BODY_MANABOX: usize = 40 * 1024 * 1024; // manabox-sync 40mb
pub(crate) const BODY_TELEMETRY: usize = 512 * 1024; // cardscan telemetry

/// Buffer the request body with the route's Node-parser ceiling. Returns
/// `(parts, bytes, oversize)`. On oversize the stream was abandoned at the
/// cap (body-parser does the same), bytes is empty, and `content-length` is
/// removed from the parts so a replay/proxy leg never forwards a short body
/// under the original length (Node's parser abandons the stream here too;
/// a downstream that ignores the body — Node's behaviour for a content-type
/// its parser skips — sees an equivalent body-less request).
pub(crate) async fn read_parts(
    req: Request,
    cap: usize,
) -> (axum::http::request::Parts, Vec<u8>, bool) {
    let (parts, body) = req.into_parts();
    if let Ok(b) = axum::body::to_bytes(body, cap.saturating_add(1)).await {
        (parts, b.to_vec(), false)
    } else {
        let mut parts = parts;
        parts.headers.remove(header::CONTENT_LENGTH);
        (parts, Vec::new(), true)
    }
}

pub(crate) fn rebuild(parts: axum::http::request::Parts, bytes: &[u8]) -> Request {
    Request::from_parts(parts, Body::from(bytes.to_vec()))
}

/// Express `x !== undefined` for a body key.
pub(crate) fn defined<'a>(body: &'a Value, key: &str) -> Option<&'a Value> {
    // `x !== undefined` after JSON destructure: the key being present is
    // exactly "defined" (a JSON null IS defined in Node's check).
    body.get(key)
}

#[cfg(test)]
mod tx_tests {
    //! LANE-B review H1/H2-writes: `Tx` must leave the connection in a
    //! clean autocommit state when COMMIT itself fails — Node's
    //! `withTransaction` rolls back on the COMMIT failure too. Red before the
    //! fix: `commit()` set `done` before executing COMMIT, so the guard's
    //! rollback/Drop skipped it and the connection stayed inside an open
    //! transaction (pool lock-leak class, cf. the `admin_users` DELETE note).

    use super::*;

    fn fk_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE parent (id INTEGER PRIMARY KEY);
             CREATE TABLE child  (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parent(id));",
        )
        .unwrap();
        conn
    }

    /// Begin a guard and park a deferred FK violation inside it, then fail
    /// the COMMIT (`defer_foreign_keys` defers the check to COMMIT time —
    /// `SQLITE_CONSTRAINT` surfaces from the COMMIT statement itself, leaving
    /// the transaction OPEN exactly like a BUSY/IO commit failure).
    fn begin_failing_commit(conn: &Connection) -> Tx<'_> {
        let mut tx = Tx::begin(conn).unwrap();
        conn.execute_batch("PRAGMA defer_foreign_keys = ON;")
            .unwrap();
        conn.execute("INSERT INTO child (parent_id) VALUES (42)", [])
            .unwrap();
        assert!(tx.commit().is_err(), "deferred FK must fail the COMMIT");
        tx
    }

    #[test]
    fn commit_failure_then_explicit_rollback_returns_conn_to_autocommit() {
        let conn = fk_conn();
        let mut tx = begin_failing_commit(&conn);
        // The failed COMMIT must NOT have disarmed the guard: rollback()
        // now has to actually issue the ROLLBACK.
        tx.rollback();
        assert!(
            conn.is_autocommit(),
            "conn still inside a transaction after rollback()"
        );
    }

    #[test]
    fn commit_failure_then_drop_rolls_back() {
        let conn = fk_conn();
        {
            let _tx = begin_failing_commit(&conn);
        } // Drop must roll the failed commit back.
        assert!(
            conn.is_autocommit(),
            "conn still inside a transaction after Drop"
        );
        // And the connection is usable for the next BEGIN IMMEDIATE — the
        // pool-leak signature was every later writer hitting it.
        let mut tx2 = Tx::begin(&conn).unwrap();
        tx2.rollback();
    }

    #[test]
    fn positive_control_successful_commit_is_clean_and_permanent() {
        // Guards against the two failure tests above passing vacuously:
        // the happy path must COMMIT (row visible) AND leave autocommit ON.
        let conn = fk_conn();
        let mut tx = Tx::begin(&conn).unwrap();
        conn.execute("INSERT INTO parent (id) VALUES (7)", [])
            .unwrap();
        tx.commit().unwrap();
        assert!(conn.is_autocommit());
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM parent WHERE id = 7", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "successful commit must persist");
    }
}

#[cfg(test)]
mod defined_tests {
    //! LANE-18 review regression: `defined` models Node's `x !== undefined`
    //! after JSON destructure, so an explicit JSON null IS defined. An
    //! earlier refactor added `.filter(|v| !v.is_null())`, which silently
    //! changed PUT /collection/:id semantics ({"notes": null} stopped
    //! writing NULL, {"printing": null} lost its 400, null stack keys
    //! skipped the allocation lock). These tests pin the null-is-defined
    //! contract.

    use super::*;
    use serde_json::json;

    #[test]
    fn explicit_null_is_defined() {
        let body = json!({ "notes": null, "purchase_price": null });
        assert_eq!(
            defined(&body, "notes"),
            Some(&Value::Null),
            "{{\"notes\": null}} must count as defined (Node: null !== undefined)"
        );
        assert_eq!(defined(&body, "purchase_price"), Some(&Value::Null));
    }

    #[test]
    fn absent_key_is_undefined() {
        let body = json!({ "notes": "keep" });
        assert_eq!(defined(&body, "notes"), Some(&Value::String("keep".into())));
        assert_eq!(
            defined(&body, "condition"),
            None,
            "missing key is undefined"
        );
    }
}
