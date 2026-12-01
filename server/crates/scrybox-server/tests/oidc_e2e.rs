//! OIDC end-to-end against a fake `IdP` (iter 20). Exercises the full ported
//! ladder: authorization-URL construction (PKCE/S256, sealed state token),
//! code exchange (`client_secret_basic`), claim validation, provisioning,
//! username linking, and the front-end redirect encoding.
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy; clippy allow-*-in-tests does not reach helpers)"
)]

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use axum::{
    extract::Request,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use scrybox_server::db::DbPool;
use serde_json::{json, Value};

use scrybox_server::auth_support::{b64url, b64url_decode, hmac_sha256, sha256};

#[path = "./auth_common.rs"]
#[expect(
    dead_code,
    reason = "shared #[path] helper module; this test binary uses only a subset of its helpers"
)]
mod auth_common;
use auth_common::{build_router, peer, request, TestRequest};

const SECRET: &str = "e2e-state-secret";
const CLIENT_ID: &str = "cid";
const CLIENT_SECRET: &str = "sec";

#[derive(Clone)]
struct IdpCfg {
    sub: String,
    /// extra claims merged into the issued `id_token`
    claims: Value,
    /// expected values asserted at the token endpoint
    expect_cv: String,
    expect_nonce: String,
    token_status: u16,
    token_error_body: String,
}

fn make_jwt(claims: &Value) -> String {
    let header = b64url(br#"{"alg":"RS256","typ":"JWT"}"#);
    let payload = b64url(serde_json::to_string(claims).unwrap().as_bytes());
    format!(
        "{header}.{payload}.{}",
        b64url(b"signature-ignored-under-tls-trust")
    )
}

async fn spawn_idp(cfg: Arc<Mutex<IdpCfg>>) -> (SocketAddr, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let issuer = format!("http://{addr}");
    let discovery_issuer = issuer.clone();
    let token_issuer = issuer.clone();
    let app = Router::new()
        .route(
            "/.well-known/openid-configuration",
            get(move || {
                let iss = discovery_issuer.clone();
                async move {
                    axum::Json(json!({
                        "issuer": iss,
                        "authorization_endpoint": format!("{iss}/authorize"),
                        "token_endpoint": format!("{iss}/token"),
                    }))
                }
            }),
        )
        .route(
            "/token",
            post(move |req: Request| {
                let cfg = Arc::clone(&cfg);
                let iss = token_issuer.clone();
                async move { idp_token(cfg, iss, req).await }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, issuer)
}

// The token endpoint the client hits after the callback: asserts the exact
// wire form Node's oidc.js sends, then scripts the reply from IdpCfg.
async fn idp_token(cfg: Arc<Mutex<IdpCfg>>, iss: String, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let raw = String::from_utf8_lossy(&axum::body::to_bytes(body, usize::MAX).await.unwrap())
        .into_owned();
    let params: HashMap<String, String> = form_urlencoded::parse(raw.as_bytes())
        .into_owned()
        .collect();
    let c = cfg.lock().unwrap().clone();
    assert_token_request(&parts.headers, &c, &params);
    if c.token_status != 200 {
        return (
            StatusCode::from_u16(c.token_status).unwrap(),
            axum::body::Body::from(c.token_error_body),
        )
            .into_response();
    }
    axum::Json(idp_token_body(&c, Value::String(iss))).into_response()
}

// Assert exactly what oidc.js sends for client_secret_basic.
fn assert_token_request(headers: &HeaderMap, c: &IdpCfg, params: &HashMap<String, String>) {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert_eq!(
        auth,
        format!(
            "Basic {}",
            base64_std(format!("{CLIENT_ID}:{CLIENT_SECRET}").as_bytes())
        ),
        "token endpoint basic auth"
    );
    assert_eq!(
        params.get("grant_type").map(String::as_str),
        Some("authorization_code"),
        "token endpoint must receive the authorization_code grant"
    );
    assert_eq!(
        params.get("code").map(String::as_str),
        Some("the-code"),
        "token endpoint must receive the code handed over by the callback"
    );
    assert_eq!(
        params.get("code_verifier").map(String::as_str),
        Some(c.expect_cv.as_str()),
        "token endpoint must receive the verifier sealed into the state token"
    );
    assert_eq!(
        params.get("redirect_uri").map(String::as_str),
        Some("http://app.example/api/auth/oidc/callback"),
        "token endpoint must receive the pinned redirect_uri"
    );
    assert!(
        !params.contains_key("client_id"),
        "basic auth must not put client_id in the body"
    );
}

// The scripted token reply: caller-supplied claims plus the four
// protocol-fixed ones, wrapped in the body shape the client parses.
fn idp_token_body(c: &IdpCfg, iss: Value) -> Value {
    let mut claims = c.claims.as_object().unwrap().clone();
    claims.insert("iss".into(), iss);
    claims.insert("aud".into(), json!(CLIENT_ID));
    claims.insert("sub".into(), json!(c.sub));
    claims.insert(
        "exp".into(),
        json!(
            (std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 3600) as f64
        ),
    );
    claims.insert("nonce".into(), json!(c.expect_nonce));
    json!({
        "access_token": "fake-access",
        "id_token": make_jwt(&Value::Object(claims)),
    })
}

// The IdP signs id_tokens with this issuer; OIDC_ISSUER_URL is pinned to it.

fn base64_std(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[(n >> 18) as usize % 64] as char);
        out.push(T[(n >> 12) as usize % 64] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize % 64] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize % 64] as char
        } else {
            '='
        });
    }
    out
}

