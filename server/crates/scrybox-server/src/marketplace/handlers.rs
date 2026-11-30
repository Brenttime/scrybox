use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use rusqlite::types::Value as SqlValue;
use serde_json::{json, Map, Value};

use crate::collection_writes::{
    internal_error, js_falsy, js_to_string, json_error, json_response, parse_body, read_parts,
    too_large, BodyOutcome,
};
use crate::db::DbPool;
use crate::decks_reads::{js_trim, rows_map};
use crate::search::js_parse_int;
use crate::stats;
use crate::AppState;

use super::client::manapool_recent_order_summaries;
use super::client::{
    email_valid, fetch_manapool_order, js_len, js_num_json, mask_email, mask_secret,
    order_number_shape_ok, to_str_or_empty, Creds, MpError,
};
use super::orders::{add_fold, parse_order_payload, preview_fold, AddErr, AddResult, ParsedOrder};
use super::orders::{MP_NOT_CONNECTED_MSG, MP_SOURCES};

const RECENT_LIMIT: usize = 3;

// ---------------------------------------------------------------------------
// Route handlers
// ---------------------------------------------------------------------------

fn load_row(
    conn: &rusqlite::Connection,
    user_id: i64,
) -> Result<Option<Map<String, Value>>, rusqlite::Error> {
    let rows = rows_map(
        conn,
        "SELECT manapool_email, manapool_token, manapool_enabled, manapool_saved_at FROM users WHERE id = ?",
        &[SqlValue::Integer(user_id)],
    )?;
    Ok(rows.into_iter().next())
}

fn account_view(row: &Map<String, Value>) -> Value {
    // Key order is the Node accountView literal's — compared byte-wise in
    // parity, so it is load-bearing.
    let mut mp = Map::new();
    mp.insert(
        "configured".into(),
        json!(!js_falsy(row.get("manapool_email")) && !js_falsy(row.get("manapool_token"))),
    );
    mp.insert(
        "enabled".into(),
        json!(!js_falsy(row.get("manapool_enabled"))),
    );
    mp.insert("email".into(), json!(mask_email(row.get("manapool_email"))));
    mp.insert(
        "token".into(),
        json!(mask_secret(row.get("manapool_token"))),
    );
    let saved = row.get("manapool_saved_at");
    mp.insert(
        "savedAt".into(),
        match saved {
            Some(v) if !js_falsy(Some(v)) => v.clone(),
            _ => Value::Null,
        },
    );
    let mut root = Map::new();
    root.insert("manapool".into(), Value::Object(mp));
    Value::Object(root)
}

// M5 (REVIEW): every DB checkout in an async handler runs on the blocking
// pool (iter-70/82 shape) — db.rs get() parks on the live-cap Condvar, and
// a worker parked there starves the whole runtime (iter-82 ALL_mixed stall).
pub(super) async fn handle_accounts_get(State(st): State<AppState>, req: Request) -> Response {
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st), req).await;
    };
    let headers = req.headers().clone();
    let user =
        match crate::auth::authenticate_async(&pool, crate::auth::bearer_token(&headers), true)
            .await
        {
            Ok(u) => u,
            Err(res) => return res,
        };
    let resp = tokio::task::spawn_blocking(move || -> Response {
        let conn = match pool.get() {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(error=?e, "marketplace read pool");
                return internal_error();
            }
        };
        match load_row(&conn, user.id) {
            Ok(Some(row)) => json_response(StatusCode::OK, &account_view(&row)),
            Ok(None) => json_error(StatusCode::NOT_FOUND, "User not found"),
            Err(e) => {
                tracing::error!(error=?e, "marketplace accounts load");
                internal_error()
            }
        }
    })
    .await;
    match resp {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error=%e, "marketplace accounts get hop");
            internal_error()
        }
    }
}

