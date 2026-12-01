//! Native port of `backend/src/routes/auth.js` (+ middleware/auth.js
//! authLimiter / authenticateToken, utils/authHelpers.js, utils/oidc.js).
//! Mounted under the `auth` name in `RUST_ROUTES`; unmatched `methods/paths`
//! under /api/auth proxy to Node so its 404 pages stay canonical.
//!
//! Every route was written against the actual routes/auth.js source and
//! probed against :3312 (iter 20):
//! - every JSON response carries the Express default weak body `ETag`
//!   (`collection::body_etag`) + `Content-Type` `application/json; charset=utf-8`;
//! - the GLOBAL express.json (1 mb, strict) runs before every route, so an
//!   unparseable `application/json` body answers the generic error
//!   handler's 500 `{"error":"Internal server error"}` (body-parser's own
//!   400 is not special-cased by server.js) and an oversized one answers
//!   the 413 `Upload too large...` — both reproduced here, on unknown
//!   sub-paths too, because the global parser runs before the router;
//! - authLimiter (20/15min, shared bucket per IP) covers ONLY
//!   login/register/bootstrap/oidc-login/oidc-callback — api-key and
//!   settings have no limiter in Node;
//! - helmet/CORS headers are NOT emitted here, matching the already-merged
//!   `collection/search/stats` ports — deferred "static/TLS/headers" group.
//! - this is the FIRST Rust code that writes the shared DB (sessions/users/
//!   settings). WAL + `busy_timeout` serialise against Node the same way two
//!   Node writers would.

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::{ConnectInfo, FromRequest, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use http_body_util::BodyExt;
use rusqlite::types::Value as SqlValue;
use serde_json::{json, Map, Value};

use crate::auth::{bearer_token, AuthUser};
use crate::auth_support::{form_urlencode, hash_password, random_hex, verify_password_checked};
use crate::db::DbPool;
use crate::ip_limit::client_ip_key;
use crate::oidc;
use crate::{proxy, AppState};

// ---------------------------------------------------------------------------
// Response helpers
// ---------------------------------------------------------------------------

use crate::util::{json_error_express as json_error, json_response};

fn redirect(status: StatusCode, location: &str) -> Response {
    (
        status,
        [(
            header::LOCATION,
            HeaderValue::from_str(location).unwrap_or_else(|_| HeaderValue::from_static("/")),
        )],
    )
        .into_response()
}

/// JS truthiness for JSON values (Node's `password.length < 8`,
/// `share_enabled ? 1 : 0`, `regenerate_share_token`, `!current_password`
/// all test JS truthiness of whatever JSON arrived).
fn js_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::Bool(true) | Value::Array(_) | Value::Object(_)) => true,
        Some(Value::Number(n)) => n.as_f64().is_none_or(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
    }
}

// ---------------------------------------------------------------------------
// Body parsing (global express.json 1 mb + strict, mirroring Node's ladder)
// ---------------------------------------------------------------------------

enum BodyOutcome {
    Parsed(Value),
    /// entity.parse.failed (malformed / non-object JSON) → global 500.
    Invalid,
    /// entity.too.large → 413 with the export/import message.
    TooLarge,
}

fn is_json_ct(headers: &HeaderMap) -> bool {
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

async fn read_body(headers: &HeaderMap, body: Body) -> BodyOutcome {
    if !is_json_ct(headers) {
        return BodyOutcome::Parsed(Value::Object(Map::new()));
    }
    let collected = http_body_util::Limited::new(body, 1024 * 1024)
        .collect()
        .await;
    let bytes = match collected {
        Ok(c) => c.to_bytes(),
        Err(_) => return BodyOutcome::TooLarge,
    };
    if bytes.is_empty() {
        return BodyOutcome::Parsed(Value::Object(Map::new()));
    }
    let parsed = match serde_json::from_slice::<Value>(&bytes) {
        // express.json({strict:true}): only objects/arrays are legal
        // top-level values; anything else is entity.parse.failed → the
        // global 500. An array destructures to an empty body object.
        Ok(v) if v.is_object() => v,
        Ok(v) if v.is_array() => Value::Object(Map::new()),
        _ => return BodyOutcome::Invalid,
    };
    BodyOutcome::Parsed(parsed)
}

fn body_str<'a>(body: &'a Value, key: &str) -> Option<&'a str> {
    body.get(key).and_then(Value::as_str)
}

// ---------------------------------------------------------------------------
// Session helpers (utils/authHelpers.js)
// ---------------------------------------------------------------------------

/// `new Date(+7d).toISOString().slice(0,19).replace('T',' ')` — UTC civil
/// time formatted YYYY-MM-DD HH:MM:SS. (pub for parity tests.)
pub fn session_expiry_str(now_ms: u64) -> String {
    let secs = now_ms / 1000 + 7 * 24 * 3600;
    let days = secs.div_euclid(86_400) as i64;
    let rem = secs.rem_euclid(86_400) as u32;
    // Howard Hinnant's civil_from_days, inlined for this single caller.
    let epoch_days = days + 719_468;
    let era = if epoch_days >= 0 {
        epoch_days
    } else {
        epoch_days - 146_096
    } / 146_097;
    let day_of_era = (epoch_days - era * 146_097) as u64;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era as i64 + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_phase = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_phase + 2) / 5 + 1;
    let month = if month_phase < 10 {
        month_phase + 3
    } else {
        month_phase - 9
    };
    if month <= 2 {
        year += 1;
    }
    let (hour, minute, second) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

use crate::util::now_ms_u64 as now_ms;

/// `generateSession`: 32 random bytes hex, 7-day expiry, INSERT.
async fn generate_session(
    pool: &std::sync::Arc<DbPool>,
    user_id: i64,
) -> Result<String, rusqlite::Error> {
    let token = random_hex(32);
    let expires = session_expiry_str(now_ms());
    let conn = pool.get_async().await?;
    conn.execute(
        "INSERT INTO sessions (token, user_id, expires_at) VALUES (?1, ?2, ?3)",
        rusqlite::params![token, user_id, expires],
    )?;
    Ok(token)
}