fn parse_query(q: &str) -> HashMap<String, String> {
    // WHATWG `url.searchParams` percent-encodes values (oidc.js:310-317), so
    // the test must decode them the way the IdP endpoint would.
    form_urlencoded::parse(q.as_bytes()).into_owned().collect()
}

async fn start_flow(
    r: &Router,
) -> (
    String, /*state*/
    String, /*cv*/
    String, /*nonce*/
    String, /*challenge*/
) {
    let headers = vec![
        ("x-forwarded-proto", "http".to_string()),
        ("x-forwarded-host", "app.example".to_string()),
    ];
    let (status, hdrs, _) = request(
        r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/oidc/login",
            headers: &headers,
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::FOUND, "login must redirect to the IdP");
    let loc = hdrs["location"].to_str().unwrap().to_string();
    let (base, q) = loc.split_once('?').unwrap();
    assert!(base.ends_with("/authorize"), "{loc}");
    let p = parse_query(q);
    assert_eq!(
        p["response_type"], "code",
        "authorize must use the code response_type"
    );
    assert_eq!(
        p["client_id"], CLIENT_ID,
        "authorize must carry the configured client_id"
    );
    assert_eq!(
        p["redirect_uri"], "http://app.example/api/auth/oidc/callback",
        "authorize must pin the callback redirect_uri"
    );
    assert_eq!(
        p["scope"], "openid profile email",
        "authorize must request the standard scopes"
    );
    assert_eq!(
        p["code_challenge_method"], "S256",
        "authorize must use the S256 PKCE method"
    );
    let state = p["state"].clone();
    let payload = b64url_decode(state.split('.').next().unwrap()).unwrap();
    let payload: Value = serde_json::from_slice(&payload).unwrap();
    let cv = payload["cv"].as_str().unwrap().to_string();
    let nonce = payload["n"].as_str().unwrap().to_string();
    assert_eq!(
        payload["ru"], "http://app.example/api/auth/oidc/callback",
        "sealed state must pin the redirect_uri"
    );
    // sealed challenge must equal S256 of the sealed verifier (RFC 7636)
    assert_eq!(
        p["code_challenge"],
        b64url(&sha256(cv.as_bytes())),
        "code_challenge must be S256 of the sealed verifier"
    );
    // state signature verifies under the sealed HMAC
    let parts: Vec<&str> = state.split('.').collect();
    assert_eq!(parts.len(), 2, "state must be payload.signature");
    assert_eq!(
        b64url(&hmac_sha256(SECRET.as_bytes(), parts[0].as_bytes())),
        parts[1],
        "state signature must verify under the sealed HMAC"
    );
    (state, cv, nonce, p["code_challenge"].clone())
}

// GET /api/auth/oidc/callback and hand back (status, Location) — every
// ladder branch ends in a redirect the assertions read.
async fn callback(r: &Router, path_and_query: &str) -> (StatusCode, String) {
    let (status, hdrs, _) = request(
        r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: path_and_query,
            headers: &[],
            body: None,
        },
    )
    .await;
    (status, hdrs["location"].to_str().unwrap().to_string())
}

