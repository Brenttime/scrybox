//! Port of the ADMIN USERS group from `backend/src/routes/admin.js`
//! (Lane A iter-40, `RUST_ROUTES=admin_users`):
//!   GET    /api/admin/users
//!   POST   /api/admin/users
//!   PUT    /api/admin/users/:id
//!   DELETE /api/admin/users/:id
//! The rest of admin.js (seed-cards, catalogs, models) is Lane B's unit-4
//! surface and stays proxied; so do DELETE /api/admin/users/:id siblings on
//! other methods (POST /users/:id is not routed in Express — the catch-all
//! proxy answers it exactly like Node's 404).
//!
//! Middleware order mirrored from server.js + admin.js:17:
//!   body-parser (normalJson, 1 MiB, strict) — BEFORE authentication, so a
//!   malformed-JSON POST answers the generic 500 / oversize a 413 with no
//!   token at all; then authenticateToken; then the router-level
//!   requireAdmin twin (`settings::admin_gate`); then handler. (Node's
//!   statsCache.invalidateOnWrite sits on the bare '/api' mounts, BELOW
//!   server.js's '/api/admin' mount — it never sees admin-surface writes;
//!   the Rust `on_native_write` call is hygiene-only, see `authorize()`.)
//!
//! Deliberate deviations (same rulings as the settings/lists ports):
//! - non-string username/password in POST and PUT reach a `TypeError` in
//!   Node's async handler — an unhandled rejection there is fatal on Node
//!   22 (crash, no HTTP answer). The Rust twin never dies: PUT answers the
//!   route-catch 500 ('Failed to update user'), POST the generic 500.
//!   Such bodies cannot appear in a live parity run.
//! - non-JSON content-type POST/PUT: body-parser leaves req.body undefined
//!   and Node's destructuring dies; the port treats it as `{}` (the
//!   `collection_writes::parse_body` convention).
//! - Node's DELETE /users/:id runs on a dedicated connection with
//!   PRAGMA `foreign_keys` = ON (db.js:154), so dropping the user CASCADES
//!   their decks + `deck_cards`. The Rust twin sets the same pragma for the
//!   transaction and restores OFF before the pooled connection returns.
//!
//! Value-level pins:
//! - GET per-user stats SQL runs VERBATIM (`card_cache` join, `is_proxy` zero,
//!   Holofoil/Normal price ladder, ELSE `price_trend`) — identical SQL,
//!   identical doubles both sides; only the JS `||` folds and
//!   `parseFloat((v||0).toFixed(2))` need twins (`collection_writes`' value
//!   helpers + `stats::js_fixed_parsed`).
//! - GET key order: SELECT order (id, username, role, `share_enabled`,
//!   `created_at`) then `total_cards`, `unique_cards`, `total_value` — the Node
//!   spread `{...u, total_cards, unique_cards, total_value}` order.
//! - POST hash = db.hashPassword (PBKDF2 210000:hex-salt:hex, sha512,
//!   `auth_support::hash_password`) and `share_token` = randomBytes(16).hex
//!   (`auth_support::random_hex(16)`); neither value is in any response, so
//!   parity asserts shape + persistence (login with the created password).
//! - PUT gates are `!== undefined` — an explicit null RUNS the arm
//!   (null.length `TypeError` → route-catch 500 'Failed to update user';
//!   a number's .length is undefined, skips the <8 gate, then pbkdf2Sync
//!   throws on the non-string — same 500).
//! - PUT commits the password arm BEFORE the role arm validates: a 400
//!   'Invalid role' leaves the new password committed (separate autocommit
//!   db.runs, no transaction).
//! - DELETE self-check uses parseInt(id,10) (prefix parse: '2abc' === 2)
//!   and runs BEFORE the try, but it is a plain response, not a throw.

use axum::extract::{Path, Request, State};
use axum::http::header::HeaderMap;
use axum::http::Method;
use axum::http::StatusCode;
use axum::response::Response;
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value};

