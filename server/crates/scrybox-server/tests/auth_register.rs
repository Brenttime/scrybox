//! `ALLOW_REGISTRATION=true` lives in its own binary so the env var can be
//! pinned for the whole process (Node reads it once at module load).

use axum::http::{HeaderMap, StatusCode};
use scrybox_server::db::DbPool;
use serde_json::Value;

#[path = "./auth_common.rs"]
#[expect(
    dead_code,
    reason = "shared #[path] helper module; this test binary uses only a subset of its helpers"
)]
mod auth_common;

use auth_common::{build_router, json_ct, peer, request, TestRequest};

fn enable() {
    static ON: std::sync::Once = std::sync::Once::new();
    ON.call_once(|| std::env::set_var("ALLOW_REGISTRATION", "true"));
}

async fn post_register(r: &axum::Router, body_json: &str) -> (StatusCode, HeaderMap, String) {
    request(
        r,
        TestRequest {
            peer: peer(),
            method: "POST",
            uri: "/api/auth/register",
            headers: &json_ct(),
            body: Some(body_json.to_string()),
        },
    )
    .await
}

/// Shape/values of the 201 register payload: message + token + user, in
/// that key order (Node's res.json literal ordering).
fn assert_registration_success_payload(v: &Value) {
    let keys: Vec<&str> = v
        .as_object()
        .expect("JSON object payload")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, ["message", "token", "user"], "top-level payload keys");
    assert_eq!(v["message"], "Registration successful", "success message");
    let ukeys: Vec<&str> = v["user"]
        .as_object()
        .expect("JSON object user")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        ukeys,
        ["username", "role", "share_token", "share_enabled"],
        "user payload keys"
    );
    assert_eq!(
        v["user"]["username"], "newuser",
        "trimmed + lowercased username"
    );
    assert_eq!(v["user"]["role"], "member", "default role");
    assert_eq!(v["user"]["share_enabled"], 0, "share disabled by default");
    let st = v["user"]["share_token"]
        .as_str()
        .expect("string share_token");
    assert_eq!(st.len(), 32, "share_token length");
    assert!(
        st.chars().all(|c| c.is_ascii_hexdigit()),
        "share_token is hex"
    );
    let token = v["token"].as_str().expect("string token");
    assert_eq!(token.len(), 64, "session token length");
}

/// The validation ladder: required-gate, trimmed length, password length —
/// each arm answers with the exact Node error body.
async fn assert_validation_ladder(r: &axum::Router) {
    let cases: Vec<(&str, u16, &str)> = vec![
        ("{}", 400, "Username and password are required"),
        // JS truthiness: "  " is truthy, so it passes the required-gate and
        // trips the trimmed-length check (routes/auth.js:227-233).
        (
            "{\"username\":\"  \",\"password\":\"goodpass123\"}",
            400,
            "Username must be at least 3 characters",
        ),
        (
            "{\"username\":\"ab\",\"password\":\"goodpass123\"}",
            400,
            "Username must be at least 3 characters",
        ),
        (
            "{\"username\":\"valid\",\"password\":\"short\"}",
            400,
            "Password must be at least 8 characters",
        ),
    ];
    for (body_in, code, msg) in cases {
        let (status, _, body) = post_register(r, body_in).await;
        assert_eq!(status.as_u16(), code, "case {body_in}: {body}");
        assert_eq!(body, format!("{{\"error\":\"{msg}\"}}"), "case {body_in}");
    }
}

/// The password really is stored as PBKDF2-SHA512 210000 tier.
fn assert_pbkdf2_stored_hash(pool: &DbPool) {
    let hash: String = pool
        .get()
        .expect("checkout from seeded pool")
        .query_row(
            "SELECT password_hash FROM users WHERE username='newuser'",
            [],
            |r| r.get(0),
        )
        .expect("newuser row exists after registration");
    assert!(hash.starts_with("210000:"), "PBKDF2 tier prefix: {hash}");
    let parts: Vec<&str> = hash.split(':').collect();
    assert_eq!(parts[1].len(), 32, "db.js: randomBytes(16).toString('hex')");
    assert_eq!(parts[2].len(), 128, "sha512 hex digest length");
    assert!(
        scrybox_server::auth_support::verify_password("goodpass123", &hash),
        "stored hash must verify the registration password"
    );
}

#[tokio::test]
async fn register_success_flow() {
    enable();
    let (r, pool) = build_router(&["auth"]);
    let (status, headers, body) = post_register(
        &r,
        "{\"username\":\" NewUser \",\"password\":\"goodpass123\"}",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(headers["etag"]
        .to_str()
        .expect("etag is valid UTF-8")
        .starts_with("W/\""));
    let v: Value = serde_json::from_str(&body).expect("register body is JSON");
    assert_registration_success_payload(&v);
    let token = v["token"].as_str().expect("string token");

    // the returned session immediately authenticates
    let (status, _, body) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/me",
            headers: &auth_common::bearer(token),
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let me: Value = serde_json::from_str(&body).expect("me body is JSON");
    assert_eq!(me["user"]["username"], "newuser");
    assert_eq!(me["user"]["role"], "member");
    assert_eq!(me["user"]["api_key"], "");

    // duplicate is case-insensitive on the cleaned name
    let (status, _, body) = post_register(
        &r,
        "{\"username\":\"NEWUSER\",\"password\":\"goodpass123\"}",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, "{\"error\":\"Username is already taken\"}");

    assert_validation_ladder(&r).await;
    assert_pbkdf2_stored_hash(&pool);

    // the new member can log in
    let (status, _, _) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "POST",
            uri: "/api/auth/login",
            headers: &json_ct(),
            body: Some("{\"username\":\"newuser\",\"password\":\"goodpass123\"}".into()),
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}