async fn user_count(pool: &std::sync::Arc<DbPool>) -> Result<i64, rusqlite::Error> {
    let conn = pool.get_async().await?;
    let mut stmt = conn.prepare_cached("SELECT COUNT(*) count FROM users")?;
    let mut rows = stmt.query([])?;
    match rows.next()? {
        Some(r) => Ok(r.get::<_, i64>(0)?),
        None => Ok(0),
    }
}

/// Node reads `ALLOW_REGISTRATION` once at module load; env vars are fixed
/// per process in production, and tests need per-test control, so this
/// reads live — same observable behaviour in every real deployment.
fn registration_enabled() -> bool {
    std::env::var("ALLOW_REGISTRATION").is_ok_and(|v| v == "true")
}

// ---------------------------------------------------------------------------
// Router entry
// ---------------------------------------------------------------------------

const KNOWN: &[(&str, &str)] = &[
    ("GET", "/api/auth/config"),
    ("GET", "/api/auth/me"),
    ("POST", "/api/auth/register"),
    ("POST", "/api/auth/bootstrap"),
    ("POST", "/api/auth/login"),
    ("POST", "/api/auth/logout"),
    ("POST", "/api/auth/api-key"),
    ("DELETE", "/api/auth/api-key"),
    ("PUT", "/api/auth/settings"),
    ("GET", "/api/auth/oidc/login"),
    ("GET", "/api/auth/oidc/callback"),
];

/// The single `authLimiter` instance in middleware/auth.js is mounted on
/// exactly these routes (NOT api-key/settings — verified against source).
const LIMITED: &[(&str, &str)] = &[
    ("POST", "/api/auth/login"),
    ("POST", "/api/auth/register"),
    ("POST", "/api/auth/bootstrap"),
    ("GET", "/api/auth/oidc/login"),
    ("GET", "/api/auth/oidc/callback"),
];

/// Rebuild the original request (method, uri, headers, peer extension) for
/// proxying to Node with an empty body.
fn rebuild_proxy_request(
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    peer: SocketAddr,
) -> axum::http::Request<Body> {
    let mut req = axum::http::Request::builder()
        .method(method.clone())
        .uri(uri.clone())
        .body(Body::empty())
        .unwrap_or_default();
    *req.headers_mut() = headers.clone();
    req.extensions_mut().insert(ConnectInfo(peer));
    req
}

/// Rate-limit headers the shared `authLimiter` middleware sets on every
/// limited response (Node sets them via `rateLimit({ ... })` regardless of
/// the route outcome).
fn add_limit_headers(verdict: Option<&crate::ip_limit::Verdict>, res: Response) -> Response {
    let Some(v) = verdict else {
        return res;
    };
    let mut res = res;
    let h = res.headers_mut();
    h.insert("ratelimit-policy", HeaderValue::from_static("20;w=900"));
    h.insert("ratelimit-limit", HeaderValue::from_static("20"));
    // INFALLIBLE: u32/u64 to_string() is ASCII digits, always a valid header value
    h.insert(
        "ratelimit-remaining",
        HeaderValue::from_str(&v.remaining.to_string()).expect("numeric header value"),
    );
    // INFALLIBLE: u32/u64 to_string() is ASCII digits, always a valid header value
    h.insert(
        "ratelimit-reset",
        HeaderValue::from_str(&v.reset_secs.to_string()).expect("numeric header value"),
    );
    if v.blocked {
        // INFALLIBLE: u32/u64 to_string() is ASCII digits, always a valid header value
        h.insert(
            "retry-after",
            HeaderValue::from_str(&v.reset_secs.to_string()).expect("numeric header value"),
        );
    }
    res
}

/// The native-handled routes, pre-validated from a `(method, path)` key.
/// KNOWN above and `Route::parse` are maintained together; a drift degrades
/// to the Node proxy (with an error log) instead of a panic.
#[derive(Clone, Copy, Debug)]
enum Route {
    Config,
    Me,
    Register,
    Bootstrap,
    Login,
    Logout,
    ApiKeyPost,
    ApiKeyDelete,
    Settings,
    OidcLogin,
    OidcCallback,
}

impl Route {
    fn parse(method: &str, path: &str) -> Option<Route> {
        match (method, path) {
            ("GET", "/api/auth/config") => Some(Route::Config),
            ("GET", "/api/auth/me") => Some(Route::Me),
            ("POST", "/api/auth/register") => Some(Route::Register),
            ("POST", "/api/auth/bootstrap") => Some(Route::Bootstrap),
            ("POST", "/api/auth/login") => Some(Route::Login),
            ("POST", "/api/auth/logout") => Some(Route::Logout),
            ("POST", "/api/auth/api-key") => Some(Route::ApiKeyPost),
            ("DELETE", "/api/auth/api-key") => Some(Route::ApiKeyDelete),
            ("PUT", "/api/auth/settings") => Some(Route::Settings),
            ("GET", "/api/auth/oidc/login") => Some(Route::OidcLogin),
            ("GET", "/api/auth/oidc/callback") => Some(Route::OidcCallback),
            _ => None,
        }
    }
}

/// Everything a native handler reads off the parsed request.
struct AuthRequest<'a> {
    headers: &'a HeaderMap,
    body_val: &'a Value,
    raw_query: Option<&'a str>,
}