pub(super) async fn handle_accounts_put(State(st): State<AppState>, req: Request) -> Response {
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st), req).await;
    };
    // express.json sits above the router: malformed JSON answers the generic
    // 500 and oversize the 413 BEFORE auth (collection_writes convention).
    let (parts, bytes, oversize) = read_parts(req, crate::collection_writes::BODY_NORMAL).await;
    if oversize && crate::collection_writes::is_json_ct(&parts.headers) {
        return too_large();
    }
    let headers = parts.headers.clone();
    let body = match parse_body(&headers, &bytes) {
        BodyOutcome::Parsed(b) => b,
        BodyOutcome::Invalid => return internal_error(),
        BodyOutcome::TooLarge => return too_large(),
    };
    let user =
        match crate::auth::authenticate_async(&pool, crate::auth::bearer_token(&headers), false)
            .await
        {
            Ok(u) => u,
            Err(res) => return res,
        };
    // `const { manapool } = req.body || {}` — key absent is the 400 branch;
    // an explicit null RUNS the clear arm.
    let mp = match body.get("manapool") {
        Some(v) => v.clone(),
        None => return json_error(StatusCode::BAD_REQUEST, "Nothing to save"),
    };
    // M5: the whole load-merge-save RMW runs on the blocking pool — pool.get()
    // can park on the live-cap Condvar, which must never happen on a worker.
    let user_id = user.id;
    let resp =
        tokio::task::spawn_blocking(move || -> Response { accounts_put_hop(&pool, user_id, &mp) })
            .await;
    match resp {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error=%e, "marketplace accounts put hop");
            internal_error()
        }
    }
}

/// The PUT /accounts load-merge-save RMW on the blocking pool: the row read,
/// the credential mutation, the single UPDATE and the fresh account view.
fn accounts_put_hop(pool: &DbPool, user_id: i64, mp: &Value) -> Response {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error=?e, "marketplace write pool");
            return internal_error();
        }
    };
    let row = match load_row_view(&conn, user_id, "marketplace accounts load") {
        Ok(r) => r,
        Err(res) => return *res,
    };
    if let Err(res) = apply_credential_update(&conn, user_id, &row, mp) {
        return *res;
    }
    // Node re-reads after the UPDATE (failure still 500).
    let fresh = match load_row_view(&conn, user_id, "marketplace accounts reload") {
        Ok(r) => r,
        Err(res) => return *res,
    };
    ok_accounts_response(&fresh)
}

/// `load_row` with the route's answers folded in: 404 for a missing row, 500
/// for a query failure (logged under the given stage label).
fn load_row_view(
    conn: &rusqlite::Connection,
    user_id: i64,
    stage: &str,
) -> Result<Map<String, Value>, Box<Response>> {
    match load_row(conn, user_id) {
        Ok(Some(r)) => Ok(r),
        Ok(None) => Err(Box::new(json_error(
            StatusCode::NOT_FOUND,
            "User not found",
        ))),
        Err(e) => {
            tracing::error!(error = ?e, "{stage}");
            Err(Box::new(internal_error()))
        }
    }
}

/// The UPDATE leg of the accounts PUT load-merge-save: plan the column
/// updates, then execute the single statement on the caller's connection.
fn apply_credential_update(
    conn: &rusqlite::Connection,
    user_id: i64,
    row: &Map<String, Value>,
    mp: &Value,
) -> Result<(), Box<Response>> {
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let (sets, params) = plan_credential_update(row, mp, &now)?;
    // Node awaits a single db.run; every branch above pushed at least one
    // SET, so the statement can never be empty.
    let sql = format!("UPDATE users SET {} WHERE id = ?", sets.join(", "));
    let mut all = params;
    all.push(SqlValue::Integer(user_id));
    if let Err(e) = conn.execute(&sql, rusqlite::params_from_iter(all.iter())) {
        tracing::error!(error=?e, "marketplace accounts update failed");
        return Err(Box::new(internal_error()));
    }
    Ok(())
}

/// The PUT /accounts success body (`{ ok, accounts }`, Node's key order).
fn ok_accounts_response(fresh: &Map<String, Value>) -> Response {
    let mut out = Map::new();
    out.insert("ok".into(), json!(true));
    out.insert("accounts".into(), account_view(fresh));
    json_response(StatusCode::OK, &Value::Object(out))
}