// Begin a login and arm the IdP with the verifier/nonce sealed into the
// state token; returns the state to hand back through the callback.
async fn start_armed(r: &Router, cfg: &Arc<Mutex<IdpCfg>>) -> String {
    let (state, cv, nonce, _) = start_flow(r).await;
    let mut c = cfg.lock().unwrap();
    c.expect_cv = cv;
    c.expect_nonce = nonce;
    state
}

// start_armed, additionally scripting the identity the IdP will assert.
async fn start_armed_as(r: &Router, cfg: &Arc<Mutex<IdpCfg>>, sub: &str, claims: Value) -> String {
    let (state, cv, nonce, _) = start_flow(r).await;
    let mut c = cfg.lock().unwrap();
    c.expect_cv = cv;
    c.expect_nonce = nonce;
    c.sub = sub.into();
    c.claims = claims;
    state
}

fn set_idp_env(issuer: &str) {
    std::env::set_var("OIDC_ENABLED", "true");
    std::env::set_var("OIDC_ISSUER_URL", issuer);
    std::env::set_var("OIDC_CLIENT_ID", CLIENT_ID);
    std::env::set_var("OIDC_CLIENT_SECRET", CLIENT_SECRET);
    std::env::set_var("OIDC_SESSION_SECRET", SECRET);
    std::env::remove_var("OIDC_AUTO_PROVISION");
    std::env::remove_var("OIDC_ALLOW_USERNAME_LINK");
    std::env::remove_var("ALLOW_REGISTRATION");
    std::env::remove_var("OIDC_REDIRECT_URI");
    std::env::remove_var("PUBLIC_BASE_URL");
}

#[tokio::test]
async fn full_oidc_ladder() {
    let cfg = Arc::new(Mutex::new(IdpCfg {
        sub: "sub-1".into(),
        claims: json!({"preferred_username": "First.User"}),
        expect_cv: String::new(),
        expect_nonce: String::new(),
        token_status: 200,
        token_error_body: String::new(),
    }));
    let (_addr, issuer) = spawn_idp(Arc::clone(&cfg)).await;
    set_idp_env(&issuer);

    first_user_bootstraps_admin(&cfg).await;

    // Sections below share one router + pool (one DB, one rate bucket).
    let (r, pool) = build_router(&["auth"]);
    username_link_disabled_then_enabled(&cfg, &r, &pool).await;
    unknown_user_without_provisioning_is_rejected(&cfg, &r).await;
    auto_provision_creates_member(&cfg, &r, &pool).await;
    idp_error_params_are_relayed(&r).await;
    tampered_state_is_rejected(&r).await;
    nonce_mismatch_is_rejected(&cfg, &r).await;
    token_endpoint_400_surfaces_exchange_error(&cfg, &r).await;

    rate_limiter_covers_oidc_routes().await;
}