/// Dispatch a pre-validated route to its handler.
async fn dispatch_route(
    pool: &std::sync::Arc<DbPool>,
    route: Route,
    req: &AuthRequest<'_>,
) -> Response {
    match route {
        Route::Config => handle_config(pool).await,
        Route::Me => handle_me(pool, req.headers).await,
        Route::Register => handle_register(pool, req.body_val).await,
        Route::Bootstrap => handle_bootstrap(pool, req.body_val).await,
        Route::Login => handle_login(pool, req.body_val).await,
        Route::Logout => handle_logout(pool, req.headers).await,
        Route::ApiKeyPost => handle_api_key_post(pool, req.headers).await,
        Route::ApiKeyDelete => handle_api_key_delete(pool, req.headers).await,
        Route::Settings => handle_settings(pool, req.headers, req.body_val).await,
        Route::OidcLogin => handle_oidc_login(req.headers).await,
        Route::OidcCallback => handle_oidc_callback(pool, req.headers, req.raw_query).await,
    }
}

/// The raw request pieces `handle` reads off the wire, bundled into one
/// axum extractor so the router entry point stays a single-argument
/// handler (SB010). The lib.rs `any(auth_routes::handle)` mounts need no
/// change: `Handler` is implemented for any async fn over one extractor.
pub struct AuthIncoming {
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    peer: SocketAddr,
    body: Body,
}

impl<S> FromRequest<S> for AuthIncoming
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let method = req.method().clone();
        let uri = req.uri().clone();
        let headers = req.headers().clone();
        // Same requirement the plain `ConnectInfo` extractor carried: the
        // server runs through `into_make_service_with_connect_info`
        // (main.rs) and the parity tests attach a peer explicitly.
        let peer = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(addr)| *addr)
            .ok_or_else(|| {
                json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
            })?;
        // Body's own rejection is `Infallible`; the empty match documents
        // that instead of an unwrap.
        let body = match Body::from_request(req, state).await {
            Ok(body) => body,
            Err(never) => match never {},
        };
        Ok(Self {
            method,
            uri,
            headers,
            peer,
            body,
        })
    }
}

// axum Handler entry point: one `State` plus the bundled `AuthIncoming`
// extractor. Keeping the ladder (rate limit before dispatch, limiter
// headers on every response) in one function rather than a middleware
// chain keeps it observable; the known route table is a private `Route`
// enum (enum over string comparison).
pub async fn handle(State(st): State<AppState>, incoming: AuthIncoming) -> Response {
    let AuthIncoming {
        method,
        uri,
        headers,
        peer,
        body,
    } = incoming;
    let full_path = uri.path().to_string();
    let raw_query = uri.query().map(ToString::to_string);
    // Express 4 (strict:false) matches '/login' for '/login/' too.
    let path = full_path
        .strip_suffix('/')
        .filter(|p| !p.is_empty() && *p != "/")
        .unwrap_or(&full_path)
        .to_string();
    let key = (method.as_str(), path.as_str());
    let known = KNOWN.contains(&key);
    let limited = LIMITED.contains(&key);

    // Global express.json precedes even the limiter and Node's own 404 for
    // unknown sub-paths, so its 413/500 outrank everything below.
    let body_val: Value = match read_body(&headers, body).await {
        BodyOutcome::Parsed(v) => v,
        BodyOutcome::TooLarge => {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Upload too large. Try exporting/importing in smaller batches.",
            )
        }
        BodyOutcome::Invalid => {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
        }
    };

    if !known {
        return proxy_to_node(&st, &method, &uri, &headers, peer).await;
    }
    let Some(pool) = st.db.clone() else {
        return proxy_to_node(&st, &method, &uri, &headers, peer).await;
    };

    let verdict = limited.then(|| {
        let ipkey = client_ip_key(Some(peer.ip()), &headers, &st.trust_proxy);
        st.auth_limiter.hit(&ipkey, now_ms())
    });
    if verdict.as_ref().is_some_and(|v| v.blocked) {
        return add_limit_headers(
            verdict.as_ref(),
            json_error(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many attempts. Please try again later.",
            ),
        );
    }

    let req = AuthRequest {
        headers: &headers,
        body_val: &body_val,
        raw_query: raw_query.as_deref(),
    };
    let res = if let Some(route) = Route::parse(method.as_str(), path.as_str()) {
        dispatch_route(&pool, route, &req).await
    } else {
        // KNOWN and Route::parse are maintained together; a drift proxies to
        // Node (its own 404) rather than panicking.
        tracing::error!(%method, %path, "auth routes: KNOWN/dispatch table drift");
        proxy_to_node(&st, &method, &uri, &headers, peer).await
    };
    let res = add_limit_headers(verdict.as_ref(), res);
    apply_conditional_get(&method, &headers, res)
}

/// Hands the request back to the Node proxy, rebuilt from its parts.
async fn proxy_to_node(
    st: &AppState,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    peer: SocketAddr,
) -> Response {
    proxy(
        State(st.clone()),
        rebuild_proxy_request(method, uri, headers, peer),
    )
    .await
}

/// Express's res.send conditional-GET: on GET/HEAD 2xx with a matching
/// If-None-Match, answer 304 with the same headers and no body.
fn apply_conditional_get(method: &Method, headers: &HeaderMap, res: Response) -> Response {
    if !(method == Method::GET || method == Method::HEAD) || !res.status().is_success() {
        return res;
    }
    let Some(etag) = res
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string)
    else {
        return res;
    };
    let inm = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok());
    if !crate::collection::etag_matches(inm, &etag) {
        return res;
    }
    let mut out = Response::new(Body::empty());
    *out.status_mut() = StatusCode::NOT_MODIFIED;
    for (k, v) in res.headers() {
        if k == header::CONTENT_LENGTH {
            continue;
        }
        out.headers_mut().insert(k.clone(), v.clone());
    }
    out
}

// ---------------------------------------------------------------------------
// Handlers (byte-exact to routes/auth.js — error strings included)
// ---------------------------------------------------------------------------