/// The credential mutation as (column sets, params) in bind order; `Err` is
/// the 400 answer the route returns directly.
fn plan_credential_update(
    row: &Map<String, Value>,
    mp: &Value,
    now: &str,
) -> Result<(Vec<String>, Vec<SqlValue>), Box<Response>> {
    let mut sets: Vec<String> = Vec::new();
    let mut params: Vec<SqlValue> = Vec::new();

    // `manapool === null || manapool.clear` — property reads on primitives
    // answer undefined (Value::get -> None).
    if mp.is_null() || !js_falsy(mp.get("clear")) {
        sets.push("manapool_email = NULL".into());
        sets.push("manapool_token = NULL".into());
        sets.push("manapool_enabled = 0".into());
        sets.push("manapool_saved_at = NULL".into());
        return Ok((sets, params));
    }
    let email_s = to_str_or_empty(mp.get("email"));
    let token_s = to_str_or_empty(mp.get("token"));
    let email = js_trim(&email_s).to_string();
    let token = js_trim(&token_s).to_string();
    let row_configured =
        !js_falsy(row.get("manapool_email")) && !js_falsy(row.get("manapool_token"));
    let enabled_off = matches!(mp.get("enabled"), Some(Value::Bool(false)));
    if email.is_empty() && token.is_empty() && row_configured {
        // Enabled-only: keep the credential and its savedAt stamp.
        sets.push("manapool_enabled = ?".into());
        params.push(SqlValue::Integer(i64::from(!enabled_off)));
    } else if !email_valid(&email) {
        return Err(Box::new(json_error(
            StatusCode::BAD_REQUEST,
            "ManaPool email is not valid",
        )));
    } else if token.is_empty() || js_len(&token) > 4096 {
        return Err(Box::new(json_error(
            StatusCode::BAD_REQUEST,
            "A ManaPool access token is required",
        )));
    } else {
        sets.push("manapool_email = ?".into());
        sets.push("manapool_token = ?".into());
        sets.push("manapool_enabled = ?".into());
        sets.push("manapool_saved_at = ?".into());
        params.push(SqlValue::Text(email));
        params.push(SqlValue::Text(token));
        params.push(SqlValue::Integer(i64::from(!enabled_off)));
        params.push(SqlValue::Text(now.to_string()));
    }
    Ok((sets, params))
}

pub(super) async fn handle_recent(
    State(st): State<AppState>,
    source: String,
    req: Request,
) -> Response {
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st), req).await;
    };
    let headers = req.headers().clone();
    let query = req.uri().query().unwrap_or("").to_string();
    // authenticateToken is the router's middleware: it answers BEFORE the
    // source gate.
    let user =
        match crate::auth::authenticate_async(&pool, crate::auth::bearer_token(&headers), true)
            .await
        {
            Ok(u) => u,
            Err(res) => return res,
        };
    let source = source.to_lowercase();
    if source != "manapool" {
        return json_error(StatusCode::BAD_REQUEST, "unknown source");
    }
    // M5: read checkout + gates on the blocking pool (see handle_accounts_get).
    let user_id = user.id;
    let prep = tokio::task::spawn_blocking(move || recent_creds_hop(&pool, user_id)).await;
    let creds = match prep {
        Ok(Ok(Ok(c))) => c,
        Ok(Ok(Err(res))) => return res,
        Ok(Err(())) | Err(_) => return internal_error(),
    };
    // `Math.max(0, parseInt(req.query.offset, 10) || 0)` — first query value;
    // a repeated key joins with ',' in qs, which parseInt reads as the first
    // number (or NaN) either way.
    let offset_raw = form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == "offset")
        .map(|(_, v)| v.into_owned());
    let offset = offset_raw
        .as_deref()
        .and_then(js_parse_int)
        .unwrap_or(0)
        .max(0);

    let http = std::sync::Arc::clone(&st.mp_http);
    match manapool_recent_order_summaries(http.as_ref(), &creds, RECENT_LIMIT, offset as f64).await
    {
        Ok((orders, total)) => recent_ok_response(&source, orders, offset, total),
        Err(e) => recent_error_response(e),
    }
}

/// The recent route's credential gate on the blocking pool: the row read and
/// the configured/enabled gates. `Ok(Err(response))` answers in place,
/// `Err(())` = the hop itself failed (generic 500).
fn recent_creds_hop(pool: &DbPool, user_id: i64) -> Result<Result<Creds, Response>, ()> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error=?e, "marketplace read pool");
            return Err(());
        }
    };
    let row = match load_row(&conn, user_id) {
        Ok(Some(r)) => r,
        Ok(None) => return Ok(Err(json_error(StatusCode::NOT_FOUND, "User not found"))),
        Err(e) => {
            tracing::error!(error=?e, "marketplace recent load");
            return Err(());
        }
    };
    if js_falsy(row.get("manapool_email"))
        || js_falsy(row.get("manapool_token"))
        || js_falsy(row.get("manapool_enabled"))
    {
        return Ok(Err(json_error(
            StatusCode::BAD_REQUEST,
            "ManaPool is not configured or is turned off",
        )));
    }
    Ok(Ok(Creds {
        email: to_str_or_empty(row.get("manapool_email")),
        token: to_str_or_empty(row.get("manapool_token")),
    }))
}