use crate::auth;
use crate::auth_support::{hash_password, random_hex};
use crate::collection_writes::{
    alloc_lock, get_row_map, internal_error, js_falsy, js_parse_int_v, js_to_string, json_error,
    json_response, parse_body, rebuild, too_large, BodyOutcome,
};
use crate::db::{DbPool, PooledConn};
use crate::decks_reads::{js_trim, rows_map};
use crate::settings::{admin_gate, authenticate_async};
use crate::stats::js_fixed_parsed;
use crate::AppState;

// ---------------------------------------------------------------------------
// Router entries
// ---------------------------------------------------------------------------

/// `/api/admin/users` — GET list + POST create; every other method rides the
/// catch-all proxy (never a local 404/405).
pub async fn route_users(State(st): State<AppState>, req: Request) -> Response {
    match req.method().clone() {
        Method::GET => handle_get(State(st), req).await,
        Method::POST => handle_post(State(st), req).await,
        _ => crate::collection_writes::unowned(st, req).await,
    }
}

/// `/api/admin/users/:id` — PUT update + DELETE delete; other methods proxy.
pub async fn route_user(
    State(st): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    match req.method().clone() {
        Method::PUT => handle_put(State(st), id, req).await,
        Method::DELETE => handle_delete(State(st), id, req).await,
        _ => crate::collection_writes::unowned(st, req).await,
    }
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// JS `String#length` counts UTF-16 code units (the auth port's rule).
fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `x || 0` for the two integer aggregates (0/NaN/Null fold to plain 0).
fn or_zero(v: Option<&Value>) -> Value {
    if let Some(Value::Number(n)) = v {
        if let Some(f) = n.as_f64() {
            if f != 0.0 && f.is_finite() {
                return Value::Number(n.clone());
            }
        }
    }
    Value::from(0)
}

/// `get_row_map`'s `WriteError` inside the DELETE transaction closure: Sql
/// variants keep their cause; Bind is unreachable here (all binds scalar).
fn werr(e: crate::collection_writes::WriteError) -> rusqlite::Error {
    match e {
        crate::collection_writes::WriteError::Sql(x) => x,
        crate::collection_writes::WriteError::Bind => rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_MISUSE),
            Some("bind".into()),
        ),
    }
}

fn fail(context: &str, status: StatusCode, msg: &str) -> Response {
    tracing::error!("admin_users {context}");
    json_error(status, msg)
}

/// Node: authenticateToken → (invalidateOnWrite never runs for admin:
/// server.js mounts '/api/admin' above the /api gate) → requireAdmin.
/// `api_key_policy` is [`auth::ApiKeyPolicy`] (enum-over-bool, SB011):
/// `Forbidden` makes API-key writes reject with the 403 read-only answer
/// BEFORE any bump. The bump below is Rust-side cache hygiene only — stats
/// bodies depend solely on (user, `data_revision`), none of these four
/// routes touch the requester's collection, so it can never change a byte
/// parity compares.
///
/// The positional 6-argument shape (including the unused `_method`/`_path`
/// parity-context arguments) is fixed by the out-of-lane caller
/// `seed_cards::handle_seed` at its call site; TODO(#194) tracks moving all
/// callers onto a shared params struct in one cross-lane diff.
#[expect(
    clippy::result_large_err,
    reason = "Response is the shared route error shape callers return verbatim; boxing would force a deref at every call site"
)]
pub(crate) async fn authorize(
    st: &AppState,
    pool: &std::sync::Arc<DbPool>,
    headers: &HeaderMap,
    _method: &Method,
    api_key_policy: impl Into<auth::ApiKeyPolicy>,
    _path: &str,
) -> Result<auth::AuthUser, Response> {
    let policy = api_key_policy.into();
    let api_key_allowed = policy.allows_api_key();
    let user = authenticate_async(pool, headers, api_key_allowed).await?;
    if !api_key_allowed {
        // invalidateOnWrite twin: synchronous (a client reading /api/stats
        // right after its admin write lands must see fresh numbers).
        crate::stats::on_native_write(st, user.id);
    }
    if let Some(res) = admin_gate(&user) {
        return Err(res);
    }
    Ok(user)
}