async fn handle_config(pool: &std::sync::Arc<DbPool>) -> Response {
    // Node catches the count error and keeps setupRequired=false.
    let setup_required = user_count(pool).await.map_or_else(
        |e| {
            tracing::error!(error = %e, "auth config: user count failed");
            false
        },
        |c| c == 0,
    );
    json_response(
        StatusCode::OK,
        &json!({
            "registrationEnabled": registration_enabled(),
            "setupRequired": setup_required,
            "oidcEnabled": oidc::is_oidc_enabled(),
            "oidcProviderName": oidc::get_provider_name(),
        }),
    )
}

/// `res.json({ user: req.user })` — the middleware's req.user object,
/// exact key order: id, username, role, `share_token`, `share_enabled`,
/// `api_key` (|| ''), `oidc_sub` (|| null), `via_api_key`.
async fn handle_me(pool: &std::sync::Arc<DbPool>, headers: &HeaderMap) -> Response {
    let token = bearer_token(headers).map(ToString::to_string);
    match crate::auth::authenticate_async(pool, token.as_deref(), true).await {
        Ok(u) => json_response(
            StatusCode::OK,
            &json!({
                "user": {
                    "id": u.id,
                    "username": u.username,
                    "role": u.role,
                    "share_token": u.share_token,
                    "share_enabled": u.share_enabled,
                    "api_key": u.api_key.unwrap_or_default(),
                    "oidc_sub": u.oidc_sub,
                    "via_api_key": u.via_api_key,
                }
            }),
        ),
        Err(res) => res,
    }
}

/// `password.length < 8` under JS semantics (UTF-16 code units).
fn password_too_short(p: &str) -> bool {
    p.encode_utf16().count() < 8
}

/// Node's `!username || !password` guard on the JSON body.
///
/// The error `Response` is boxed (`clippy::result_large_err`): the hot Ok arm
/// stays a small slice pair.
fn require_credentials(body: &Value) -> Result<(&str, &str), Box<Response>> {
    let username = body_str(body, "username").filter(|s| !s.is_empty());
    let password = body_str(body, "password").filter(|s| !s.is_empty());
    match (username, password) {
        (Some(u), Some(p)) => Ok((u, p)),
        _ => Err(Box::new(json_error(
            StatusCode::BAD_REQUEST,
            "Username and password are required",
        ))),
    }
}

/// True when a user row with this username already exists.
async fn username_taken(
    pool: &std::sync::Arc<DbPool>,
    username: &str,
) -> Result<bool, rusqlite::Error> {
    let conn = pool.get_async().await?;
    let mut stmt = conn.prepare_cached("SELECT id FROM users WHERE username = ?1")?;
    Ok(stmt.query_row([username], |_| Ok(())).is_ok())
}

/// INSERT a fully-formed account row; returns the new user id.
async fn insert_user(
    pool: &std::sync::Arc<DbPool>,
    username: &str,
    hash: &str,
    role: &str,
    share_token: &str,
) -> Result<i64, rusqlite::Error> {
    let conn = pool.get_async().await?;
    conn.execute(
        "INSERT INTO users (username, password_hash, role, share_token, share_enabled) VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![username, hash, role, share_token, 0],
    )?;
    Ok(conn.last_insert_rowid())
}

/// `hashPassword` is CPU-heavy (~100 ms at 210k iters) — run on the blocking
/// pool; the join error is logged under `log_ctx` and surfaced as a string.
async fn hash_password_blocking(p: &str, log_ctx: &str) -> Result<String, String> {
    let p = p.to_string();
    tokio::task::spawn_blocking(move || hash_password(&p))
        .await
        .map_err(|e| {
            tracing::error!(error = %e, ctx = %log_ctx, "auth hash failed");
            e.to_string()
        })
}

fn register_500(ctx: &str, e: &dyn std::fmt::Display) -> Response {
    tracing::error!(error = %e, ctx = %ctx, "auth register");
    json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to register")
}

async fn handle_register(pool: &std::sync::Arc<DbPool>, body: &Value) -> Response {
    if !registration_enabled() {
        return json_error(
            StatusCode::FORBIDDEN,
            "Registration is disabled. Ask an administrator for an account.",
        );
    }
    let (u, p) = match require_credentials(body) {
        Ok(v) => v,
        Err(res) => return *res,
    };
    // db.js lowercases before INSERT.
    let clean = u.trim().to_lowercase();
    if clean.encode_utf16().count() < 3 {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Username must be at least 3 characters",
        );
    }
    if password_too_short(p) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Password must be at least 8 characters",
        );
    }
    match username_taken(pool, &clean).await {
        Ok(true) => return json_error(StatusCode::BAD_REQUEST, "Username is already taken"),
        Ok(false) => {}
        Err(e) => return register_500("lookup", &e),
    }
    let hash = match hash_password_blocking(p, "register").await {
        Ok(h) => h,
        Err(e) => return register_500("hash", &e),
    };
    let share_token = random_hex(16);
    let id = match insert_user(pool, &clean, &hash, "member", &share_token).await {
        Ok(id) => id,
        Err(e) => return register_500("insert", &e),
    };
    let token = match generate_session(pool, id).await {
        Ok(t) => t,
        Err(e) => return register_500("session", &e),
    };
    json_response(
        StatusCode::CREATED,
        &json!({
            "message": "Registration successful",
            "token": token,
            "user": {
                "username": clean,
                "role": "member",
                "share_token": share_token,
                "share_enabled": 0,
            }
        }),
    )
}

fn bootstrap_500(ctx: &str, e: &dyn std::fmt::Display) -> Response {
    tracing::error!(error = %e, ctx = %ctx, "auth bootstrap");
    json_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Failed to create the owner account",
    )
}

/// Hand the orphan collection rows (written before any account existed) to
/// the freshly created owner.
async fn adopt_orphan_collection_rows(
    pool: &std::sync::Arc<DbPool>,
    owner_id: i64,
) -> Result<(), rusqlite::Error> {
    let conn = pool.get_async().await?;
    conn.execute(
        "UPDATE collection SET user_id = ?1 WHERE user_id IS NULL",
        rusqlite::params![owner_id],
    )?;
    Ok(())
}

