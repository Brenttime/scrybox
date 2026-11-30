//! The four `/api/manabox-sync` HTTP endpoints (port of the old
//! `backend/src/routes/manaboxSync.js`): auth gating, preview/apply handlers,
//! and the single BEGIN IMMEDIATE apply transaction.

use axum::{
    extract::{Path, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
};
use rusqlite::types::Value as SqlValue;
use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::auth::{authenticate, bearer_token};
use crate::collection_writes::{node_exact, Tx};
use crate::stats;
use crate::AppState;

use super::export::ListEntry;
use super::plan::{build_plan, q, report, BuildOutcome, IncludeLists, Plan, ReportMode};
use crate::cards_tags::{json_error, json_response, read_body};

/// Whether the caller authenticated via GET (twin of Node's
/// `authenticateToken(token, isGet)` second argument).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    ReadOnly,
    Write,
}

// ---------------------------------------------------------------------------
// Route plumbing
// ---------------------------------------------------------------------------

/// Test-visible JS `Number()` with the NaN collapsed to None.
pub fn js_number_pub(v: &Value) -> Option<f64> {
    let f = js_number(v);
    if f.is_nan() {
        None
    } else {
        Some(f)
    }
}

/// `req.body?.expectBefore != null && Number(req.body.expectBefore) !== before`
fn js_number(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::Bool(b) => i64::from(*b) as f64,
        Value::Number(n) => n
            .as_f64()
            .or_else(|| n.as_i64().map(|i| i as f64))
            .unwrap_or(f64::NAN),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return 0.0;
            }
            let sign = if t.starts_with('+') || t.starts_with('-') {
                &t[..1]
            } else {
                ""
            };
            let body = if sign.is_empty() { t } else { &t[1..] };
            if body == "Infinity" {
                return if sign == "-" {
                    f64::NEG_INFINITY
                } else {
                    f64::INFINITY
                };
            }
            if body.starts_with("0x") || body.starts_with("0X") {
                return i64::from_str_radix(&body[2..], 16)
                    .map_or(f64::NAN, |v| (if sign == "-" { -v } else { v }) as f64);
            }
            // JS StringNumericLiteral is strict about the WHOLE string.
            let ok = !body.is_empty()
                && !body.eq_ignore_ascii_case("inf")
                && !body.eq_ignore_ascii_case("infinity")
                && !body.eq_ignore_ascii_case("nan");
            if ok {
                t.parse::<f64>().unwrap_or(f64::NAN)
            } else {
                f64::NAN
            }
        }
        Value::Array(items) => match items.len() {
            0 => 0.0,
            1 => js_number(&items[0]),
            _ => f64::NAN,
        },
        Value::Object(_) => f64::NAN,
    }
}

/// The router mounts only the global authenticateToken (server.js
/// `app.use('/api', authenticateToken)`) — /api/manabox-sync has NO
/// requireAdmin: any logged-in session may sync their own collection.
/// Response is large; the Err payload is boxed (`clippy::result_large_err`).
fn authed(
    st: &AppState,
    headers: &HeaderMap,
    access: Access,
) -> Result<crate::auth::AuthUser, Box<Response>> {
    let pool = st
        .db
        .as_ref()
        .ok_or_else(|| json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error"))?;
    let token = bearer_token(headers).map(ToString::to_string);
    let user =
        authenticate(pool, token.as_deref(), access == Access::ReadOnly).map_err(Box::new)?;
    // statsCache.invalidateOnWrite twin: authenticated non-GET bumps the
    // user's stats gen before the handler body (REVIEW-writes L1).
    if access == Access::Write {
        stats::on_native_write(st, user.id);
    }
    Ok(user)
}

/// The `express.json({ limit: '40mb' })` mounted on /api/manabox-sync AFTER
/// the auth gate: size/parse errors outrank requireAdmin, non-JSON bodies
/// leave req.body undefined (=> csv undefined => 'The file is empty.').
enum BigOutcome {
    Parsed(Value),
    TooLarge,
    Invalid,
}

fn is_json_ct(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            ct.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("application/json")
        })
}