async fn first_user_bootstraps_admin(cfg: &Arc<Mutex<IdpCfg>>) {
    let (r, pool) = build_router(&["auth"]);
    let state = start_armed(&r, cfg).await;
    cfg.lock().unwrap().sub = "sub-first".into();
    let (status, loc) = callback(
        &r,
        &format!("/api/auth/oidc/callback?code=the-code&state={state}"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FOUND,
        "first-login callback must redirect: {loc}"
    );
    let (base, q) = loc.split_once('?').unwrap();
    assert_eq!(
        base, "/",
        "first-login redirect must target the app root: {loc}"
    );
    let p = parse_query(q);
    let token = p.get("oidc_token").expect(&loc).clone();
    assert_eq!(
        token.len(),
        64,
        "oidc_token must be a 64-char session token: {loc}"
    );
    let row: (String, String, String, i64) = pool
        .get()
        .unwrap()
        .query_row(
            "SELECT username, role, password_hash, share_enabled FROM users WHERE oidc_sub='sub-first'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .expect("admin provisioned");
    assert_eq!(
        row.0, "admin",
        "first OIDC user must be named admin, got {:?}",
        row.0
    );
    assert_eq!(
        row.1, "admin",
        "first OIDC user must hold the admin role, got {:?}",
        row.1
    );
    assert!(
        row.2.starts_with("oidc_locked:"),
        "password hash must be oidc-locked, got {:?}",
        row.2
    );
    assert_eq!(
        row.2.len(),
        "oidc_locked:".len() + 32,
        "oidc_locked hash must carry a 32-char secret, got {:?}",
        row.2
    );
    assert_eq!(
        row.3, 0,
        "bootstrap admin must start with share disabled, got {}",
        row.3
    );
    issued_token_authenticates_me(&r, &token).await;
}

/// Tail of `first_user_bootstraps_admin`: the issued token authenticates /me.
async fn issued_token_authenticates_me(r: &Router, token: &str) {
    // the issued token authenticates /me
    let (status, _, body) = request(
        r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/me",
            headers: &auth_common::bearer(token),
            body: None,
        },
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "issued token must authenticate /me, body {body}"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["user"]["username"],
        "admin",
        "me must report the bootstrap admin, body {body}"
    );
}

async fn username_link_disabled_then_enabled(cfg: &Arc<Mutex<IdpCfg>>, r: &Router, pool: &DbPool) {
    pool.get()
        .unwrap()
        .execute(
            "INSERT INTO users (username, role, password_hash, share_token) VALUES ('jane-doe','member','oidc_locked:unused','tok-jane')",
            [],
        )
        .unwrap();
    let state = start_armed_as(
        r,
        cfg,
        "sub-jane",
        json!({"preferred_username": "Jane.Doe"}),
    )
    .await;
    let (status, loc) = callback(
        r,
        &format!("/api/auth/oidc/callback?code=the-code&state={state}"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FOUND,
        "disabled-link callback must redirect: {loc}"
    );
    assert!(
        loc.contains("oidc_error=A+Scrybox+account+with+this+username+already+exists"),
        "{loc}"
    );

    // enable linking → same flow links the identity instead
    std::env::set_var("OIDC_ALLOW_USERNAME_LINK", "true");
    let state = start_armed(r, cfg).await;
    let (status, loc) = callback(
        r,
        &format!("/api/auth/oidc/callback?code=the-code&state={state}"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FOUND,
        "linked callback must redirect: {loc}"
    );
    assert!(
        loc.starts_with("/?oidc_token="),
        "linked login must land with a token: {loc}"
    );
    let sub: Option<String> = pool
        .get()
        .unwrap()
        .query_row(
            "SELECT oidc_sub FROM users WHERE username='jane-doe'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        sub.as_deref(),
        Some("sub-jane"),
        "linking must attach the IdP sub to jane-doe"
    );
    std::env::remove_var("OIDC_ALLOW_USERNAME_LINK");
}

async fn unknown_user_without_provisioning_is_rejected(cfg: &Arc<Mutex<IdpCfg>>, r: &Router) {
    // Node's default is ON (oidc.js:19: only 'false'/'0' disable it), so the
    // off case must set the env explicitly.
    std::env::set_var("OIDC_AUTO_PROVISION", "false");
    let state = start_armed_as(
        r,
        cfg,
        "sub-stranger",
        json!({"preferred_username": "Stranger"}),
    )
    .await;
    let (_, loc) = callback(
        r,
        &format!("/api/auth/oidc/callback?code=the-code&state={state}"),
    )
    .await;
    assert!(loc.contains("No+matching+Scrybox+account+found"), "{loc}");
}

async fn auto_provision_creates_member(cfg: &Arc<Mutex<IdpCfg>>, r: &Router, pool: &DbPool) {
    std::env::set_var("OIDC_AUTO_PROVISION", "true");
    let state = start_armed_as(
        r,
        cfg,
        "sub-newguy",
        json!({"preferred_username": "New.Guy"}),
    )
    .await;
    let (_, loc) = callback(
        r,
        &format!("/api/auth/oidc/callback?code=the-code&state={state}"),
    )
    .await;
    assert!(
        loc.starts_with("/?oidc_token="),
        "provisioned member must land with a token: {loc}"
    );
    let row: (String, String) = pool
        .get()
        .unwrap()
        .query_row(
            "SELECT username, role FROM users WHERE oidc_sub='sub-newguy'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("provisioned");
    assert_eq!(
        row,
        ("new-guy".into(), "member".into()),
        "auto-provisioned user must be new-guy/member"
    );
    std::env::remove_var("OIDC_AUTO_PROVISION");
}

async fn idp_error_params_are_relayed(r: &Router) {
    let (status, loc) = callback(
        r,
        "/api/auth/oidc/callback?error=access_denied&error_description=User+said+no",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FOUND,
        "IdP-error callback must redirect: {loc}"
    );
    assert_eq!(
        loc, "/?oidc_error=User+said+no",
        "error_description must relay verbatim to ?oidc_error"
    );
    let (_, loc) = callback(r, "/api/auth/oidc/callback?error=access_denied").await;
    assert_eq!(
        loc, "/?oidc_error=access_denied",
        "error code must relay when no description is given"
    );

    // missing code/state
    let (_, loc) = callback(r, "/api/auth/oidc/callback").await;
    assert_eq!(
        loc, "/?oidc_error=Missing+authorization+code+or+state+from+identity+provider.",
        "missing code/state must relay the Node error message"
    );
}

async fn tampered_state_is_rejected(r: &Router) {
    let (state, _, _, _) = start_flow(r).await;
    let (_, loc) = callback(
        r,
        &format!("/api/auth/oidc/callback?code=the-code&state={state}XX"),
    )
    .await;
    assert!(loc.contains("Invalid+or+expired+OIDC+state+token"), "{loc}");
}

async fn nonce_mismatch_is_rejected(cfg: &Arc<Mutex<IdpCfg>>, r: &Router) {
    let (state, cv, _, _) = start_flow(r).await;
    {
        let mut c = cfg.lock().unwrap();
        c.expect_cv = cv;
        c.expect_nonce = "different-nonce".into(); // IdP seals the wrong nonce
        c.sub = "sub-x".into();
    }
    let (_, loc) = callback(
        r,
        &format!("/api/auth/oidc/callback?code=the-code&state={state}"),
    )
    .await;
    assert!(
        loc.contains("nonce+does+not+match+this+login+attempt"),
        "{loc}"
    );
}

async fn token_endpoint_400_surfaces_exchange_error(cfg: &Arc<Mutex<IdpCfg>>, r: &Router) {
    {
        let mut c = cfg.lock().unwrap();
        c.token_status = 400;
        c.token_error_body = "{\"error\":\"invalid_grant\"}".into();
    }
    let state = start_armed(r, cfg).await;
    cfg.lock().unwrap().sub = "sub-x".into();
    let (_, loc) = callback(
        r,
        &format!("/api/auth/oidc/callback?code=the-code&state={state}"),
    )
    .await;
    assert!(loc.contains("OIDC+token+exchange+failed+"), "{loc}");
    // URLSearchParams form-encodes ( ) : { } " (routes/auth.js:59) — only
    // spaces become '+', punctuation becomes %XX.
    assert!(loc.contains("%28HTTP+400%29"), "{loc}");
    assert!(loc.contains("invalid_grant"), "{loc}");
}

async fn rate_limiter_covers_oidc_routes() {
    // The ladder above rebuilds the router per section (fresh limiter each
    // time), so counting its bucket is meaningless. Node's contract is
    // 20/15min shared-bucket per IP with draft-7 headers on the oidc routes
    // (middleware/auth.js authLimiter, mounted at routes/auth.js:35/50) —
    // assert exactly that on a dedicated router.
    let (rl, _rp) = build_router(&["auth"]);
    for i in 1..=20usize {
        let (status, hdrs, _) = request(
            &rl,
            TestRequest {
                peer: peer(),
                method: "GET",
                uri: "/api/auth/oidc/login",
                headers: &[],
                body: None,
            },
        )
        .await;
        assert_ne!(status, StatusCode::TOO_MANY_REQUESTS, "hit {i} must pass");
        assert_eq!(
            hdrs["ratelimit-limit"], "20",
            "hit {i} must report the 20/15min bucket size"
        );
        assert_eq!(
            hdrs["ratelimit-remaining"],
            (20 - i).to_string(),
            "hit {i} must decrement the remaining quota"
        );
    }
    let (status, hdrs, body) = request(
        &rl,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/oidc/login",
            headers: &[],
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body {body}");
    assert_eq!(
        hdrs["ratelimit-limit"], "20",
        "the 429 must still report the bucket size"
    );
    assert_eq!(
        body, "{\"error\":\"Too many attempts. Please try again later.\"}",
        "the 429 body must match the Node limiter message"
    );
}