async fn handle_bootstrap(pool: &std::sync::Arc<DbPool>, body: &Value) -> Response {
    // Open by necessity until the first account exists (auth.js:167-176).
    let Some(p) = body_str(body, "password").filter(|s| !s.is_empty()) else {
        return json_error(StatusCode::BAD_REQUEST, "A password is required");
    };
    if password_too_short(p) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Password must be at least 8 characters",
        );
    }
    match user_count(pool).await {
        Ok(0) => {}
        Ok(_) => {
            return json_error(
                StatusCode::CONFLICT,
                "This instance is already set up. Log in instead.",
            )
        }
        Err(e) => return bootstrap_500("count", &e),
    }
    let hash = match hash_password_blocking(p, "bootstrap").await {
        Ok(h) => h,
        Err(e) => return bootstrap_500("hash", &e),
    };
    let share_token = random_hex(16);
    let id = match insert_user(pool, "admin", &hash, "admin", &share_token).await {
        Ok(id) => id,
        Err(e) => return bootstrap_500("insert", &e),
    };
    // Orphan rows skipped by initDb, which found no account to hand them to.
    if let Err(e) = adopt_orphan_collection_rows(pool, id).await {
        return bootstrap_500("adopt", &e);
    }
    let token = match generate_session(pool, id).await {
        Ok(t) => t,
        Err(e) => return bootstrap_500("session", &e),
    };
    json_response(
        StatusCode::CREATED,
        &json!({
            "message": "Setup complete",
            "token": token,
            "user": {
                "username": "admin",
                "role": "admin",
                "share_token": share_token,
                "share_enabled": 0,
                "api_key": "",
            }
        }),
    )
}

/// Login SELECT row: (id, username, role, `password_hash`, `share_token`,
/// `share_enabled`, `api_key`). username/role may be NULL in a hand-edited DB.
type LoginRow = (
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<String>,
);

/// Node looks the user up by the trimmed-lowercased username.
async fn find_login_row(
    pool: &std::sync::Arc<DbPool>,
    username: &str,
) -> Result<Option<LoginRow>, rusqlite::Error> {
    let conn = pool.get_async().await?;
    let mut stmt = conn.prepare_cached(
        "SELECT id, username, role, password_hash, share_token, share_enabled, api_key FROM users WHERE username = ?1",
    )?;
    let mut rows = stmt.query([username])?;
    // username/role may be NULL in a hand-edited DB: Node serialises
    // null, so read them as Option instead of panicking.
    Ok(match rows.next()? {
        Some(r) => Some((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3).ok().flatten(),
            r.get(4).ok().flatten(),
            r.get(5).ok().flatten(),
            r.get(6).ok().flatten(),
        )),
        None => None,
    })
}

fn login_fail_401() -> Response {
    json_error(StatusCode::UNAUTHORIZED, "Invalid username or password")
}

fn login_500(ctx: &str, e: &dyn std::fmt::Display) -> Response {
    tracing::error!(error = %e, ctx = %ctx, "auth login");
    json_error(StatusCode::INTERNAL_SERVER_ERROR, "Login failed")
}

async fn handle_login(pool: &std::sync::Arc<DbPool>, body: &Value) -> Response {
    let (u, p) = match require_credentials(body) {
        Ok(v) => v,
        Err(res) => return *res,
    };
    let clean = u.trim().to_lowercase();
    let row = match find_login_row(pool, &clean).await {
        Ok(r) => r,
        Err(e) => return login_500("query", &e),
    };
    let Some((id, uname, role, stored_hash, share_token, share_enabled, api_key)) = row else {
        return login_fail_401();
    };
    let ok = tokio::task::spawn_blocking({
        let p = p.to_string();
        let h = stored_hash.clone().unwrap_or_default();
        move || verify_password_checked(&p, &h)
    })
    .await
    .unwrap_or(Ok(false));
    let Ok(ok) = ok else {
        return login_500("verify", &"pbkdf2 rejected stored iteration count");
    };
    if !ok {
        return login_fail_401();
    }
    let token = match generate_session(pool, id).await {
        Ok(t) => t,
        Err(e) => return login_500("session", &e),
    };
    json_response(
        StatusCode::OK,
        &json!({
            "message": "Login successful",
            "token": token,
            "user": {
                "username": uname,
                "role": role,
                "share_token": share_token,
                "share_enabled": share_enabled,
                "api_key": api_key.unwrap_or_default(),
            }
        }),
    )
}

/// POST /logout runs authenticateToken FIRST (401 without a token) and
/// deletes the session token from the Authorization header (not the body).
async fn handle_logout(pool: &std::sync::Arc<DbPool>, headers: &HeaderMap) -> Response {
    let token = bearer_token(headers).map(ToString::to_string);
    // authenticateToken: any method reaches the handler with is_get=false
    // for logout (POST) — API-key bearer gets the read-only 403 first.
    if let Err(res) = crate::auth::authenticate_async(pool, token.as_deref(), false).await {
        return res;
    }
    let r = pool.get_async().await.and_then(|c| {
        c.execute(
            "DELETE FROM sessions WHERE token = ?1",
            rusqlite::params![token],
        )?;
        Ok(())
    });
    match r {
        Ok(()) => json_response(
            StatusCode::OK,
            &json!({ "message": "Logged out successfully" }),
        ),
        Err(e) => {
            tracing::error!(error = %e, "auth logout");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "Logout failed")
        }
    }
}

async fn handle_api_key_post(pool: &std::sync::Arc<DbPool>, headers: &HeaderMap) -> Response {
    let token = bearer_token(headers).map(ToString::to_string);
    let user = match crate::auth::authenticate_async(pool, token.as_deref(), false).await {
        Ok(u) => u,
        Err(res) => return res,
    };
    let key = format!("bnd_{}", random_hex(24));
    let r = pool.get_async().await.and_then(|c| {
        c.execute(
            "UPDATE users SET api_key = ?1 WHERE id = ?2",
            rusqlite::params![key, user.id],
        )?;
        Ok(())
    });
    match r {
        Ok(()) => json_response(StatusCode::OK, &json!({ "api_key": key })),
        Err(e) => {
            tracing::error!(error = %e, "auth api-key post");
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to create API key",
            )
        }
    }
}