fn parse_body_40mb(headers: &HeaderMap, bytes: &[u8]) -> BigOutcome {
    if !is_json_ct(headers) {
        return BigOutcome::Parsed(Value::Object(Map::new()));
    }
    if bytes.len() > 40 * 1024 * 1024 {
        return BigOutcome::TooLarge;
    }
    if bytes.is_empty() {
        return BigOutcome::Parsed(Value::Object(Map::new()));
    }
    match serde_json::from_slice::<Value>(bytes) {
        Ok(v) if v.is_object() => BigOutcome::Parsed(v),
        // strict:true allows arrays; they destructure to nothing useful.
        Ok(v) if v.is_array() => BigOutcome::Parsed(Value::Object(Map::new())),
        _ => BigOutcome::Invalid,
    }
}

fn owns_manabox(st: &AppState) -> bool {
    st.owns("manabox_backup") && st.db.is_some()
}

/// An authenticated ManaBox-sync POST, past the Node middleware chain.
struct SyncRequest {
    user: crate::auth::AuthUser,

    body: Value,
    include_lists: IncludeLists,
}

/// The body collector's size verdict for the bigJson stage (SB011: enum
/// over bool) — oversize JSON answers 413 only after the auth gate passed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PayloadSize {
    Within,
    Oversize,
}

/// One authenticated ManaBox-sync POST: auth gate -> bigJson(40mb) parse ->
/// `includeLists !== false` switch. Err carries the exact Node response; the
/// payload is boxed (`clippy::result_large_err`).
async fn gate_sync_request(
    st: &AppState,
    headers: &HeaderMap,
    bytes: &[u8],
    size: PayloadSize,
) -> Result<SyncRequest, Box<Response>> {
    let user = match authed(st, headers, Access::Write) {
        Ok(u) => u,
        Err(res) => return Err(Box::new(node_exact(*res).await)),
    };
    // bigJson (40mb, server.js:464) mounts AFTER the auth gate: oversize
    // JSON answers the parser's 413 only once authenticateToken passed.
    // Non-JSON content-types skip the parser entirely — empty body is the
    // equivalent (content-length was cleared with the abandoned stream).
    if size == PayloadSize::Oversize && is_json_ct(headers) {
        return Err(Box::new(json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Upload too large. Try exporting/importing in smaller batches.",
        )));
    }
    let body = match parse_body_40mb(headers, bytes) {
        BigOutcome::TooLarge => {
            return Err(Box::new(json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Upload too large. Try exporting/importing in smaller batches.",
            )))
        }
        BigOutcome::Invalid => {
            return Err(Box::new(json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error",
            )))
        }
        BigOutcome::Parsed(v) => v,
    };
    // `req.body?.includeLists !== false` — everything but literal `false`
    // (and absent) keeps lists on.
    let include_lists = if body.get("includeLists") == Some(&Value::Bool(false)) {
        IncludeLists::No
    } else {
        IncludeLists::Yes
    };
    Ok(SyncRequest {
        user,
        body,
        include_lists,
    })
}

pub async fn handle_preview(State(st): State<AppState>, req: Request) -> Response {
    if !owns_manabox(&st) {
        return crate::proxy(State(st), req).await;
    }
    if req.method() != Method::POST {
        return crate::collection_writes::unowned(st, req).await;
    }
    let (parts, bytes, oversize) = read_body(req, crate::collection_writes::BODY_MANABOX).await;
    let headers = parts.headers.clone();
    let gate = match gate_sync_request(
        &st,
        &headers,
        &bytes,
        if oversize {
            PayloadSize::Oversize
        } else {
            PayloadSize::Within
        },
    )
    .await
    {
        Ok(g) => g,
        Err(res) => return *res,
    };
    match build_plan(
        &st,
        gate.user.id,
        gate.body.get("csv").cloned().unwrap_or(Value::Null),
        gate.include_lists,
    )
    .await
    {
        BuildOutcome::BadRequest(e) => json_response(StatusCode::BAD_REQUEST, &err_body(&e)),
        BuildOutcome::ServerError(e) => {
            tracing::error!("[manabox-sync] preview {e}");
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &err_body("Could not read the ManaBox export."),
            )
        }
        BuildOutcome::Plan(plan) => {
            let md = report(&plan, ReportMode::Preview, gate.body.get("fileName"));
            let mut m = Map::new();
            m.insert("summary".into(), plan.summary.value());
            m.insert("report".into(), Value::String(md));
            json_response(StatusCode::OK, &Value::Object(m))
        }
    }
}

