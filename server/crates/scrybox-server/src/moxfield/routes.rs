//! Routes — port of `routes/moxfield.js` (the seven /api/moxfield endpoints).

use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use serde_json::{Map, Value};

use crate::auth::{authenticate, bearer_token, ApiKeyPolicy};
use crate::cards_tags::{decode_uri_component, json_error, json_response, read_body};
use crate::collection_writes::{node_exact, parse_body, BodyOutcome};
use crate::AppState;

use super::authors::{add_author, get_status, remove_author};
use super::content::run_content_sync;
use super::decklist::sync_decklist;
use super::decks::{pull_deck_content_by_public_id, set_deck_enabled, DeckSwitch};
use super::error::{ErrKind, SyncError};
use super::scheduler::wait_in_flight;
use super::sql::{query_one, report};

const STATUS_FAILED: &str = "Failed to load Moxfield sync status";

/// `parseInt(req.params.id, 10)` — prefix parse; 'abc' → NaN → upstream the
/// NaN binds NULL, no row matches, and the not-found path answers, exactly
/// like Node passing NaN to the query.
fn js_int_param(raw: &str) -> Option<i64> {
    crate::mfx_payload::js_parse_int(Some(&Value::String(raw.to_string())))
}

fn is_not_found(msg: &str) -> bool {
    msg.to_lowercase().contains("not found")
}

fn err_body(msg: &str) -> Value {
    Value::Object(report([("error", Value::String(msg.to_string()))]))
}

fn err_detail_body(msg: &str, detail: &str) -> Value {
    Value::Object(report([
        ("error", Value::String(msg.to_string())),
        ("detail", Value::String(detail.to_string())),
    ]))
}

/// `MoxfieldError` status → 404 for an upstream 404, else 502.
fn mox_response(status: u16, err: &SyncError) -> Response {
    let code = if status == 404 {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::BAD_GATEWAY
    };
    json_response(code, &err_body(&err.message))
}

#[expect(
    clippy::result_large_err,
    reason = "route-edge error type: the Err is the ready auth Response"
)]
fn auth_gate(st: &AppState, headers: &HeaderMap, policy: ApiKeyPolicy) -> Result<i64, Response> {
    let pool = st.db.as_ref().ok_or_else(|| {
        json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &err_body("Internal Server Error"),
        )
    })?;
    let token = bearer_token(headers).map(ToString::to_string);
    let auth = authenticate(pool, token.as_deref(), policy)?;
    // statsCache.invalidateOnWrite twin: authenticated non-GET bumps the
    // user's stats gen before the handler body (REVIEW-writes L1).
    if !policy.allows_api_key() {
        crate::stats::on_native_write(st, auth.id);
    }
    Ok(auth.id)
}

/// Raw `app_settings` column values, no coercion: NULL columns answer null,
/// and 60/1 default ONLY when the row itself is missing
/// (routes/moxfield.js:19-27).
fn status_intervals(st: &AppState) -> Map<String, Value> {
    let conn = st.db.as_ref().and_then(|p| p.get().ok());
    // A read failure answers the defaults, exactly like a missing row.
    let settings = conn.and_then(|c| {
        query_one(
            &c,
            "SELECT moxfield_decklist_interval_min, moxfield_content_interval_min FROM app_settings WHERE id = 1",
            &[],
        )
        .ok()
        .flatten()
    });
    let (decklist_min, content_min) = match &settings {
        Some(s) => (
            s.get("moxfield_decklist_interval_min")
                .cloned()
                .unwrap_or(Value::from(60)),
            s.get("moxfield_content_interval_min")
                .cloned()
                .unwrap_or(Value::from(1)),
        ),
        None => (Value::from(60), Value::from(1)),
    };
    report([("decklist_min", decklist_min), ("content_min", content_min)])
}

pub async fn handle_status(State(st): State<AppState>, req: Request) -> Response {
    if req.method() != Method::GET || !st.owns("moxfield") || st.db.is_none() {
        return crate::proxy(State(st), req).await;
    }
    let (parts, _body) = req.into_parts();
    let user_id = match auth_gate(&st, &parts.headers, ApiKeyPolicy::Allowed) {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    let Some(Ok(conn)) = st.db.as_ref().map(|p| p.get()) else {
        return json_response(StatusCode::INTERNAL_SERVER_ERROR, &err_body(STATUS_FAILED));
    };
    let Ok(authors) = get_status(&conn, user_id) else {
        return json_response(StatusCode::INTERNAL_SERVER_ERROR, &err_body(STATUS_FAILED));
    };
    drop(conn);
    let intervals = status_intervals(&st);
    let body = report([
        (
            "authors",
            Value::Array(authors.into_iter().map(Value::Object).collect()),
        ),
        ("intervals", Value::Object(intervals)),
    ]);
    json_response(StatusCode::OK, &Value::Object(body))
}

/// Why a JSON write body was refused.
enum BodyReject {
    /// Oversize JSON caught while reading (the shared 413 answer).
    OversizeJson,
    /// The parser's own too-large verdict.
    TooLarge,
    Invalid,
}

impl BodyReject {
    fn into_response(self) -> Response {
        match self {
            BodyReject::OversizeJson => crate::collection_writes::too_large(),
            BodyReject::TooLarge => json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Upload too large. Try exporting/importing in smaller batches.",
            ),
            BodyReject::Invalid => {
                json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
            }
        }
    }
}