// ---------------------------------------------------------------------------
// GET /api/admin/users — admin.js:122
// ---------------------------------------------------------------------------

const USERS_SQL: &str =
    "SELECT id, username, role, share_enabled, created_at FROM users ORDER BY username ASC";
/// Verbatim from admin.js (only whitespace normalised): the CASE ladder
/// zeroes proxies, prefers the printing-matched price when > 0, else falls
/// through to `price_trend`. Same SQL both sides ⇒ same doubles.
const STATS_SQL: &str = "SELECT COUNT(c.id) as unique_cards, SUM(c.quantity) as total_cards,\n          SUM(c.quantity * CASE\n            WHEN COALESCE(c.is_proxy, 0) = 1 THEN 0\n            WHEN c.printing = 'Holofoil' AND cc.price_holofoil IS NOT NULL AND cc.price_holofoil > 0 THEN cc.price_holofoil\n            WHEN c.printing = 'Normal' AND cc.price_normal IS NOT NULL AND cc.price_normal > 0 THEN cc.price_normal\n            ELSE cc.price_trend\n          END) as total_value\n        FROM collection c\n        JOIN card_cache cc ON c.card_id = cc.id\n        WHERE c.user_id = ?";

async fn handle_get(State(st): State<AppState>, req: Request) -> Response {
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st), req).await;
    };
    let headers = req.headers().clone();
    let method = req.method().clone();
    drop(req);
    let user = match authorize(
        &st,
        &pool,
        &headers,
        &method,
        auth::ApiKeyPolicy::Allowed,
        "/api/admin/users",
    )
    .await
    {
        Ok(u) => u,
        Err(res) => return res,
    };
    let _ = &user; // GET does not branch on identity beyond the gate
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "admin_users GET pool");
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to retrieve users list",
            );
        }
    };
    let users = match rows_map(&conn, USERS_SQL, &[]) {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = %e, "admin_users GET users query");
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to retrieve users list",
            );
        }
    };
    // Every per-row failure answer is the same 500 body, so the merge
    // helper signals failure with None and the message lives here.
    let Some(out) = user_list_rows(&conn, users) else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to retrieve users list",
        );
    };
    json_response(StatusCode::OK, &Value::Array(out))
}

/// The per-user list rows: SELECT row plus stats merge, Node's
/// `stats.x || 0` defensiveness. `None` mirrors the route's single 500
/// answer for a stats-query failure.
fn user_list_rows(
    conn: &rusqlite::Connection,
    users: Vec<Map<String, Value>>,
) -> Option<Vec<Value>> {
    let mut out: Vec<Value> = Vec::with_capacity(users.len());
    for u in users {
        let uid = match u.get("id") {
            Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
            other => js_to_string(other).parse::<i64>().unwrap_or(0),
        };
        let stats = match get_row_map(conn, STATS_SQL, &[SqlValue::Integer(uid)]) {
            Ok(Some(s)) => s,
            Ok(None) => Map::new(), // COUNT always returns a row; defensive like `stats.x || 0`
            Err(e) => {
                tracing::error!(error = ?e, "admin_users GET stats query");
                return None;
            }
        };
        let mut m = u; // SELECT order: id, username, role, share_enabled, created_at
        m.insert("total_cards".into(), or_zero(stats.get("total_cards")));
        m.insert("unique_cards".into(), or_zero(stats.get("unique_cards")));
        m.insert(
            "total_value".into(),
            match stats.get("total_value") {
                Some(Value::Number(n)) => n
                    .as_f64()
                    .map_or(Value::from(0), |f| js_fixed_parsed(f, 2)),
                _ => Value::from(0),
            },
        );
        out.push(Value::Object(m));
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// POST /api/admin/users — admin.js:162
// ---------------------------------------------------------------------------

/// Validated POST body fields (admin.js destructuring + validation gates).
struct NewUserSpec {
    /// `js_trim` + `toLowerCase` applied.
    username: String,
    password: String,
    role: String,
}

/// admin.js:162 body gates: required strings, trim/length, role whitelist.
/// Err carries the exact Node response for the failed gate.
#[expect(
    clippy::result_large_err,
    reason = "Response is the shared route error shape callers return verbatim; boxing would force a deref at every call site"
)]
fn validate_new_user(body: &Value) -> Result<NewUserSpec, Response> {
    let username = body.get("username");
    let password = body.get("password");
    if js_falsy(username) || js_falsy(password) {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Username and password are required",
        ));
    }
    // Non-string username/password: Node throws a TypeError in the
    // async handler (fatal rejection). Documented divergence: a
    // plain 500 keeps the process alive.
    let Some(raw_name) = username.and_then(Value::as_str) else {
        return Err(fail(
            "POST username TypeError (divergence)",
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error",
        ));
    };
    let Some(raw_pass) = password.and_then(Value::as_str) else {
        return Err(fail(
            "POST password TypeError (divergence)",
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error",
        ));
    };
    let clean_username = js_trim(raw_name).to_lowercase();
    if js_len(&clean_username) < 3 {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Username must be at least 3 characters",
        ));
    }
    if js_len(raw_pass) < 8 {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Password must be at least 8 characters",
        ));
    }
    // Destructure default `role = 'member'` fires ONLY on undefined;
    // an explicit null stays null → fails the !== 'member' && !==
    // 'admin' pair → 400.
    let role = match body.get("role") {
        None => "member".to_string(),
        Some(Value::String(r)) if r == "member" || r == "admin" => r.clone(),
        _ => {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "Invalid role specification",
            ))
        }
    };
    Ok(NewUserSpec {
        username: clean_username,
        password: raw_pass.to_string(),
        role,
    })
}