/// The picker list body (key order of the Node literal).
fn recent_ok_response(
    source: &str,
    orders: Vec<Value>,
    offset: i64,
    total: Option<i64>,
) -> Response {
    let mut out = Map::new();
    out.insert("source".into(), json!(source));
    out.insert("orders".into(), Value::Array(orders));
    out.insert("offset".into(), json!(offset));
    out.insert(
        "total".into(),
        match total {
            Some(t) => json!(t),
            None => Value::Null,
        },
    );
    let has_more = match total {
        Some(t) => offset + (RECENT_LIMIT as i64) < t,
        None => false,
    };
    out.insert("hasMore".into(), json!(has_more));
    json_response(StatusCode::OK, &Value::Object(out))
}

/// mpRecentOrderSummaries failure → the route's response shape: the
/// axios-status arm (a 0 or absent status answers 502) with the
/// `list_unavailable` sidecar.
fn recent_error_response(e: MpError) -> Response {
    let status = match e.status {
        Some(s) if s != 0 => s,
        _ => 502,
    };
    let list_unavailable = e.list_unavailable || status == 502;
    let message = if e.message.is_empty() {
        "Recent orders could not be read".to_string()
    } else {
        e.message
    };
    let mut out = Map::new();
    out.insert("error".into(), Value::String(message));
    out.insert("list_unavailable".into(), json!(list_unavailable));
    json_response(
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        &Value::Object(out),
    )
}

// ---------------------------------------------------------------------------
// Slice-2 handlers
// ---------------------------------------------------------------------------

/// orderFromRequest twin: gates run in Node's exact order (source → shape →
/// row → creds/enabled → provider fetch → parse). `Err(Response)` means the
/// helper already answered (the `fail()` contract that keeps the caller from
/// sending a second response).
async fn order_from_request(
    st: &AppState,
    pool: &std::sync::Arc<DbPool>,
    body: &Value,
    user_id: i64,
) -> Result<(ParsedOrder, bool), Box<Response>> {
    // The boxed `Err` keeps the Ok arm small (the fail() answer is big).
    let source = to_str_or_empty(body.get("source")).to_lowercase();
    if !MP_SOURCES.contains(&source.as_str()) {
        return Err(Box::new(json_error(
            StatusCode::BAD_REQUEST,
            &format!("source must be one of: {}", MP_SOURCES.join(", ")),
        )));
    }
    let number = js_trim(&to_str_or_empty(body.get("order_number"))).to_string();
    if !order_number_shape_ok(&number) {
        return Err(Box::new(json_error(
            StatusCode::BAD_REQUEST,
            "order_number is required",
        )));
    }
    // M5 (REVIEW): checkout + credential read on the blocking pool — the
    // synchronous pool.get() parks on the live-cap Condvar (iter-70/82/83).
    let pool_hop = std::sync::Arc::clone(pool);
    let prep = tokio::task::spawn_blocking(move || order_creds_hop(&pool_hop, user_id)).await;
    let creds = match prep {
        Ok(Ok(Ok(c))) => c,
        Ok(Ok(Err(res))) => return Err(Box::new(res)),
        Ok(Err(())) | Err(_) => return Err(Box::new(internal_error())),
    };
    let fetched = match fetch_manapool_order(st.mp_http.as_ref(), &creds, &number).await {
        Ok(f) => f,
        Err(e) => return Err(Box::new(mp_fetch_error(e))),
    };
    let include_extras = matches!(body.get("include_extras"), Some(Value::Bool(true)));
    parse_order_payload(&fetched.body, &number, include_extras)
        .map(|p| (p, include_extras))
        .map_err(|e| Box::new(mp_parse_error(e)))
}