/// Read and parse a JSON write body.
async fn read_json_body(req: Request) -> Result<(HeaderMap, Value), BodyReject> {
    let (parts, bytes, oversize) = read_body(req, crate::collection_writes::BODY_NORMAL).await;
    if oversize && crate::collection_writes::is_json_ct(&parts.headers) {
        return Err(BodyReject::OversizeJson);
    }
    let headers = parts.headers;
    match parse_body(&headers, &bytes) {
        BodyOutcome::TooLarge => Err(BodyReject::TooLarge),
        BodyOutcome::Invalid => Err(BodyReject::Invalid),
        BodyOutcome::Parsed(v) => Ok((headers, v)),
    }
}

/// routes/moxfield.js:42-49 — `MoxfieldError` OR /Moxfield has no user/ →
/// 404, then /Moxfield username is required/ → 400, else 500 with detail.
/// (`ALLOCATION_CONFLICT` is NOT a `MoxfieldError` — Node falls through to
/// the 500 branch for it.)
fn add_author_error(err: &SyncError) -> Response {
    if matches!(err.kind, ErrKind::Mox(_)) || err.message.contains("Moxfield has no user") {
        return json_response(StatusCode::NOT_FOUND, &err_body(&err.message));
    }
    if err.message.contains("Moxfield username is required") {
        return json_response(StatusCode::BAD_REQUEST, &err_body(&err.message));
    }
    tracing::error!("moxfield add-author failed: {}", err.message);
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        &err_detail_body("Failed to add Moxfield author", &err.message),
    )
}

pub async fn handle_add_author(State(st): State<AppState>, req: Request) -> Response {
    if req.method() != Method::POST || !st.owns("moxfield") || st.db.is_none() {
        return crate::proxy(State(st), req).await;
    }
    let (headers, body) = match read_json_body(req).await {
        Ok(parsed) => parsed,
        Err(reject) => return reject.into_response(),
    };
    let user_id = match auth_gate(&st, &headers, ApiKeyPolicy::Forbidden) {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    // req.body.username — the RAW value; addAuthor does String(username||'').
    let username = body.get("username").cloned().unwrap_or(Value::Null);
    match add_author(&st, user_id, &username).await {
        Ok(report) => json_response(StatusCode::CREATED, &Value::Object(report)),
        Err(err) => add_author_error(&err),
    }
}

pub async fn handle_delete_author(
    State(st): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    if req.method() != Method::DELETE || !st.owns("moxfield") || st.db.is_none() {
        return crate::proxy(State(st), req).await;
    }
    let (parts, _body) = req.into_parts();
    let user_id = match auth_gate(&st, &parts.headers, ApiKeyPolicy::Forbidden) {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    let err = match remove_author(&st, user_id, js_int_param(&id)).await {
        Ok(report) => return json_response(StatusCode::OK, &Value::Object(report)),
        Err(err) => err,
    };
    // routes/moxfield.js:59-62 — 409 ONLY for ALLOCATION_CONFLICT,
    // /not found/i → 404, else 500 WITHOUT detail.
    if err.kind == ErrKind::Conflict {
        return json_response(StatusCode::CONFLICT, &err_body(&err.message));
    }
    if is_not_found(&err.message) {
        return json_response(StatusCode::NOT_FOUND, &err_body(&err.message));
    }
    tracing::error!("moxfield remove-author failed: {}", err.message);
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        &err_body("Failed to remove Moxfield author"),
    )
}

/// The manual per-author sync jobs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AuthorJob {
    Decklist,
    Content,
}

impl AuthorJob {
    fn label(self) -> &'static str {
        match self {
            AuthorJob::Decklist => "decklist",
            AuthorJob::Content => "content",
        }
    }

    fn failure(self) -> &'static str {
        match self {
            AuthorJob::Decklist => "Decklist sync failed",
            AuthorJob::Content => "Content sync failed",
        }
    }
}