/// Node's pre-insert existence SELECT: duplicate → 400, lookup failure is
/// the route-catch 500. Synchronous so the pooled connection is never held
/// across an await (`rusqlite::Connection` is !Send; an async fn borrowing it
/// across the PBKDF2 hop would make the handler future non-Send and axum
/// would reject it as a Handler).
#[expect(
    clippy::result_large_err,
    reason = "Response is the shared route error shape callers return verbatim; boxing would force a deref at every call site"
)]
fn username_available(conn: &rusqlite::Connection, username: &str) -> Result<(), Response> {
    const FAILED: &str = "Failed to create user";
    match get_row_map(
        conn,
        "SELECT id FROM users WHERE username = ?",
        &[SqlValue::Text(username.to_string())],
    ) {
        Ok(Some(_)) => Err(json_error(
            StatusCode::BAD_REQUEST,
            "Username is already taken",
        )),
        Ok(None) => Ok(()),
        Err(e) => {
            tracing::error!(error = ?e, "admin_users POST lookup");
            Err(json_error(StatusCode::INTERNAL_SERVER_ERROR, FAILED))
        }
    }
}

/// The expensive PBKDF2 hash, run off the connection (statement order vs
/// Node — SELECT, hash, INSERT — is kept by the caller re-acquiring the
/// connection after this await).
#[expect(
    clippy::result_large_err,
    reason = "Response is the shared route error shape callers return verbatim; boxing would force a deref at every call site"
)]
async fn hash_new_password(p: &str) -> Result<String, Response> {
    const FAILED: &str = "Failed to create user";
    let pass_for_hash = p.to_string();
    tokio::task::spawn_blocking(move || hash_password(&pass_for_hash))
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "admin_users POST hash");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, FAILED)
        })
}

/// The INSERT, on a freshly acquired pooled connection.
#[expect(
    clippy::result_large_err,
    reason = "Response is the shared route error shape callers return verbatim; boxing would force a deref at every call site"
)]
fn insert_user_row(
    conn: &rusqlite::Connection,
    spec: &NewUserSpec,
    hashed: &str,
) -> Result<(), Response> {
    const FAILED: &str = "Failed to create user";
    let share_token = random_hex(16);
    conn.execute(
        "INSERT INTO users (username, password_hash, role, share_token, share_enabled) VALUES (?, ?, ?, ?, ?)",
        rusqlite::params![spec.username, hashed, spec.role, share_token, 0],
    )
    .map(drop)
    .map_err(|e| {
        tracing::error!(error = %e, "admin_users POST insert");
        json_error(StatusCode::INTERNAL_SERVER_ERROR, FAILED)
    })
}