async fn handle_api_key_delete(pool: &std::sync::Arc<DbPool>, headers: &HeaderMap) -> Response {
    let token = bearer_token(headers).map(ToString::to_string);
    let user = match crate::auth::authenticate_async(pool, token.as_deref(), false).await {
        Ok(u) => u,
        Err(res) => return res,
    };
    let r = pool.get_async().await.and_then(|c| {
        c.execute(
            "UPDATE users SET api_key = NULL WHERE id = ?1",
            rusqlite::params![user.id],
        )?;
        Ok(())
    });
    match r {
        Ok(()) => json_response(StatusCode::OK, &json!({ "message": "API key revoked" })),
        Err(e) => {
            tracing::error!(error = %e, "auth api-key delete");
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to revoke API key",
            )
        }
    }
}

/// Settings SELECT row: (username, role, `share_token`, `share_enabled`, `api_key`).
type SettingsRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<String>,
);

fn settings_500(ctx: &str, e: &dyn std::fmt::Display) -> Response {
    tracing::error!(error = %e, ctx = %ctx, "auth settings");
    json_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Failed to update settings",
    )
}

/// One UPDATE on the users table for the given row id.
/// One UPDATE statement on a pooled connection. Generic over owned
/// `Params` (e.g. `[rusqlite::types::Value; N]`): a `&[&dyn ToSql]` slice
/// is not `Send`, so passing one across the `get_async()` await would make
/// every caller's future non-Send and axum would reject the handler.
async fn execute_user_update<P>(
    pool: &std::sync::Arc<DbPool>,
    sql: &str,
    params: P,
) -> Result<(), rusqlite::Error>
where
    P: rusqlite::Params + Send,
{
    let conn = pool.get_async().await?;
    conn.execute(sql, params)?;
    Ok(())
}

async fn find_settings_row(
    pool: &std::sync::Arc<DbPool>,
    user_id: i64,
) -> Result<Option<SettingsRow>, rusqlite::Error> {
    let conn = pool.get_async().await?;
    let mut stmt = conn.prepare_cached(
        "SELECT username, role, share_token, share_enabled, api_key FROM users WHERE id = ?1",
    )?;
    let mut rows = stmt.query([user_id])?;
    Ok(match rows.next()? {
        Some(r) => Some((
            r.get(0)?,
            r.get(1)?,
            r.get(2).ok().flatten(),
            r.get(3).ok().flatten(),
            r.get(4).ok().flatten(),
        )),
        None => None,
    })
}

async fn current_password_hash(
    pool: &std::sync::Arc<DbPool>,
    user_id: i64,
) -> Result<Option<String>, rusqlite::Error> {
    let conn = pool.get_async().await?;
    let mut stmt = conn.prepare_cached("SELECT password_hash FROM users WHERE id = ?1")?;
    let mut rows = stmt.query([user_id])?;
    Ok(rows.next()?.map(|r| {
        r.get::<_, Option<String>>(0)
            .ok()
            .flatten()
            .unwrap_or_default()
    }))
}

/// PUT /settings password branch: re-verify the current password, then
/// replace the hash. `Err(Box<Response>)` is the fully-built failure
/// response (boxed: `clippy::result_large_err`).
async fn change_password(
    pool: &std::sync::Arc<DbPool>,
    user_id: i64,
    body: &Value,
) -> Result<(), Box<Response>> {
    let newpw = body_str(body, "password");
    let too_short = match newpw {
        // `password: null` → `null.length` throws → catch → 500.
        None if body.get("password").is_some_and(Value::is_null) => {
            return Err(Box::new(settings_500("password-null", &"null.length")));
        }
        None => true,
        Some(p) => password_too_short(p),
    };
    if too_short {
        return Err(Box::new(json_error(
            StatusCode::BAD_REQUEST,
            "Password must be at least 8 characters",
        )));
    }
    let cur = match current_password_hash(pool, user_id).await {
        Ok(Some(c)) => c,
        Ok(None) => return Err(Box::new(settings_500("no-user", &"user row vanished"))),
        Err(e) => return Err(Box::new(settings_500("query", &e))),
    };
    let ok = match body_str(body, "current_password") {
        None | Some("") => Ok(false),
        Some(cp) => {
            let cp = cp.to_string();
            tokio::task::spawn_blocking(move || verify_password_checked(&cp, &cur))
                .await
                .unwrap_or(Ok(false))
        }
    };
    let Ok(ok) = ok else {
        return Err(Box::new(settings_500(
            "verify",
            &"pbkdf2 rejected stored iteration count",
        )));
    };
    if !ok {
        return Err(Box::new(json_error(
            StatusCode::UNAUTHORIZED,
            "Current password is incorrect",
        )));
    }
    // INFALLIBLE: newpw None → too_short → 400 return above, so it is Some here
    let hash = match hash_password_blocking(
        newpw.expect("password presence validated above"),
        "settings",
    )
    .await
    {
        Ok(h) => h,
        Err(e) => return Err(Box::new(settings_500("hash", &e))),
    };
    if let Err(e) = execute_user_update(
        pool,
        "UPDATE users SET password_hash = ?1 WHERE id = ?2",
        [SqlValue::Text(hash), SqlValue::Integer(user_id)],
    )
    .await
    {
        return Err(Box::new(settings_500("update", &e)));
    }
    Ok(())
}