async fn sync_author_route(st: &AppState, req: Request, job: AuthorJob, id: &str) -> Response {
    if !st.owns("moxfield") || st.db.is_none() {
        return crate::proxy(State(st.clone()), req).await;
    }
    let (parts, _body) = req.into_parts();
    let user_id = match auth_gate(st, &parts.headers, ApiKeyPolicy::Forbidden) {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    let author_id = js_int_param(id);
    // Share the scheduler's in_flight set: wait for a running tick/boot pass
    // for this author instead of racing it (same response as Node).
    let _in_flight = match author_id {
        Some(a) => Some(wait_in_flight(a).await),
        None => None,
    };
    let result = match job {
        AuthorJob::Decklist => sync_decklist(st, author_id, Some(user_id)).await,
        AuthorJob::Content => run_content_sync(st, author_id, Some(user_id)).await,
    };
    let err = match result {
        Ok(report) => return json_response(StatusCode::OK, &Value::Object(report)),
        Err(err) => err,
    };
    // routes/moxfield.js:72-78/87-93 — /not found/i first, then
    // MoxfieldError (404 → 404 else 502), then 500 + detail.
    if is_not_found(&err.message) {
        return json_response(StatusCode::NOT_FOUND, &err_body(&err.message));
    }
    if let ErrKind::Mox(status) = err.kind {
        return mox_response(status, &err);
    }
    tracing::error!("moxfield {} sync failed: {}", job.label(), err.message);
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        &err_detail_body(job.failure(), &err.message),
    )
}

pub async fn handle_sync_decklist(
    State(st): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    if req.method() != Method::POST {
        return crate::proxy(State(st), req).await;
    }
    sync_author_route(&st, req, AuthorJob::Decklist, &id).await
}

pub async fn handle_sync_contents(
    State(st): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    if req.method() != Method::POST {
        return crate::proxy(State(st), req).await;
    }
    sync_author_route(&st, req, AuthorJob::Content, &id).await
}

pub async fn handle_deck_sync(
    State(st): State<AppState>,
    Path(public_id): Path<String>,
    req: Request,
) -> Response {
    if req.method() != Method::POST || !st.owns("moxfield") || st.db.is_none() {
        return crate::proxy(State(st), req).await;
    }
    let Some(public_id) = decode_uri_component(&public_id) else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
    };
    let (parts, _body) = req.into_parts();
    let user_id = match auth_gate(&st, &parts.headers, ApiKeyPolicy::Forbidden) {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    let err = match pull_deck_content_by_public_id(&st, user_id, &public_id).await {
        Ok(report) => return json_response(StatusCode::OK, &Value::Object(report)),
        Err(err) => err,
    };
    // routes/moxfield.js:103-111 — 409 ONLY for ALLOCATION_CONFLICT;
    // /not found|not tracked/i → 404; MoxfieldError 404→404 else 502.
    if err.kind == ErrKind::Conflict {
        return json_response(StatusCode::CONFLICT, &err_body(&err.message));
    }
    let lower = err.message.to_lowercase();
    if lower.contains("not found") || lower.contains("not tracked") {
        return json_response(StatusCode::NOT_FOUND, &err_body(&err.message));
    }
    if let ErrKind::Mox(status) = err.kind {
        return mox_response(status, &err);
    }
    tracing::error!("moxfield deck sync failed: {}", err.message);
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        &err_detail_body("Deck sync failed", &err.message),
    )
}

/// routes/moxfield.js:123-126 — 409 ONLY for `ALLOCATION_CONFLICT`;
/// /not found/i → 404; else 500 + detail (no `MoxfieldError` branch).
fn deck_update_error(err: &SyncError) -> Response {
    if err.kind == ErrKind::Conflict {
        return json_response(StatusCode::CONFLICT, &err_body(&err.message));
    }
    if is_not_found(&err.message) {
        return json_response(StatusCode::NOT_FOUND, &err_body(&err.message));
    }
    tracing::error!("moxfield deck update failed: {}", err.message);
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        &err_detail_body("Failed to update Moxfield deck", &err.message),
    )
}

pub async fn handle_deck_update(
    State(st): State<AppState>,
    Path(public_id): Path<String>,
    req: Request,
) -> Response {
    if req.method() != Method::PUT || !st.owns("moxfield") || st.db.is_none() {
        return crate::proxy(State(st), req).await;
    }
    let (headers, body) = match read_json_body(req).await {
        Ok(parsed) => parsed,
        Err(reject) => return reject.into_response(),
    };
    // `const enabled = req.body.enabled === true;` — strict boolean true.
    let switch = DeckSwitch::from(body.get("enabled") == Some(&Value::Bool(true)));
    let Some(public_id) = decode_uri_component(&public_id) else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
    };
    let user_id = match auth_gate(&st, &headers, ApiKeyPolicy::Forbidden) {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    match set_deck_enabled(&st, user_id, &public_id, switch).await {
        Ok(report) => json_response(StatusCode::OK, &Value::Object(report)),
        Err(err) => deck_update_error(&err),
    }
}