async fn handle_post(State(st): State<AppState>, req: Request) -> Response {
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st), req).await;
    };
    // body-parser BEFORE auth (server.js mount order).
    let (parts, bytes, oversize) =
        crate::collection_writes::read_parts(req, crate::collection_writes::BODY_NORMAL).await;
    if oversize && crate::collection_writes::is_json_ct(&parts.headers) {
        return too_large();
    }
    match parse_body(&parts.headers, &bytes) {
        BodyOutcome::TooLarge => too_large(),
        BodyOutcome::Invalid => internal_error(),
        BodyOutcome::Parsed(body) => {
            let headers = parts.headers.clone();
            let method = parts.method.clone();
            let _req2 = rebuild(parts, &bytes);
            create_user(&st, &pool, &headers, &method, &body).await
        }
    }
}

/// Acquire a pooled connection for the POST flow, answering the route-catch
/// 500 ('Failed to create user') on pool failure.
#[expect(
    clippy::result_large_err,
    reason = "Response is the shared route error shape callers return verbatim; boxing would force a deref at every call site"
)]
fn post_conn(pool: &DbPool) -> Result<PooledConn<'_>, Response> {
    pool.get().map_err(|e| {
        tracing::error!(error = %e, "admin_users POST pool");
        json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to create user")
    })
}

/// The POST create flow once the body parsed: authorize → validate gates →
/// existence SELECT → PBKDF2 → INSERT → 201. Kept out of [`handle_post`] so
/// each function stays under the size/complexity ceilings; statement order
/// and every response body match Node exactly.
async fn create_user(
    st: &AppState,
    pool: &std::sync::Arc<DbPool>,
    headers: &HeaderMap,
    method: &Method,
    body: &Value,
) -> Response {
    let gate = authorize(
        st,
        pool,
        headers,
        method,
        auth::ApiKeyPolicy::Forbidden,
        "/api/admin/users",
    )
    .await;
    if let Err(res) = gate {
        return res;
    }
    let spec = match validate_new_user(body) {
        Ok(s) => s,
        Err(res) => return res,
    };
    let conn = match post_conn(pool) {
        Ok(c) => c,
        Err(res) => return res,
    };
    // --- route try { } catch → 'Failed to create user' ---
    if let Err(res) = username_available(&conn, &spec.username) {
        return res;
    }
    // Release the connection for the ~200 ms PBKDF2 hop (Node runs
    // each statement on its own pooled connection anyway), then
    // re-acquire for the INSERT: same SELECT → hash → INSERT order.
    drop(conn);
    let hashed = match hash_new_password(&spec.password).await {
        Ok(h) => h,
        Err(res) => return res,
    };
    let conn = match post_conn(pool) {
        Ok(c) => c,
        Err(res) => return res,
    };
    if let Err(res) = insert_user_row(&conn, &spec, &hashed) {
        return res;
    }
    created_response(&spec.username)
}

/// The 201 body Node answers after a successful INSERT.
fn created_response(username: &str) -> Response {
    json_response(
        StatusCode::CREATED,
        &Value::Object(Map::from_iter([(
            "message".to_string(),
            Value::String(format!("User \"{username}\" created successfully.")),
        )])),
    )
}

// ---------------------------------------------------------------------------
// PUT /api/admin/users/:id — admin.js:201
// ---------------------------------------------------------------------------