/// PUT /settings share flags: `share_enabled ? 1 : 0` and the optional
/// share-token regeneration. `Err(Box<Response>)` is the fully-built failure
/// response (boxed: `clippy::result_large_err`).
async fn apply_share_updates(
    pool: &std::sync::Arc<DbPool>,
    user_id: i64,
    body: &Value,
) -> Result<(), Box<Response>> {
    if body.get("share_enabled").is_some() {
        let on = i32::from(js_truthy(body.get("share_enabled")));
        if let Err(e) = execute_user_update(
            pool,
            "UPDATE users SET share_enabled = ?1 WHERE id = ?2",
            [SqlValue::Integer(i64::from(on)), SqlValue::Integer(user_id)],
        )
        .await
        {
            return Err(Box::new(settings_500("share", &e)));
        }
    }
    if js_truthy(body.get("regenerate_share_token")) {
        let newtok = random_hex(16);
        if let Err(e) = execute_user_update(
            pool,
            "UPDATE users SET share_token = ?1 WHERE id = ?2",
            [SqlValue::Text(newtok), SqlValue::Integer(user_id)],
        )
        .await
        {
            return Err(Box::new(settings_500("regen", &e)));
        }
    }
    Ok(())
}

async fn handle_settings(
    pool: &std::sync::Arc<DbPool>,
    headers: &HeaderMap,
    body: &Value,
) -> Response {
    let token = bearer_token(headers).map(ToString::to_string);
    let user = match crate::auth::authenticate_async(pool, token.as_deref(), false).await {
        Ok(u) => u,
        Err(res) => return res,
    };
    if body.get("password").is_some() {
        if let Err(res) = change_password(pool, user.id, body).await {
            return *res;
        }
    }
    if let Err(res) = apply_share_updates(pool, user.id, body).await {
        return *res;
    }
    match find_settings_row(pool, user.id).await {
        Ok(Some((username, role, share_token, share_enabled, api_key))) => json_response(
            StatusCode::OK,
            &json!({
                "message": "Settings updated successfully",
                "user": {
                    "username": username,
                    "role": role,
                    "share_token": share_token,
                    "share_enabled": share_enabled,
                    "api_key": api_key.unwrap_or_default(),
                }
            }),
        ),
        Ok(None) => settings_500("gone", &"user row vanished"),
        Err(e) => settings_500("final", &e),
    }
}

// ---------------------------------------------------------------------------
// OIDC routes
// ---------------------------------------------------------------------------

/// `x-forwarded-proto` / `x-forwarded-host` (HOST fallback) as owned
/// strings, for the oidc.js redirect-URI reconstruction.
fn forwarded_proto_host(headers: &HeaderMap) -> (Option<String>, Option<String>) {
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(header::HOST))
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    (proto, host)
}

async fn handle_oidc_login(headers: &HeaderMap) -> Response {
    if !oidc::is_oidc_enabled() {
        return json_error(StatusCode::NOT_FOUND, "OIDC authentication is not enabled.");
    }
    let (proto, host) = forwarded_proto_host(headers);
    match oidc::build_authorization_url(proto.as_deref(), host.as_deref()).await {
        Ok(url) => redirect(StatusCode::FOUND, &url),
        Err(e) => {
            tracing::warn!(error = %e, "OIDC login initiation failed");
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": "Failed to initiate OIDC login", "message": e }),
            )
        }
    }
}

fn query_str(qs: &[(String, String)], key: &str) -> Option<String> {
    let mut it = qs.iter().filter(|(k, _)| k == key);
    let first = it.next()?.1.clone();
    if it.next().is_some() {
        return None; // qs array → the !code/!state truthiness would pass;
                     // exchange would see "a,b" — unreachable parity edge, treat as missing.
    }
    Some(first)
}

/// `(id, oidc_sub)` for the first row of a `SELECT id, oidc_sub FROM users
/// WHERE <col> = ?1` lookup.
async fn find_id_and_sub(
    pool: &std::sync::Arc<DbPool>,
    sql: &str,
    value: &str,
) -> Result<Option<(i64, Option<String>)>, rusqlite::Error> {
    let conn = pool.get_async().await?;
    let mut stmt = conn.prepare_cached(sql)?;
    let mut rows = stmt.query([value])?;
    Ok(match rows.next()? {
        Some(r) => Some((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<String>>(1).ok().flatten(),
        )),
        None => None,
    })
}

/// Append `-N` suffixes until the username is free (Node's provisioning loop).
async fn unique_username(pool: &std::sync::Arc<DbPool>, base: &str) -> Result<String, String> {
    let mut final_username = base.to_string();
    let mut suffix = 1u32;
    loop {
        if !username_taken(pool, &final_username)
            .await
            .map_err(|e| e.to_string())?
        {
            break;
        }
        final_username = format!("{base}-{suffix}");
        suffix += 1;
    }
    Ok(final_username)
}

/// Create the OIDC user: first-run owner bootstrap, or auto-provision with a
/// collision-free username; returns the new id.
async fn provision_oidc_user(
    pool: &std::sync::Arc<DbPool>,
    sub: &str,
    username: &str,
) -> Result<i64, String> {
    let count = user_count(pool).await.map_err(|e| e.to_string())?;
    let locked_hash = format!("oidc_locked:{}", random_hex(16));
    let share_token = random_hex(16);
    let (uname, role) = if count == 0 {
        ("admin".to_string(), "admin")
    } else if oidc::is_auto_provision_enabled() || registration_enabled() {
        let final_username = unique_username(pool, username).await?;
        (final_username, oidc::get_default_role())
    } else {
        return Err("No matching Scrybox account found. Auto-provisioning is disabled; ask an administrator to create your account.".into());
    };
    let conn = pool.get_async().await.map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO users (username, password_hash, role, share_token, share_enabled, oidc_sub) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![uname, locked_hash, role, share_token, 0, sub],
    )
    .map_err(|e| e.to_string())?;
    let id = conn.last_insert_rowid();
    drop(conn);
    if count == 0 {
        // First account inherits the orphan collection rows.
        adopt_orphan_collection_rows(pool, id)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(id)
}