/// The order routes' credential gate on the blocking pool (same fold as
/// `/recent` plus the `fetchManapoolOrder` enabled-gate, which has to live here
/// too: this lookup happens first, so a Settings switch-off would otherwise
/// be cosmetic for preview/add).
fn order_creds_hop(pool: &DbPool, user_id: i64) -> Result<Result<Creds, Response>, ()> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "marketplace: cannot open read connection");
            return Err(());
        }
    };
    let row = match load_row(&conn, user_id) {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = %e, "marketplace: credential lookup failed");
            return Err(());
        }
    };
    drop(conn);
    let Some(row) = row else {
        return Ok(Err(json_error(StatusCode::NOT_FOUND, "User not found")));
    };
    if js_falsy(row.get("manapool_email"))
        || js_falsy(row.get("manapool_token"))
        || js_falsy(row.get("manapool_enabled"))
    {
        return Ok(Err(json_error(
            StatusCode::BAD_REQUEST,
            MP_NOT_CONNECTED_MSG,
        )));
    }
    Ok(Ok(Creds {
        email: js_to_string(row.get("manapool_email")),
        token: js_to_string(row.get("manapool_token")),
    }))
}

/// The route `fail()` shape for a provider-fetch `MpError` (status ? : 502;
/// the fetch arm carries no `observedKeys`).
fn mp_fetch_error(e: MpError) -> Response {
    mp_error_response(e, "Order fetch failed", WithObservedKeys::No)
}

/// The route `fail()` shape for a `parseOrderPayload` `MpError` (same fold,
/// plus the `observedKeys` sidecar the detail-not-found/parse arms carry).
fn mp_parse_error(e: MpError) -> Response {
    mp_error_response(e, "Order could not be read", WithObservedKeys::Yes)
}

/// Whether the `fail()` body carries the `observedKeys` sidecar (only the
/// `parse/detail-not-found` arms set it).
#[derive(Clone, Copy, PartialEq, Eq)]
enum WithObservedKeys {
    Yes,
    No,
}

fn mp_error_response(e: MpError, fallback: &str, observed: WithObservedKeys) -> Response {
    let status = match e.status {
        Some(s) if s != 0 => s,
        _ => 502,
    };
    let mut out = Map::new();
    out.insert(
        "error".into(),
        Value::String(if e.message.is_empty() {
            fallback.to_string()
        } else {
            e.message
        }),
    );
    if observed == WithObservedKeys::Yes {
        if let Some(keys) = e.observed_keys {
            out.insert("observedKeys".into(), Value::Array(keys));
        }
    }
    json_response(
        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
        &Value::Object(out),
    )
}

fn mp_error_json(message: String) -> Response {
    let mut out = Map::new();
    out.insert("error".into(), Value::String(message));
    json_response(StatusCode::INTERNAL_SERVER_ERROR, &Value::Object(out))
}

pub(super) async fn handle_preview(st: AppState, req: Request) -> Response {
    let headers: HeaderMap = req.headers().clone();
    let (parts, bytes, oversize) = read_parts(req, crate::collection_writes::BODY_NORMAL).await;
    if oversize && crate::collection_writes::is_json_ct(&parts.headers) {
        return too_large();
    }
    drop(parts);
    let body = match parse_body(&headers, &bytes) {
        BodyOutcome::Parsed(b) => b,
        BodyOutcome::Invalid => return internal_error(),
        BodyOutcome::TooLarge => return too_large(),
    };
    let Some(pool) = st.db.clone() else {
        return internal_error();
    };
    let user =
        match crate::auth::authenticate_async(&pool, crate::auth::bearer_token(&headers), false)
            .await
        {
            Ok(u) => u,
            Err(res) => return res,
        };
    // Node's invalidateOnWrite ran right after the global auth gate, for
    // every authenticated non-GET, whatever the handler then answered.
    stats::on_proxied_write(&st, &Method::POST, "/api/marketplace/preview", &headers);
    let (parsed, include_extras) = match order_from_request(&st, &pool, &body, user.id).await {
        Ok(v) => v,
        Err(res) => return *res,
    };
    let mut out = parsed.to_json();
    let preview =
        match preview_fold(&st, &pool, user.id, &parsed.lines, include_extras.into()).await {
            Ok(m) => m,
            Err(msg) if st.cfg.node_upstream.is_empty() => {
                // Node-free: the route catch — `err.message || 'Could not
                // resolve the order lines'` (axios errors carry no .status).
                let msg = if msg.is_empty() {
                    "Could not resolve the order lines".to_string()
                } else {
                    msg
                };
                return mp_error_json(msg);
            }
            Err(_) => {
                return replay_post(st, &headers, "/api/marketplace/preview", &body).await;
            }
        };
    for (k, v) in preview {
        out.insert(k, v);
    }
    json_response(StatusCode::OK, &Value::Object(out))
}