/// PUT password arm: hash + UPDATE, committed BEFORE the role arm validates
/// (Node's separate autocommit db.runs). Errors are the route-catch 500.
/// Owns its pooled connection: the ~200 ms PBKDF2 hop must not run while
/// the caller holds one (`rusqlite::Connection` is !Send).
#[expect(
    clippy::result_large_err,
    reason = "Response is the shared route error shape callers return verbatim; boxing would force a deref at every call site"
)]
async fn apply_password_update(
    pool: &std::sync::Arc<DbPool>,
    pw: &str,
    id: &str,
) -> Result<(), Response> {
    const FAILED: &str = "Failed to update user";
    if js_len(pw) < 8 {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Password must be at least 8 characters",
        ));
    }
    let pw_owned = pw.to_string();
    let hashed = match tokio::task::spawn_blocking(move || hash_password(&pw_owned)).await {
        Ok(h) => h,
        Err(e) => {
            tracing::error!(error = %e, "admin_users PUT hash");
            return Err(json_error(StatusCode::INTERNAL_SERVER_ERROR, FAILED));
        }
    };
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "admin_users PUT pool");
            return Err(json_error(StatusCode::INTERNAL_SERVER_ERROR, FAILED));
        }
    };
    conn.execute(
        "UPDATE users SET password_hash = ? WHERE id = ?",
        rusqlite::params![hashed, id],
    )
    .map(drop)
    .map_err(|e| {
        tracing::error!(error = %e, "admin_users PUT password");
        json_error(StatusCode::INTERNAL_SERVER_ERROR, FAILED)
    })
}

/// PUT role arm: whitelist, self-demotion guard, UPDATE.
#[expect(
    clippy::result_large_err,
    reason = "Response is the shared route error shape callers return verbatim; boxing would force a deref at every call site"
)]
fn apply_role_update(
    conn: &rusqlite::Connection,
    body: &Value,
    id: &str,
    actor_id: i64,
) -> Result<(), Response> {
    const FAILED: &str = "Failed to update user";
    let role = match body.get("role") {
        Some(Value::String(r)) if r == "member" || r == "admin" => r.clone(),
        _ => return Err(json_error(StatusCode::BAD_REQUEST, "Invalid role")),
    };
    if js_parse_int_v(Some(&Value::String(id.to_string()))) == Some(actor_id) && role != "admin" {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "You cannot demote yourself from Administrator role.",
        ));
    }
    if let Err(e) = conn.execute(
        "UPDATE users SET role = ? WHERE id = ?",
        rusqlite::params![role, id],
    ) {
        tracing::error!(error = %e, "admin_users PUT role");
        return Err(json_error(StatusCode::INTERNAL_SERVER_ERROR, FAILED));
    }
    Ok(())
}

/// PUT 404 gate (`backend` admin.js route try-block): confirm the target row
/// exists. The row itself is otherwise unread by Node, so only existence
/// matters; pool exhaustion and query failures answer the route catch arm
/// (`Failed to update user`), a missing row answers 404. Returns the
/// early-reply response when the request must not proceed.
fn verify_target_user(pool: &DbPool, id: &str) -> Option<Response> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "admin_users PUT pool");
            return Some(json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to update user",
            ));
        }
    };
    match get_row_map(
        &conn,
        "SELECT id, username, role FROM users WHERE id = ?",
        &[SqlValue::Text(id.to_string())],
    ) {
        Ok(Some(_)) => None,
        Ok(None) => Some(json_error(StatusCode::NOT_FOUND, "User not found")),
        Err(e) => {
            tracing::error!(error = ?e, "admin_users PUT lookup");
            Some(json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to update user",
            ))
        }
    }
}