pub async fn handle_apply(State(st): State<AppState>, req: Request) -> Response {
    if !owns_manabox(&st) {
        return crate::proxy(State(st), req).await;
    }
    if req.method() != Method::POST {
        return crate::collection_writes::unowned(st, req).await;
    }
    let (parts, bytes, oversize) = read_body(req, crate::collection_writes::BODY_MANABOX).await;
    let headers = parts.headers.clone();
    let gate = match gate_sync_request(
        &st,
        &headers,
        &bytes,
        if oversize {
            PayloadSize::Oversize
        } else {
            PayloadSize::Within
        },
    )
    .await
    {
        Ok(g) => g,
        Err(res) => return *res,
    };
    apply_synced_plan(&st, gate, &headers).await
}

/// The apply body past the auth gate: plan build, stale-preview check, the
/// off-runtime transaction, and the response.
async fn apply_synced_plan(st: &AppState, gate: SyncRequest, headers: &HeaderMap) -> Response {
    let plan = match build_plan(
        st,
        gate.user.id,
        gate.body.get("csv").cloned().unwrap_or(Value::Null),
        gate.include_lists,
    )
    .await
    {
        BuildOutcome::BadRequest(e) => {
            return json_response(StatusCode::BAD_REQUEST, &err_body(&e))
        }
        BuildOutcome::ServerError(e) => {
            tracing::error!("[manabox-sync] apply {e}");
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &err_body("Sync failed; nothing was changed."),
            );
        }
        BuildOutcome::Plan(p) => p,
    };
    if stale_expectation(gate.body.get("expectBefore"), plan.summary.before) {
        return json_response(
            StatusCode::CONFLICT,
            &err_body("The collection changed since the preview. Preview again."),
        );
    }
    let md = report(&plan, ReportMode::Applied, gate.body.get("fileName"));
    let summary_json = serde_json::to_string(&plan.summary.value()).unwrap_or_else(|_| "{}".into());
    let Some(pool) = st.db.clone() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
    };
    // Review exec-sync M2: thousands of synchronous writes run off the runtime.
    let (plan, md) = match apply_off_runtime(pool, gate.user.id, *plan, summary_json, md).await {
        Ok(done) => done,
        Err(e) => {
            tracing::error!("[manabox-sync] apply {e}");
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &err_body("Sync failed; nothing was changed."),
            );
        }
    };
    let mut m = Map::new();
    m.insert("summary".into(), plan.summary.value());
    m.insert("report".into(), Value::String(md));
    let resp = json_response(StatusCode::OK, &Value::Object(m));
    stats::on_proxied_write(st, &Method::POST, "/api/manabox-sync/apply", headers);
    resp
}

/// Node: `req.body?.expectBefore != null && Number(expectBefore) !== before`.
/// IEEE `!=` is the exact complement of `==`, so NaN stays unequal to
/// everything (including `before`).
#[expect(
    clippy::float_cmp,
    reason = "JS !== parity: NaN must compare unequal (Node twin)"
)]
fn stale_expectation(expect_before: Option<&Value>, before: i64) -> bool {
    expect_before
        .filter(|v| !v.is_null())
        .is_some_and(|eb| js_number(eb) != before as f64)
}

/// Run the apply transaction on the blocking pool. A panic inside the
/// blocking task is resumed on the caller (Node's unhandled-rejection twin),
/// so the `JoinError` arm never becomes a plain error string. On success the
/// plan (for the response summary) and the report markdown come back.
async fn apply_off_runtime(
    pool: std::sync::Arc<crate::db::DbPool>,
    uid: i64,
    plan: Plan,
    summary_json: String,
    md: String,
) -> Result<(Plan, String), String> {
    let (applied, plan, md) = match tokio::task::spawn_blocking(move || {
        let r = match pool.get() {
            Ok(conn) => apply_plan(&conn, uid, &plan, &summary_json, &md),
            Err(e) => Err(e.to_string()),
        };
        (r, plan, md)
    })
    .await
    {
        Ok(t) => t,
        Err(e) => std::panic::resume_unwind(e.into_panic()),
    };
    applied.map(|()| (plan, md))
}