/// Node's callback user resolution: sub match → username link → provisioning.
async fn resolve_oidc_user(
    pool: &std::sync::Arc<DbPool>,
    sub: &str,
    username: &str,
) -> Result<i64, String> {
    // 1. Match by existing oidc_sub.
    let by_sub = find_id_and_sub(
        pool,
        "SELECT id, oidc_sub FROM users WHERE oidc_sub = ?1",
        sub,
    )
    .await
    .map_err(|e| e.to_string())?;
    let mut user_id = by_sub.map(|(id, _)| id);

    // 2. Username link (operator-trusted IdP usernames only).
    if user_id.is_none() {
        let existing = find_id_and_sub(
            pool,
            "SELECT id, oidc_sub FROM users WHERE username = ?1",
            username,
        )
        .await
        .map_err(|e| e.to_string())?;
        if let Some((id, bound)) = existing {
            if !oidc::is_username_link_enabled() {
                return Err("A Scrybox account with this username already exists. An administrator must set OIDC_ALLOW_USERNAME_LINK=true to attach single sign-on to it.".into());
            }
            if bound.is_some() && bound.as_deref() != Some(sub) {
                return Err("That username is already linked to a different single sign-on identity. Ask an administrator.".into());
            }
            let conn = pool.get_async().await.map_err(|e| e.to_string())?;
            conn.execute(
                "UPDATE users SET oidc_sub = ?1 WHERE id = ?2",
                rusqlite::params![sub, id],
            )
            .map_err(|e| e.to_string())?;
            user_id = Some(id);
        }
    }

    // 3. Provision (first-run owner bootstrap or auto-provision).
    if user_id.is_none() {
        user_id = Some(provision_oidc_user(pool, sub, username).await?);
    }
    user_id.ok_or_else(|| "OIDC user resolution produced no user id".to_string())
}

async fn handle_oidc_callback(
    pool: &std::sync::Arc<DbPool>,
    headers: &HeaderMap,
    raw_query: Option<&str>,
) -> Response {
    if !oidc::is_oidc_enabled() {
        return json_error(StatusCode::NOT_FOUND, "OIDC authentication is not enabled.");
    }
    let qs = parse_oidc_query(raw_query);
    let base = oidc_frontend_base();
    if let Some(res) = oidc_idp_error_redirect(&qs, &base) {
        return res;
    }
    let missing = || {
        oidc_frontend_redirect(
            &base,
            "oidc_error",
            "Missing authorization code or state from identity provider.",
        )
    };
    let Some(code) = query_str(&qs, "code").filter(|c| !c.is_empty()) else {
        return missing();
    };
    let Some(state) = query_str(&qs, "state").filter(|s| !s.is_empty()) else {
        return missing();
    };
    let (proto, host) = forwarded_proto_host(headers);

    let outcome = oidc_sign_in_user(pool, &code, &state, proto.as_deref(), host.as_deref()).await;
    match outcome {
        Err(msg) => {
            tracing::error!("OIDC callback processing failed: {msg}");
            oidc_frontend_redirect(&base, "oidc_error", &msg)
        }
        Ok(uid) => match generate_session(pool, uid).await {
            Ok(token) => oidc_frontend_redirect(&base, "oidc_token", &token),
            Err(e) => {
                tracing::error!("OIDC callback session failed: {e}");
                oidc_frontend_redirect(&base, "oidc_error", &e.to_string())
            }
        },
    }
}

/// Parse the callback's raw query into owned (k, v) pairs (what Node's
/// `URLSearchParams` hands the handler).
fn parse_oidc_query(raw_query: Option<&str>) -> Vec<(String, String)> {
    raw_query
        .map(|q| form_urlencoded::parse(q.as_bytes()).into_owned().collect())
        .unwrap_or_default()
}

/// `PUBLIC_BASE_URL` with trailing slashes trimmed; empty when unset.
fn oidc_frontend_base() -> String {
    let base = std::env::var("PUBLIC_BASE_URL").unwrap_or_default();
    if base.is_empty() {
        String::new()
    } else {
        trim_trailing_slashes(&base)
    }
}

/// 302 to the frontend at `{base}/?{key}={urlencoded value}` (both halves
/// encoded, matching the original `frontend_redirect` closure).
fn oidc_frontend_redirect(base: &str, key: &str, value: &str) -> Response {
    let qs = format!("{}={}", form_urlencode(key), form_urlencode(value));
    redirect(StatusCode::FOUND, &format!("{base}/?{qs}"))
}

/// The identity provider's `?error=&error_description=` passthrough:
/// `error_description` when non-empty, else the error code itself. `None`
/// when the identity provider reported
/// no error.
fn oidc_idp_error_redirect(qs: &[(String, String)], base: &str) -> Option<Response> {
    let err = query_str(qs, "error")?;
    let desc = query_str(qs, "error_description");
    tracing::error!(
        "OIDC IdP error: {err} - {}",
        desc.clone().unwrap_or_default()
    );
    let msg = desc.filter(|d| !d.is_empty()).unwrap_or(err);
    Some(oidc_frontend_redirect(base, "oidc_error", &msg))
}

/// Token exchange + user resolution for the callback (the former inline
/// async block).
async fn oidc_sign_in_user(
    pool: &std::sync::Arc<DbPool>,
    code: &str,
    state: &str,
    proto: Option<&str>,
    host: Option<&str>,
) -> Result<i64, String> {
    let ok = oidc::exchange_code(code, state, proto, host).await?;
    resolve_oidc_user(pool, &ok.sub, &ok.username).await
}

fn trim_trailing_slashes(s: &str) -> String {
    s.trim_end_matches('/').to_string()
}

// keep the AuthUser import meaningful for rustc's unused checker
#[expect(
    unused_imports,
    reason = "anchor import kept for parity; never referenced"
)]
use AuthUser as _AuthUserMarker;