async fn handle_put(State(st): State<AppState>, id: String, req: Request) -> Response {
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st), req).await;
    };
    let (parts, bytes, oversize) =
        crate::collection_writes::read_parts(req, crate::collection_writes::BODY_NORMAL).await;
    if oversize && crate::collection_writes::is_json_ct(&parts.headers) {
        return too_large();
    }
    match parse_body(&parts.headers, &bytes) {
        BodyOutcome::TooLarge => too_large(),
        BodyOutcome::Invalid => internal_error(),
        BodyOutcome::Parsed(body) => {
            let headers = parts.headers.clone();
            let method = parts.method.clone();
            let _req2 = rebuild(parts, &bytes);
            let user = match authorize(&st, &pool, &headers, &method, auth::ApiKeyPolicy::Forbidden, "/api/admin/users/:id")
                .await
            {
                Ok(u) => u,
                Err(res) => return res,
            };
            // --- route try { } catch → 'Failed to update user' ---
            // The SELECT is Node's 404 gate: the row is read only to decide
            // existence; pool/lookup failures mirror the route catch arm.
            if let Some(res) = verify_target_user(&pool, &id) {
                return res;
            }
            // password !== undefined gate: an explicit null RUNS the arm.
            if let Some(pw) = body.get("password") {
                let Some(pw) = pw.as_str() else {
                    // null.length TypeError / number→pbkdf2Sync throw: both
                    // land in Node's route catch.
                    return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to update user");
                };
                // Each arm owns its pooled connection: rusqlite::Connection
                // is !Send and the arm awaits the PBKDF2 spawn_blocking hop
                // (autocommit arms anyway — Node used separate db.run calls).
                if let Err(res) = apply_password_update(&pool, pw, &id).await {
                    return res;
                }
            }
            if body.get("role").is_some() {
                let conn = match pool.get() {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::error!(error = %e, "admin_users PUT pool");
                        return json_error(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Failed to update user",
                        );
                    }
                };
                if let Err(res) = apply_role_update(&conn, &body, &id, user.id) {
                    return res;
                }
            }
            json_response(
                StatusCode::OK,
                &Value::Object(Map::from_iter([(
                    "message".to_string(),
                    Value::String("User updated successfully".to_string()),
                )])),
            )
        }
    }
}

// ---------------------------------------------------------------------------
// DELETE /api/admin/users/:id — admin.js:238
// ---------------------------------------------------------------------------

/// The transaction twin's sentinel: the 404/409/vanished cases ride out as
/// `SQLITE_CONSTRAINT` errors tagged by message.
fn tx_sentinel(tag: &str) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
        Some(tag.into()),
    )
}

/// 409 guard: a user with any checked-out deck cannot be deleted.
fn ensure_no_checkouts(
    conn: &rusqlite::Connection,
    id: &str,
    rollback: impl FnOnce(),
) -> Result<(), rusqlite::Error> {
    let checked = match get_row_map(
        conn,
        "SELECT COUNT(*) AS count FROM decks WHERE user_id = ? AND checked_out = 1",
        &[SqlValue::Text(id.to_string())],
    ) {
        Ok(Some(c)) => c,
        Ok(None) => Map::new(),
        Err(e) => {
            rollback();
            return Err(werr(e));
        }
    };
    if checked.get("count").and_then(Value::as_i64).unwrap_or(0) > 0 {
        rollback();
        return Err(tx_sentinel("409"));
    }
    Ok(())
}

/// The BEGIN IMMEDIATE transaction body (withDedicatedSqliteTransaction
/// twin): the 404/409/vanished sentinels ride out as `SQLITE_CONSTRAINT`
/// errors tagged by message; the three DELETE executes propagate with `?`.
fn delete_user_tx(conn: &rusqlite::Connection, id: &str) -> Result<String, rusqlite::Error> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let rollback = || {
        // Node's transaction helper ignores the rollback error; a second
        // ROLLBACK after an explicit one is a harmless no-op.
        if conn.execute_batch("ROLLBACK").is_err() {
            tracing::debug!("admin_users DELETE: rollback no-op (tx already closed)");
        }
    };
    let target = match get_row_map(
        conn,
        "SELECT id, username FROM users WHERE id = ?",
        &[SqlValue::Text(id.to_string())],
    ) {
        Ok(Some(t)) => t,
        Ok(None) => {
            rollback();
            return Err(tx_sentinel("404"));
        }
        Err(e) => {
            rollback();
            return Err(werr(e));
        }
    };
    let username = target
        .get("username")
        .map(|v| js_to_string(Some(v)))
        .unwrap_or_default();
    ensure_no_checkouts(conn, id, rollback)?;
    conn.execute(
        "DELETE FROM sessions WHERE user_id = ?",
        rusqlite::params![id],
    )?;
    conn.execute(
        "DELETE FROM collection WHERE user_id = ?",
        rusqlite::params![id],
    )?;
    let deleted = conn.execute("DELETE FROM users WHERE id = ?", rusqlite::params![id])?;
    if deleted != 1 {
        rollback();
        return Err(tx_sentinel("vanished"));
    }
    conn.execute_batch("COMMIT")?;
    Ok(username)
}