pub(super) async fn handle_add(st: AppState, req: Request) -> Response {
    let headers: HeaderMap = req.headers().clone();
    let (parts, bytes, oversize) = read_parts(req, crate::collection_writes::BODY_NORMAL).await;
    if oversize && crate::collection_writes::is_json_ct(&parts.headers) {
        return too_large();
    }
    drop(parts);
    let body = match parse_body(&headers, &bytes) {
        BodyOutcome::Parsed(b) => b,
        BodyOutcome::Invalid => return internal_error(),
        BodyOutcome::TooLarge => return too_large(),
    };
    let Some(pool) = st.db.clone() else {
        return internal_error();
    };
    let user =
        match crate::auth::authenticate_async(&pool, crate::auth::bearer_token(&headers), false)
            .await
        {
            Ok(u) => u,
            Err(res) => return res,
        };
    stats::on_proxied_write(&st, &Method::POST, "/api/marketplace/add", &headers);
    let (parsed, _include_extras) = match order_from_request(&st, &pool, &body, user.id).await {
        Ok(v) => v,
        Err(res) => return *res,
    };
    let body_obj = body.as_object().cloned().unwrap_or_default();
    let result = match add_fold(&st, &pool, user.id, &parsed.lines, &body_obj).await {
        Ok(r) => r,
        Err(AddErr::Replay(Some(msg))) if st.cfg.node_upstream.is_empty() => {
            let msg = if msg.is_empty() {
                "Adding to collection failed".to_string()
            } else {
                msg
            };
            return mp_error_json(msg);
        }
        Err(AddErr::Replay(_)) => {
            return replay_post(st, &headers, "/api/marketplace/add", &body).await
        }
        Err(AddErr::Boom(msg)) => return mp_error_json(msg),
        // Internal to the node-free pre-pass; never escapes add_fold. Treat
        // an escape like a hydration replay.
        Err(AddErr::HydrateFirst(_)) => {
            return replay_post(st, &headers, "/api/marketplace/add", &body).await
        }
    };
    add_ok_json(&parsed, result)
}

/// The add response body: order summary, counters and the summary message
/// (key order of the Node literal).
fn add_ok_json(parsed: &ParsedOrder, result: AddResult) -> Response {
    let mut out = Map::new();
    let mut order = Map::new();
    order.insert("number".into(), parsed.number.clone());
    order.insert("lineCount".into(), json!(parsed.lines.lines.len() as i64));
    out.insert("order".into(), Value::Object(order));
    out.insert("added".into(), js_num_json(result.added));
    out.insert("resolved".into(), json!(result.resolved as i64));
    out.insert("totalListed".into(), js_num_json(result.total_listed));
    out.insert("unresolved".into(), json!(result.unresolved));
    out.insert("failed".into(), Value::Array(result.failed));
    let message = if js_falsy(Some(&Value::from(result.added))) {
        "Nothing to add — no cards in the order resolved to catalogue cards.".to_string()
    } else {
        format!(
            "Added {} card{} from order {}.",
            js_to_string(Some(&js_num_json(result.added))),
            if result.added.total_cmp(&1.0) == std::cmp::Ordering::Equal {
                ""
            } else {
                "s"
            },
            if js_falsy(Some(&parsed.number)) {
                "?".to_string()
            } else {
                js_to_string(Some(&parsed.number))
            }
        )
    };
    out.insert("message".into(), Value::String(message));
    json_response(StatusCode::OK, &Value::Object(out))
}

/// Whole untouched POST → Node (nothing local was written when the fold
/// decides to forward; same helper shape as the Secret Lair twins).
async fn replay_post(st: AppState, headers: &HeaderMap, path: &str, body: &Value) -> Response {
    let mut rb = Request::builder().method(Method::POST).uri(path);
    for (k, v) in headers {
        if k != axum::http::header::CONTENT_LENGTH {
            rb = rb.header(k, v);
        }
    }
    let req = rb
        .body(Body::from(body.to_string()))
        .unwrap_or_else(|_| Request::new(Body::empty()));
    crate::proxy(State(st), req).await
}