fn apply_plan(
    conn: &Connection,
    uid: i64,
    plan: &Plan,
    summary_json: &str,
    md: &str,
) -> Result<(), String> {
    let mut tx = Tx::begin(conn).map_err(|e| format!("{e:?}"))?;
    let r = (|| -> Result<(), String> {
        delete_removed_rows(conn, uid, plan)?;
        redate_kept_rows(conn, uid, plan)?;
        insert_added_rows(conn, uid, plan)?;
        create_synced_lists(conn, uid, plan)?;
        rewrite_updated_lists(conn, plan)?;
        record_sync_run(conn, uid, summary_json, md)
    })();
    match r {
        Ok(()) => {
            tx.commit().map_err(|e| format!("{e:?}"))?;
            Ok(())
        }
        Err(e) => {
            tx.rollback();
            Err(e)
        }
    }
}

fn delete_removed_rows(conn: &Connection, uid: i64, plan: &Plan) -> Result<(), String> {
    for r in &plan.coll.remove {
        conn.execute(
            "DELETE FROM collection WHERE id = ? AND user_id = ?",
            q(&[SqlValue::Integer(r.id), SqlValue::Integer(uid)]),
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn redate_kept_rows(conn: &Connection, uid: i64, plan: &Plan) -> Result<(), String> {
    for (id, d) in &plan.coll.redate {
        conn.execute(
            "UPDATE collection SET added_at = ? WHERE id = ? AND user_id = ?",
            q(&[
                SqlValue::Text(d.clone()),
                SqlValue::Integer(*id),
                SqlValue::Integer(uid),
            ]),
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn insert_added_rows(conn: &Connection, uid: i64, plan: &Plan) -> Result<(), String> {
    for a in &plan.coll.add {
        conn.execute(
            "INSERT INTO collection (user_id, card_id, quantity, condition, printing, language, purchase_price, added_at, source)
             VALUES (?, ?, 1, ?, ?, ?, ?, COALESCE(?, CURRENT_TIMESTAMP), 'manabox')",
            q(&[
                SqlValue::Integer(uid),
                SqlValue::Text(a.card_id.clone()),
                SqlValue::Text(a.condition.clone()),
                SqlValue::Text(a.printing.clone()),
                SqlValue::Text(a.language.clone()),
                a.purchase_price.map_or(SqlValue::Null, SqlValue::Real),
                a.added_at.as_ref().map_or(SqlValue::Null, |s| SqlValue::Text(s.clone())),
            ]),
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn create_synced_lists(conn: &Connection, uid: i64, plan: &Plan) -> Result<(), String> {
    for (name, cards) in &plan.lists.create {
        conn.execute(
            "INSERT INTO card_lists (user_id, name, description, source) VALUES (?, ?, 'Synced from ManaBox', 'manabox')",
            q(&[SqlValue::Integer(uid), SqlValue::Text(name.clone())]),
        )
        .map_err(|e| e.to_string())?;
        let list_id = conn.last_insert_rowid();
        insert_list_cards(conn, list_id, cards)?;
    }
    Ok(())
}

fn rewrite_updated_lists(conn: &Connection, plan: &Plan) -> Result<(), String> {
    for (id, _, cards) in &plan.lists.update {
        conn.execute(
            "DELETE FROM list_cards WHERE list_id = ?",
            q(&[SqlValue::Integer(*id)]),
        )
        .map_err(|e| e.to_string())?;
        insert_list_cards(conn, *id, cards)?;
    }
    Ok(())
}

/// Insert one list's planned cards in plan order.
fn insert_list_cards(conn: &Connection, list_id: i64, cards: &[ListEntry]) -> Result<(), String> {
    for c in cards {
        conn.execute(
            "INSERT INTO list_cards (list_id, card_id, quantity) VALUES (?, ?, ?)",
            q(&[
                SqlValue::Integer(list_id),
                SqlValue::Text(c.card_id.clone()),
                SqlValue::Integer(c.quantity),
            ]),
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn record_sync_run(
    conn: &Connection,
    uid: i64,
    summary_json: &str,
    md: &str,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO manabox_sync_runs (user_id, summary, report) VALUES (?, ?, ?)",
        q(&[
            SqlValue::Integer(uid),
            SqlValue::Text(summary_json.to_string()),
            SqlValue::Text(md.to_string()),
        ]),
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn handle_runs(State(st): State<AppState>, req: Request) -> Response {
    if !owns_manabox(&st) {
        return crate::proxy(State(st), req).await;
    }
    if req.method() != Method::GET {
        return crate::collection_writes::unowned(st, req).await;
    }
    let (parts, _body) = req.into_parts();
    let headers = parts.headers;
    let user = match authed(&st, &headers, Access::ReadOnly) {
        Ok(u) => u,
        Err(res) => return node_exact(*res).await,
    };
    let Some(Ok(conn)) = st.db.as_ref().map(|p| p.get()) else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT id, created_at, summary FROM manabox_sync_runs WHERE user_id = ? ORDER BY id DESC LIMIT 20",
    ) else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
    };
    let params = vec![SqlValue::Integer(user.id)];
    let rows = stmt.query_map(q(&params), |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    });
    let out: Vec<Value> = match rows {
        Ok(rows) => {
            let mut v = Vec::new();
            for row in rows {
                let Ok((id, created_at, summary)) = row else {
                    return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
                };
                // JSON.parse(r.summary) — Node throws on bad JSON (unhandled
                // rejection); the port answers the global handler's 500.
                // A NULL column is JSON.parse(null) -> null in Node, so the
                // text defaults to "null", not "".
                let Ok(parsed) =
                    serde_json::from_str::<Value>(&summary.unwrap_or_else(|| "null".into()))
                else {
                    return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
                };
                let mut m = Map::new();
                m.insert("id".into(), Value::from(id));
                m.insert(
                    "created_at".into(),
                    created_at.map_or(Value::Null, Value::String),
                );
                m.insert("summary".into(), parsed);
                v.push(Value::Object(m));
            }
            v
        }
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error"),
    };
    json_response(StatusCode::OK, &Value::Array(out))
}

pub async fn handle_report(
    State(st): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    if !owns_manabox(&st) {
        return crate::proxy(State(st), req).await;
    }
    if req.method() != Method::GET {
        return crate::collection_writes::unowned(st, req).await;
    }
    let (parts, _body) = req.into_parts();
    let headers = parts.headers;
    let user = match authed(&st, &headers, Access::ReadOnly) {
        Ok(u) => u,
        Err(res) => return node_exact(*res).await,
    };
    let Some(Ok(conn)) = st.db.as_ref().map(|p| p.get()) else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
    };
    // Node binds req.params.id as TEXT; SQLite applies INTEGER affinity to
    // the column comparison, matching this exactly.
    let got: Option<String> = conn
        .query_row(
            "SELECT report FROM manabox_sync_runs WHERE id = ? AND user_id = ?",
            q(&[SqlValue::Text(id.clone()), SqlValue::Integer(user.id)]),
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten();
    let Some(report) = got else {
        return json_response(StatusCode::NOT_FOUND, &err_body("Not found"));
    };
    // res.type('text/markdown').set(Content-Disposition).send(string):
    // 'text/markdown; charset=utf-8' + attachment filename over the raw text.
    let name = format!("manabox-sync-{id}.md");
    let cd = format!("attachment; filename=\"{name}\"");
    let mut resp = (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/markdown; charset=utf-8"),
        )],
        axum::body::Body::from(report),
    )
        .into_response();
    if let Ok(v) = HeaderValue::from_str(&cd) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    resp
}

fn err_body(msg: &str) -> Value {
    let mut m = Map::new();
    m.insert("error".into(), Value::String(msg.to_string()));
    Value::Object(m)
}