/// Map the transaction result (or sentinel error) to Node's responses.
fn delete_outcome(result: Result<String, rusqlite::Error>) -> Response {
    match result {
        Ok(username) => json_response(
            StatusCode::OK,
            &Value::Object(Map::from_iter([(
                "message".to_string(),
                Value::String(format!(
                    "User \"{username}\" and all their card collections have been permanently deleted."
                )),
            )])),
        ),
        Err(e) => match e {
            rusqlite::Error::SqliteFailure(_, Some(tag)) if tag == "404" => {
                json_error(StatusCode::NOT_FOUND, "User not found")
            }
            rusqlite::Error::SqliteFailure(_, Some(tag)) if tag == "409" => json_error(
                StatusCode::CONFLICT,
                "Check in all of this user's decks before deleting their account.",
            ),
            other => {
                tracing::error!(error = %other, "admin_users DELETE tx");
                json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to delete user")
            }
        },
    }
}

async fn handle_delete(State(st): State<AppState>, id: String, req: Request) -> Response {
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st), req).await;
    };
    let headers = req.headers().clone();
    let method = req.method().clone();
    drop(req);
    let user = match authorize(
        &st,
        &pool,
        &headers,
        &method,
        auth::ApiKeyPolicy::Forbidden,
        "/api/admin/users/:id",
    )
    .await
    {
        Ok(u) => u,
        Err(res) => return res,
    };
    // parseInt(id, 10) === req.user.id — prefix parse, outside the try.
    if js_parse_int_v(Some(&Value::String(id.clone()))) == Some(user.id) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "You cannot delete your own Administrator account.",
        );
    }
    let _guard = alloc_lock().lock().await;
    execute_delete_transaction(&pool, &id)
}

/// The DELETE transaction section of [`handle_delete`]: dedicated pooled
/// connection with FK pragma, the cascade-safe tx, the defensive ROLLBACK
/// and the pragma restore, then the success/500 answer.
fn execute_delete_transaction(pool: &std::sync::Arc<DbPool>, id: &str) -> Response {
    const FAILED: &str = "Failed to delete user";
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "admin_users DELETE pool");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, FAILED);
        }
    };
    // withDedicatedSqliteTransaction twin: fresh client with FK ON (db.js:154)
    // ⇒ deleting the user CASCADES their decks/deck_cards (the sessions and
    // collection deletes Node runs explicitly are then double-safety). The
    // pragma is restored before the pooled connection returns to the pool.
    if conn.execute_batch("PRAGMA foreign_keys = ON;").is_err() {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, FAILED);
    }
    let result = delete_user_tx(&conn, id);
    restore_after_delete_tx(&conn, result)
}

/// Post-transaction hygiene for [`execute_delete_transaction`] (kept separate
/// to keep each function small): the defensive ROLLBACK Node's
/// withDedicatedSqliteTransaction runs in its catch, then the pragma
/// restore.
// The three DELETE executes inside the tx propagate with `?` and cannot
// call rollback() at the site. A RAISE(ABORT) trigger (or any statement
// error) aborts just THAT statement — the BEGIN IMMEDIATE transaction
// stays open — and returning that pooled connection to the r2d2 pool
// while it still holds the WAL write lock deadlocks every later writer
// (the printing-identity e2e "SQLITE_BUSY flake" was this, not a race).
// An extra ROLLBACK when a path already rolled back is a harmless no-op
// error, swallowed like the others.
fn restore_after_delete_tx(
    conn: &rusqlite::Connection,
    result: Result<String, rusqlite::Error>,
) -> Response {
    if result.is_err() && conn.execute_batch("ROLLBACK").is_err() {
        tracing::debug!("admin_users DELETE: post-tx rollback no-op (tx already closed)");
    }
    if conn.execute_batch("PRAGMA foreign_keys = OFF;").is_err() {
        tracing::debug!("admin_users DELETE: pragma restore failed");
    }
    delete_outcome(result)
}
