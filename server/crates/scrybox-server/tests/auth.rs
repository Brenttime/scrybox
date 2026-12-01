//! Node-parity tests for the native /api/auth port (iter 20).
//! Every expectation was transcribed from backend/src/routes/auth.js and
//! backend/src/utils/oidc.js source and cross-checked against the live Node
//! instance on :3312. Register-success lives in `tests/auth_register.rs`
//! (env-var lifetimes are per test binary).
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy; clippy allow-*-in-tests does not reach helpers)"
)]

use std::net::SocketAddr;

use axum::http::{HeaderMap, StatusCode};
use serde_json::{json, Value};

use scrybox_server::{
    auth_support::{
        b64url, b64url_decode, encode_uri_component, hex_lower, hmac_sha256, pbkdf2_sha512,
        random_bytes, sha256, timing_safe_equal, uuid_v4,
    },
    ip_limit::{client_ip_key, FixedWindowLimiter, Trust},
    oidc::{extract_user_identity, validate_id_token_claims},
};

#[path = "./auth_common.rs"]
mod auth_common;
use auth_common::{bearer, build_router, json_ct, merge, peer, request, TestRequest};

/// POST /api/auth/login with the standard JSON payload shape.
async fn login(
    r: &axum::Router,
    username: &str,
    password: &str,
) -> (StatusCode, HeaderMap, String) {
    request(
        r,
        TestRequest {
            peer: peer(),
            method: "POST",
            uri: "/api/auth/login",
            headers: &json_ct(),
            body: Some(format!(
                "{{\"username\":\"{username}\",\"password\":\"{password}\"}}"
            )),
        },
    )
    .await
}

/// POST /api/auth/bootstrap with a raw JSON body (validation arms need
/// exact payloads, so the body is passed verbatim).
async fn post_bootstrap(r: &axum::Router, body_json: &str) -> (StatusCode, HeaderMap, String) {
    request(
        r,
        TestRequest {
            peer: peer(),
            method: "POST",
            uri: "/api/auth/bootstrap",
            headers: &json_ct(),
            body: Some(body_json.to_string()),
        },
    )
    .await
}

/// PUT /api/auth/settings as a bearer-authenticated JSON write.
async fn put_settings(
    r: &axum::Router,
    token: &str,
    body_json: &str,
) -> (StatusCode, HeaderMap, String) {
    request(
        r,
        TestRequest {
            peer: peer(),
            method: "PUT",
            uri: "/api/auth/settings",
            headers: &merge(&bearer(token), &json_ct()),
            body: Some(body_json.to_string()),
        },
    )
    .await
}

/// `hashlib.pbkdf2_hmac('sha512')` vectors (python), both iteration tiers.
fn seed_password_users(pool: &scrybox_server::db::DbPool) {
    pool.get()
        .unwrap()
        .execute_batch(
            "INSERT INTO users (id, username, password_hash, role, share_token, share_enabled, api_key) VALUES
              (1,'user1','oidc_locked:unused','admin','tok-1',1,'tok-api'),
              (2,'user2','210000:0123456789abcdef:8380d69e1f4e0f9bd1f5c206cea28b3d8fb14be3f5a310ef8d182043d1ad792b827e554af044f01937052a0ff6ee3ccae2a03eb5648da39b5ec5ad7857011511','member','tok-2',0,NULL),
              (3,'user3','10000:0123456789abcdef:725b920e3fbc3b4e902d65d5ad631559d2c6a789b459b70c0c3d1262d7ce493de420d2ee023c1e53fab08770458623691d70b9adece2a61ae871c0b595d3f76c','member','tok-3',0,NULL);",
        )
        .unwrap();
}

// ===========================================================================
// Pure-logic vectors (python-generated ground truth)
// ===========================================================================

#[test]
fn crypto_primitives_match_node() {
    // RFC 4231 test case 2 (hmac-sha256)
    assert_eq!(
        hex_lower(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    assert_eq!(
        hex_lower(&sha256(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    // hashlib.pbkdf2_hmac('sha512', dklen=64) vector
    assert_eq!(
        hex_lower(&pbkdf2_sha512(b"supersecret1", b"0123456789abcdef", 210_000)),
        "8380d69e1f4e0f9bd1f5c206cea28b3d8fb14be3f5a310ef8d182043d1ad792b827e554af044f01937052a0ff6ee3ccae2a03eb5648da39b5ec5ad7857011511"
    );
    // base64url (Buffer.toString('base64url') — no padding, -_ alphabet);
    // vectors regenerated from python base64.urlsafe_b64encode (iter-20 audit:
    // the original hand-written ones were wrong — 4 bytes encode to 6 chars).
    assert_eq!(b64url(b"\xfb\xff\xbe\xef"), "-_--7w");
    assert_eq!(b64url_decode("-__-").unwrap(), vec![0xfb, 0xff, 0xfe]);
    // encodeURIComponent semantics (URLSearchParams form encoding aside)
    assert_eq!(
        encode_uri_component("a b*c~d/e?&="),
        "a%20b*c~d%2Fe%3F%26%3D"
    );
    assert_eq!(encode_uri_component("héllo"), "h%C3%A9llo");
    assert!(timing_safe_equal(b"abc", b"abc"));
    assert!(!timing_safe_equal(b"abc", b"abd"));
    assert!(!timing_safe_equal(b"abc", b"ab"));
    // uuid_v4 shape + version/variant bits
    let u = uuid_v4();
    assert_eq!(u.len(), 36);
    assert_eq!(&u[14..15], "4");
    assert!("89ab".contains(&u[19..20]));
    assert_eq!(random_bytes(4).len(), 4);
}

#[test]
fn password_verifier_matches_node_hash_format() {
    // Both tiers verify through the port's verifier (hashlib vectors).
    assert!(scrybox_server::auth_support::verify_password(
        "supersecret1",
        "210000:0123456789abcdef:8380d69e1f4e0f9bd1f5c206cea28b3d8fb14be3f5a310ef8d182043d1ad792b827e554af044f01937052a0ff6ee3ccae2a03eb5648da39b5ec5ad7857011511"
    ));
    assert!(scrybox_server::auth_support::verify_password(
        "legacypw",
        "10000:0123456789abcdef:725b920e3fbc3b4e902d65d5ad631559d2c6a789b459b70c0c3d1262d7ce493de420d2ee023c1e53fab08770458623691d70b9adece2a61ae871c0b595d3f76c"
    ));
    assert!(!scrybox_server::auth_support::verify_password(
        "nope",
        &scrybox_server::auth_support::hash_password("supersecret1")
    ));
    assert!(!scrybox_server::auth_support::verify_password("x", ""));
    assert!(!scrybox_server::auth_support::verify_password(
        "x",
        "oidc_locked:deadbeef"
    ));
    let h = scrybox_server::auth_support::hash_password("whatever123");
    let parts: Vec<&str> = h.split(':').collect();
    assert_eq!(parts[0], "210000");
    assert_eq!(parts[1].len(), 32); // db.js: randomBytes(16).toString('hex')
    assert_eq!(parts[2].len(), 128);
}

#[test]
fn session_expiry_matches_js_date_format() {
    // python: datetime.fromtimestamp(1762790400123/1000 + 7*86400, utc)
    assert_eq!(
        scrybox_server::auth_routes::session_expiry_str(1_762_790_400_123),
        "2025-11-17 16:00:00"
    );
}

#[test]
fn client_ip_key_trust_matrix() {
    let mut h = HeaderMap::new();
    h.insert(
        "x-forwarded-for",
        "203.0.113.5, 70.41.3.18".parse().unwrap(),
    );
    let peer: SocketAddr = "127.0.0.1:1".parse().unwrap();
    assert_eq!(
        client_ip_key(Some(peer.ip()), &h, &Trust::None),
        "127.0.0.1"
    );
    // express trust proxy: hops=1 → rightmost XFF entry
    assert_eq!(
        client_ip_key(Some(peer.ip()), &h, &Trust::Hops(1)),
        "70.41.3.18"
    );
    assert_eq!(
        client_ip_key(Some(peer.ip()), &h, &Trust::Hops(2)),
        "203.0.113.5"
    );
    let mut h2 = HeaderMap::new();
    h2.insert("x-forwarded-for", "not, an, ip".parse().unwrap());
    assert_eq!(client_ip_key(Some(peer.ip()), &h2, &Trust::Hops(1)), "ip"); // proxy-addr: chosen hop verbatim (REVIEW-auth L4)
}

#[test]
fn client_ip_key_rules_gate_xff_on_socket_trust() {
    // proxy-addr forwarded(): the XFF chain is consulted only when the
    // socket is trusted. This is the parity.mjs battery shape — unique
    // 198.18.x.y XFFs from the docker/loopback socket, which Node resolves
    // per-request (untrusted XFF value wins) while an untrusted socket must
    // ignore the header outright.
    let trust = Trust::from_env_value("loopback, uniquelocal");
    let mut h = HeaderMap::new();
    h.insert("x-forwarded-for", "198.18.0.7".parse().unwrap());
    let peer: SocketAddr = "127.0.0.1:1".parse().unwrap();
    assert_eq!(client_ip_key(Some(peer.ip()), &h, &trust), "198.18.0.7");
    let docker: SocketAddr = "172.18.0.1:1".parse().unwrap(); // bridge = uniquelocal
    assert_eq!(client_ip_key(Some(docker.ip()), &h, &trust), "198.18.0.7");
    // Untrusted socket: spoofed XFF must NOT mint a fresh bucket.
    let public: SocketAddr = "203.0.113.9:1".parse().unwrap();
    assert_eq!(client_ip_key(Some(public.ip()), &h, &trust), "203.0.113.9");
    // Trusted right-hand hop is walked; the untrusted client stays.
    h.insert("x-forwarded-for", "198.18.0.7, 172.18.0.2".parse().unwrap());
    assert_eq!(client_ip_key(Some(peer.ip()), &h, &trust), "198.18.0.7");
    // All hops trusted → proxy-addr's forwarded() hands back the whole
    // chain and req.ip takes the leftmost XFF token, NOT the socket.
    // (iter-18 asserted the socket here from a source read; the live
    // proxy-addr 2.0.7 / express req.ip oracle below disproved it.)
    h.insert("x-forwarded-for", "10.0.0.5, 127.0.0.1".parse().unwrap());
    assert_eq!(client_ip_key(Some(peer.ip()), &h, &trust), "10.0.0.5");
    // No XFF at all → socket.
    let h3 = HeaderMap::new();
    assert_eq!(client_ip_key(Some(peer.ip()), &h3, &trust), "127.0.0.1");
}

#[test]
fn client_ip_key_matches_proxy_addr_live_oracle() {
    // Every case below was measured 2026-11-13 against the REAL stack in
    // scrybox-rusttest-node (express req.ip => proxy-addr 2.0.7 forwarded),
    // socket 127.0.0.1 — the iter-18 "unverified corner" item. Trust shape
    // mirrors the harness TRUST_PROXY=loopback,uniquelocal.
    let trust = Trust::from_env_value("loopback, uniquelocal");
    let peer: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let key = |xff: &str| {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", xff.parse().unwrap());
        client_ip_key(Some(peer.ip()), &h, &trust)
    };
    // C_all_hops_trusted: '10.0.0.9, 127.0.0.1' -> req.ip 10.0.0.9.
    assert_eq!(key("10.0.0.9, 127.0.0.1"), "10.0.0.9");
    // D_all_loopback: indistinguishable shape, must stay 127.0.0.1.
    assert_eq!(key("127.0.0.1, 127.0.0.1"), "127.0.0.1");
    // S1_single_trusted_hop: one trusted hop = LAN client behind a
    // loopback front — must bucket per client, not per socket.
    assert_eq!(key("10.0.0.9"), "10.0.0.9");
    // S2_single_trusted_loop.
    assert_eq!(key("127.0.0.1"), "127.0.0.1");
    // S3_leftmost_untrusted_far: walk stops at the right-most untrusted
    // hop; anything further left is irrelevant.
    assert_eq!(key("203.0.113.1, 198.18.0.7, 10.0.0.9"), "198.18.0.7");
    // E_garbage_hop: proxy-addr keeps unparseable tokens verbatim.
    assert_eq!(key("garbage"), "garbage");
    // F_trusted_then_garbage: garbage left of a trusted hop is the client.
    assert_eq!(key("garbage, 10.0.0.9"), "garbage");
    // H: empty XFF header value → socket.
    assert_eq!(key(""), "127.0.0.1");
    // Trust::All (trust proxy = true): T1 leftmost token verbatim,
    // T2 leftmost parsed, T3 no XFF → socket.
    let all = Trust::from_env_value("true");
    let key_all = |xff: &str| {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", xff.parse().unwrap());
        client_ip_key(Some(peer.ip()), &h, &all)
    };
    assert_eq!(key_all("garbage, 10.0.0.9"), "garbage");
    assert_eq!(key_all("203.0.113.1, 198.18.0.7"), "203.0.113.1");
    let none = HeaderMap::new();
    assert_eq!(client_ip_key(Some(peer.ip()), &none, &all), "127.0.0.1");
}

#[test]
fn fixed_window_limiter_matches_express_rate_limit() {
    let lim = FixedWindowLimiter::new(3, 60_000);
    let t0 = 1_000_000u64;
    for i in 0..3u64 {
        let v = lim.hit("1.2.3.4", t0);
        assert!(!v.blocked, "request {i} must pass");
        assert_eq!(v.remaining, 2 - i);
        assert_eq!(v.reset_secs, 60);
    }
    assert!(lim.hit("1.2.3.4", t0).blocked);
    assert!(!lim.hit("9.9.9.9", t0).blocked);
    assert!(!lim.hit("1.2.3.4", t0 + 60_001).blocked);
}

#[test]
fn oidc_state_token_signs_verifies_and_expires() {
    std::env::set_var("OIDC_SESSION_SECRET", "unit-test-secret");
    let secret = b"unit-test-secret";
    let mk = |age_ms: u64| -> (String, String, String) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let payload = json!({"cv": "verifier", "n": "nonce1", "ru": "http://x/cb", "t": now - age_ms, "r": "aabbccdd"});
        let payload_b64 = b64url(serde_json::to_string(&payload).unwrap().as_bytes());
        let sig = b64url(&hmac_sha256(secret, payload_b64.as_bytes()));
        (
            format!("{payload_b64}.{sig}"),
            "verifier".into(),
            "nonce1".into(),
        )
    };
    let (state, cv, nonce) = mk(0);
    let parsed = scrybox_server::oidc::verify_state_token(&state).expect("valid");
    assert_eq!(parsed["cv"], cv);
    assert_eq!(parsed["n"], nonce);
    // tampered signature rejected
    assert!(scrybox_server::oidc::verify_state_token(&format!("{state}x")).is_none());
    let (expired, _, _) = mk(11 * 60 * 1000);
    assert!(scrybox_server::oidc::verify_state_token(&expired).is_none());
    // signed with a different secret → rejected (HMAC key mismatch)
    let payload = json!({"cv":"v","n":"n","ru":"r","t":1,"r":"x"});
    let pb = b64url(serde_json::to_string(&payload).unwrap().as_bytes());
    let bad = format!(
        "{pb}.{}",
        b64url(&hmac_sha256(b"other-secret", pb.as_bytes()))
    );
    assert!(scrybox_server::oidc::verify_state_token(&bad).is_none());
}

#[test]
fn oidc_claim_validation_matches_node() {
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as f64;
    let base = |extra: Value| -> Value {
        let mut m = serde_json::Map::new();
        if let Value::Object(o) = extra {
            for (k, v) in o {
                m.insert(k, v);
            }
        }
        m.entry("iss".to_string())
            .or_insert_with(|| json!("https://idp.example"));
        m.entry("aud".to_string()).or_insert_with(|| json!("cid"));
        m.entry("exp".to_string())
            .or_insert_with(|| json!(now_s + 3600.0));
        m.entry("nonce".to_string()).or_insert_with(|| json!("n1"));
        Value::Object(m)
    };
    assert!(validate_id_token_claims(&base(json!({})), "https://idp.example", "cid", "n1").is_ok());
    // trailing slashes normalised on both sides
    assert!(validate_id_token_claims(
        &base(json!({"iss": "https://idp.example/"})),
        "https://idp.example/",
        "cid",
        "n1"
    )
    .is_ok());
    assert_eq!(
        validate_id_token_claims(
            &base(json!({"iss": "https://evil"})),
            "https://idp.example",
            "cid",
            "n1"
        )
        .unwrap_err(),
        "OIDC ID token was issued by \"https://evil\", not by the configured issuer."
    );
    assert_eq!(
        validate_id_token_claims(
            &base(json!({"aud": "other"})),
            "https://idp.example",
            "cid",
            "n1"
        )
        .unwrap_err(),
        "OIDC ID token was not issued for this client."
    );
    // array aud needs azp naming us
    assert_eq!(
        validate_id_token_claims(&base(json!({"aud": ["cid","x"]})), "https://idp.example", "cid", "n1").unwrap_err(),
        "OIDC ID token has multiple audiences but no azp claim, so it cannot be tied to a single client."
    );
    assert!(validate_id_token_claims(
        &base(json!({"aud": ["cid","x"], "azp": "cid"})),
        "https://idp.example",
        "cid",
        "n1"
    )
    .is_ok());
    assert_eq!(
        validate_id_token_claims(
            &base(json!({"aud": ["cid","x"], "azp": "x"})),
            "https://idp.example",
            "cid",
            "n1"
        )
        .unwrap_err(),
        "OIDC ID token was authorized for a different client."
    );
    oidc_claim_validation_exp_and_nonce(now_s, &base);
}

/// Second half of `oidc_claim_validation_matches_node`: exp skew and nonce.
#[expect(
    clippy::missing_assert_message,
    reason = "integration-test helper: the #[test]-scope assert allowlist does not reach helpers; the fn name identifies the twin arm"
)]
fn oidc_claim_validation_exp_and_nonce(now_s: f64, base: &impl Fn(Value) -> Value) {
    // exp within 60s skew passes, beyond fails
    assert!(validate_id_token_claims(
        &base(json!({"exp": now_s - 30.0})),
        "https://idp.example",
        "cid",
        "n1"
    )
    .is_ok());
    assert_eq!(
        validate_id_token_claims(
            &base(json!({"exp": now_s - 3601.0})),
            "https://idp.example",
            "cid",
            "n1"
        )
        .unwrap_err(),
        "OIDC ID token has expired. Please try logging in again."
    );
    assert_eq!(
        validate_id_token_claims(
            &base(json!({"nonce": "other"})),
            "https://idp.example",
            "cid",
            "n1"
        )
        .unwrap_err(),
        "OIDC ID token nonce does not match this login attempt."
    );
}

#[test]
fn oidc_username_extraction_matches_node_ladder() {
    // claim precedence, lowercasing, sanitiser, and the user-<stem>-<hex6> fallback
    assert_eq!(
        extract_user_identity(&json!({"sub": "s", "preferred_username": "Jane.Doe"}))
            .unwrap()
            .1,
        "jane-doe"
    );
    assert_eq!(
        extract_user_identity(&json!({"sub": "s", "nickname": "  x y  "}))
            .unwrap()
            .1,
        "x-y"
    );
    assert_eq!(
        extract_user_identity(&json!({"sub": "s", "name": "Ab"}))
            .unwrap()
            .1
            .len(),
        "user-ab-".len() + 6,
        "short names get the random fallback"
    );
    assert!(extract_user_identity(&json!({"sub": "s", "name": "Ab"}))
        .unwrap()
        .1
        .starts_with("user-ab-"));
    assert_eq!(
        extract_user_identity(&json!({"sub": "s", "email": "a.b+tag@d.io"}))
            .unwrap()
            .1,
        "a-b-tag"
    );
    // sub alone sanitises; long names slice at 32
    let long = "a".repeat(40);
    assert_eq!(
        extract_user_identity(&json!({"sub": long}))
            .unwrap()
            .1
            .len(),
        32
    );
    // sub required
    assert_eq!(
        extract_user_identity(&json!({})).unwrap_err(),
        "OIDC response is missing the required \"sub\" claim."
    );
    // configured claim name wins
    std::env::set_var("OIDC_USER_CLAIM", "custom_claim");
    assert_eq!(
        extract_user_identity(
            &json!({"sub": "s", "custom_claim": "Custom_Name", "preferred_username": "p"})
        )
        .unwrap()
        .1,
        "custom_name"
    );
    std::env::remove_var("OIDC_USER_CLAIM");
}

// ===========================================================================
// HTTP parity against routes/auth.js
// ===========================================================================

#[tokio::test]
async fn config_reports_flags_with_weak_etag() {
    let (r, _p) = build_router(&["auth"]);
    let (status, headers, body) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/config",
            headers: &[],
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "application/json; charset=utf-8");
    assert!(headers["etag"].to_str().unwrap().starts_with("W/\""));
    assert_eq!(
        body,
        "{\"registrationEnabled\":false,\"setupRequired\":true,\"oidcEnabled\":false,\"oidcProviderName\":\"Single Sign-On\"}"
    );
    // Express conditional-GET: matching weak ETag → 304, empty body.
    let etag = headers["etag"].to_str().unwrap().to_string();
    let (status, _, body) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/config",
            headers: &[("if-none-match", etag.clone())],
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert_eq!(body, String::new());
}

#[tokio::test]
async fn me_requires_token_and_serialises_req_user() {
    let (r, pool) = build_router(&["auth"]);
    pool.get()
        .unwrap()
        .execute_batch(
            "INSERT INTO users (id, username, password_hash, role, share_token, share_enabled, api_key) VALUES (1,'user1','oidc_locked:unused','admin','tok-1',1,'tok-api');
             INSERT INTO sessions (token, user_id, expires_at) VALUES ('tok-u1',1,'2999-01-01 00:00:00');")
        .unwrap();

    let (status, _, body) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/me",
            headers: &[],
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, "{\"error\":\"Access denied. No token provided.\"}");

    let (status, _, body) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/me",
            headers: &bearer("nope"),
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, "{\"error\":\"Invalid or expired session token.\"}");

    // req.user serialisation: exact middleware key order and defaults
    let (status, _, body) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/me",
            headers: &bearer("tok-u1"),
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        "{\"user\":{\"id\":1,\"username\":\"user1\",\"role\":\"admin\",\"share_token\":\"tok-1\",\"share_enabled\":1,\"api_key\":\"tok-api\",\"oidc_sub\":null,\"via_api_key\":false}}"
    );

    me_api_key_and_header_quirks(&r).await;
}

/// Second half of `me_requires_token_and_serialises_req_user`.
#[expect(
    clippy::missing_assert_message,
    reason = "integration-test helper: the #[test]-scope assert allowlist does not reach helpers; the fn name identifies the twin arm"
)]
async fn me_api_key_and_header_quirks(r: &axum::Router) {
    // API-key bearer authenticates reads with via_api_key=true
    let (status, _, body) = request(
        r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/me",
            headers: &bearer("tok-api"),
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["user"]["via_api_key"], true);

    // Node splits the header on single spaces: 'xyz' (no Bearer) has no [1]
    // segment → treated as missing.
    let mut h = vec![("authorization", "xyz".to_string())];
    let (status, _, _) = request(
        r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/me",
            headers: &h,
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    h[0] = ("authorization", "Bearer".to_string());
    let (status, _, _) = request(
        r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/me",
            headers: &h,
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn login_success_legacy_and_parser_quirks() {
    let (r, pool) = build_router(&["auth"]);
    seed_password_users(&pool);

    let (status, headers, body) = login(&r, "User2", "supersecret1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["ratelimit-limit"], "20");
    assert_eq!(headers["ratelimit-remaining"], "19");
    assert_eq!(headers["ratelimit-reset"], "900");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["message"], "Login successful");
    assert_eq!(v["user"]["username"], "user2"); // trimmed+lowered lookup, DB echo
    assert_eq!(v["user"]["role"], "member");
    assert_eq!(v["user"]["api_key"], ""); // NULL → ''
    let token = v["token"].as_str().unwrap().to_string();
    assert_eq!(token.len(), 64);
    assert!(token.chars().all(|c| c.is_ascii_hexdigit()));

    // legacy 10000-iteration hash verifies
    let (status, _, _) = login(&r, "user3", "legacypw").await;
    assert_eq!(status, StatusCode::OK);

    // wrong password and unknown user share one 401
    let (status, _, body) = login(&r, "user2", "wrong").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, "{\"error\":\"Invalid username or password\"}");
    let (status, _, body) = login(&r, "ghost", "whatever1").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, "{\"error\":\"Invalid username or password\"}");

    // missing fields → 400
    let (status, _, body) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "POST",
            uri: "/api/auth/login",
            headers: &json_ct(),
            body: Some("{\"username\":\"user2\"}".into()),
        },
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, "{\"error\":\"Username and password are required\"}");

    // the fresh session authenticates immediately
    let (status, _, _) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/me",
            headers: &bearer(&token),
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    login_parser_quirks(&r).await;
}

/// Second half of `login_success_legacy_and_parser_quirks`: body parser quirks.
#[expect(
    clippy::missing_assert_message,
    reason = "integration-test helper: the #[test]-scope assert allowlist does not reach helpers; the fn name identifies the twin arm"
)]
async fn login_parser_quirks(r: &axum::Router) {
    // express.json({strict:true}): scalar bodies are parse failures → generic 500
    for bad in ["5", "\"str\"", "true", "{bad"] {
        let (status, _, body) = request(
            r,
            TestRequest {
                peer: peer(),
                method: "POST",
                uri: "/api/auth/login",
                headers: &json_ct(),
                body: Some(bad.into()),
            },
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "body {bad}");
        assert_eq!(body, "{\"error\":\"Internal server error\"}");
    }

    // oversized body → 413 with the export/import text
    let big = format!(
        "{{\"username\":\"a\",\"password\":\"{}\"}}",
        "x".repeat(1024 * 1024)
    );
    let (status, _, body) = request(
        r,
        TestRequest {
            peer: peer(),
            method: "POST",
            uri: "/api/auth/login",
            headers: &json_ct(),
            body: Some(big),
        },
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        body,
        "{\"error\":\"Upload too large. Try exporting/importing in smaller batches.\"}"
    );
}

#[tokio::test]
async fn register_is_disabled_by_default() {
    let (r, _p) = build_router(&["auth"]);
    let (status, _, body) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "POST",
            uri: "/api/auth/register",
            headers: &json_ct(),
            body: Some("{\"username\":\"someone\",\"password\":\"goodpass123\"}".into()),
        },
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body,
        "{\"error\":\"Registration is disabled. Ask an administrator for an account.\"}"
    );
}

#[tokio::test]
async fn bootstrap_creates_owner_and_adopts_orphans() {
    let (r, pool) = build_router(&["auth"]);
    // Node runs every writer with PRAGMA foreign_keys=ON (db.js:56), so a
    // real orphan row is user_id IS NULL with a card_id that EXISTS in
    // card_cache — mint the parent card row first, exactly as the live DB
    // would have it.
    pool.get()
        .unwrap()
        .execute_batch(
            "INSERT INTO card_cache (id, name) VALUES ('orphan-1','Orphan Probe');
             INSERT INTO collection (card_id, quantity, user_id) VALUES ('orphan-1',1,NULL);",
        )
        .unwrap();

    let (status, _, body) = post_bootstrap(&r, "{\"password\":\"ownerpass123\"}").await;
    assert_eq!(status, StatusCode::CREATED);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["message"], "Setup complete");
    let keys: Vec<String> = v["user"].as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        [
            "username",
            "role",
            "share_token",
            "share_enabled",
            "api_key"
        ]
    );
    assert_eq!(v["user"]["username"], "admin");
    assert_eq!(v["user"]["role"], "admin");
    assert_eq!(v["user"]["share_enabled"], 0);
    assert_eq!(v["user"]["api_key"], "");
    let token = v["token"].as_str().unwrap().to_string();
    assert_eq!(token.len(), 64);

    // orphans adopted by the new owner
    let uid: i64 = pool
        .get()
        .unwrap()
        .query_row(
            "SELECT user_id FROM collection WHERE card_id='orphan-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let admin_id: i64 = pool
        .get()
        .unwrap()
        .query_row("SELECT id FROM users WHERE username='admin'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(uid, admin_id);

    // second attempt → 409
    let (status, _, body) = post_bootstrap(&r, "{\"password\":\"ownerpass123\"}").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body,
        "{\"error\":\"This instance is already set up. Log in instead.\"}"
    );

    // validations run BEFORE the count check (password first in source order)
    let (status, _, body) = post_bootstrap(&r, "{\"password\":\"short\"}").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        "{\"error\":\"Password must be at least 8 characters\"}"
    );
    let (status, _, body) = post_bootstrap(&r, "{}").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, "{\"error\":\"A password is required\"}");

    // the owner can log in and read /me
    let (status, _, _) = login(&r, "ADMIN", "ownerpass123").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/me",
            headers: &bearer(&token),
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn logout_and_api_key_round_trip() {
    let (r, pool) = build_router(&["auth"]);
    seed_password_users(&pool);
    let (status, _, body) = login(&r, "user2", "supersecret1").await;
    assert_eq!(status, StatusCode::OK);
    let token = serde_json::from_str::<Value>(&body).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();

    // authenticateToken precedes the logout handler
    let (status, _, body) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "POST",
            uri: "/api/auth/logout",
            headers: &[],
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, "{\"error\":\"Access denied. No token provided.\"}");

    // API keys are read-only for writes
    let (status, _, body) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "POST",
            uri: "/api/auth/logout",
            headers: &bearer("tok-api"),
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body,
        "{\"error\":\"API keys are read-only. Use a login session for this request.\"}"
    );

    // mint an API key (no limiter on this route in Node)
    let (status, headers, body) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "POST",
            uri: "/api/auth/api-key",
            headers: &bearer(&token),
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get("ratelimit-limit").is_none());
    let key = serde_json::from_str::<Value>(&body).unwrap()["api_key"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(key.starts_with("bnd_"));
    assert_eq!(key.len(), 4 + 48);

    // the key works for reads
    let (status, _, body) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/me",
            headers: &bearer(&key),
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["user"]["via_api_key"],
        true
    );

    api_key_revoke_and_logout(&r, &token, &key).await;
}

/// Second half of `logout_and_api_key_round_trip`: revoke, then logout.
#[expect(
    clippy::missing_assert_message,
    reason = "integration-test helper: the #[test]-scope assert allowlist does not reach helpers; the fn name identifies the twin arm"
)]
async fn api_key_revoke_and_logout(r: &axum::Router, token: &str, key: &str) {
    // revoke → key dead
    let (status, _, body) = request(
        r,
        TestRequest {
            peer: peer(),
            method: "DELETE",
            uri: "/api/auth/api-key",
            headers: &bearer(token),
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "{\"message\":\"API key revoked\"}");
    let (status, _, _) = request(
        r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/me",
            headers: &bearer(key),
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // logout kills the session (token taken from the Authorization header)
    let (status, _, body) = request(
        r,
        TestRequest {
            peer: peer(),
            method: "POST",
            uri: "/api/auth/logout",
            headers: &bearer(token),
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "{\"message\":\"Logged out successfully\"}");
    let (status, _, _) = request(
        r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/me",
            headers: &bearer(token),
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn settings_password_share_and_readonly_gating() {
    let (r, pool) = build_router(&["auth"]);
    seed_password_users(&pool);
    let (_, _, body) = login(&r, "user2", "supersecret1").await;
    let token = serde_json::from_str::<Value>(&body).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();

    // write with an API key → read-only 403 (no limiter, authenticateToken only)
    let (status, _, _) = put_settings(&r, "tok-api", "{\"share_enabled\":true}").await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // wrong current password
    let (status, _, body) = put_settings(
        &r,
        &token,
        "{\"password\":\"brandnewpass1\",\"current_password\":\"nope\"}",
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, "{\"error\":\"Current password is incorrect\"}");

    // short new password
    let (status, _, body) = put_settings(
        &r,
        &token,
        "{\"password\":\"short\",\"current_password\":\"supersecret1\"}",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        "{\"error\":\"Password must be at least 8 characters\"}"
    );

    // successful change
    let (status, _, body) = put_settings(
        &r,
        &token,
        "{\"password\":\"brandnewpass1\",\"current_password\":\"supersecret1\"}",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["message"], "Settings updated successfully");
    let keys: Vec<String> = v["user"].as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        [
            "username",
            "role",
            "share_token",
            "share_enabled",
            "api_key"
        ]
    );
    assert_eq!(v["user"]["username"], "user2");

    settings_after_password_change(&r, &token).await;
}

/// Second half of `settings_password_share_and_readonly_gating`.
#[expect(
    clippy::missing_assert_message,
    reason = "integration-test helper: the #[test]-scope assert allowlist does not reach helpers; the fn name identifies the twin arm"
)]
async fn settings_after_password_change(r: &axum::Router, token: &str) {
    // the OLD session survives (Node does not invalidate sessions)
    let (status, _, _) = request(
        r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/me",
            headers: &bearer(token),
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // new password works, old one does not
    let (status, _, _) = login(r, "user2", "brandnewpass1").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = login(r, "user2", "supersecret1").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // share_enabled coerces by JS truthiness; regenerate rotates the token
    let (status, _, body) = put_settings(
        r,
        token,
        "{\"share_enabled\":\"yes\",\"regenerate_share_token\":1}",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["user"]["share_enabled"], 1);
    assert_ne!(v["user"]["share_token"], "tok-2");
    assert_eq!(v["user"]["share_token"].as_str().unwrap().len(), 32);

    // falsy share_enabled → 0
    let (status, _, body) = put_settings(r, token, "{\"share_enabled\":0}").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["user"]["share_enabled"],
        0
    );
}

#[tokio::test]
async fn rate_limit_shared_bucket_per_ip() {
    let (r, _p) = build_router(&["auth"]);
    for i in 0..20 {
        let (status, headers, _) = request(
            &r,
            TestRequest {
                peer: peer(),
                method: "POST",
                uri: "/api/auth/login",
                headers: &json_ct(),
                body: Some("{\"username\":\"x\",\"password\":\"y\"}".into()),
            },
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "attempt {i}");
        assert_eq!(
            headers["ratelimit-remaining"].to_str().unwrap(),
            (19 - i).to_string()
        );
        assert_eq!(headers["ratelimit-policy"], "20;w=900");
    }
    let (status, headers, body) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "POST",
            uri: "/api/auth/login",
            headers: &json_ct(),
            body: Some("{\"username\":\"x\",\"password\":\"y\"}".into()),
        },
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        body,
        "{\"error\":\"Too many attempts. Please try again later.\"}"
    );
    assert_eq!(headers["ratelimit-remaining"], "0");
    assert_eq!(headers["retry-after"], headers["ratelimit-reset"]);

    // one shared bucket per IP: register is spent too
    let (status, _, _) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "POST",
            uri: "/api/auth/register",
            headers: &json_ct(),
            body: Some("{\"username\":\"zzz\",\"password\":\"goodpass123\"}".into()),
        },
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);

    // a different socket IP is unaffected
    let other: SocketAddr = "198.51.100.7:1234".parse().unwrap();
    let (status, _, _) = request(
        &r,
        TestRequest {
            peer: other,
            method: "POST",
            uri: "/api/auth/login",
            headers: &json_ct(),
            body: Some("{\"username\":\"x\",\"password\":\"y\"}".into()),
        },
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // unlimited routes keep working even with the peer's bucket burned
    let (status, _, _) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/config",
            headers: &[],
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn trust_proxy_changes_bucket_key() {
    std::env::set_var("TRUST_PROXY", "1");
    let (r, _p) = build_router(&["auth"]);
    std::env::remove_var("TRUST_PROXY");
    let mut headers = json_ct();
    headers.push(("x-forwarded-for", "198.51.100.55".into()));
    for _ in 0..20 {
        let (status, _, _) = request(
            &r,
            TestRequest {
                peer: peer(),
                method: "POST",
                uri: "/api/auth/login",
                headers: &headers,
                body: Some("{\"username\":\"x\",\"password\":\"y\"}".into()),
            },
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let (status, _, _) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "POST",
            uri: "/api/auth/login",
            headers: &headers,
            body: Some("{\"username\":\"x\",\"password\":\"y\"}".into()),
        },
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    // same socket, no XFF → different key (the socket IP)
    let (status, _, _) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "POST",
            uri: "/api/auth/login",
            headers: &json_ct(),
            body: Some("{\"username\":\"x\",\"password\":\"y\"}".into()),
        },
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn unknown_auth_paths_still_run_the_global_parser_then_proxy() {
    let (r, _p) = build_router(&["auth"]);
    // unknown path/method → proxy to Node (unreachable here → 502, no panic)
    let (status, _, _) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/whatever",
            headers: &[],
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let (status, _, _) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "PUT",
            uri: "/api/auth/login",
            headers: &[],
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    // but express.json ran first, so parser errors outrank the proxy hop
    let (status, _, body) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "POST",
            uri: "/api/auth/whatever",
            headers: &json_ct(),
            body: Some("{bad".into()),
        },
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, "{\"error\":\"Internal server error\"}");
}

#[tokio::test]
async fn trailing_slash_matches_like_express4() {
    let (r, _p) = build_router(&["auth"]);
    let (status, _, _) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/config/",
            headers: &[],
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn oidc_disabled_answers_like_node() {
    let (r, _p) = build_router(&["auth"]);
    for path in ["/api/auth/oidc/login", "/api/auth/oidc/callback"] {
        let (status, _, body) = request(
            &r,
            TestRequest {
                peer: peer(),
                method: "GET",
                uri: path,
                headers: &[],
                body: None,
            },
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        assert_eq!(body, "{\"error\":\"OIDC authentication is not enabled.\"}");
    }
}

// ===========================================================================
// TOTORO review fixes (REVIEW-auth.md M1, M2, L1, L2, L4)
// ===========================================================================

/// M1: Node takes a token only when the header startsWith('Bearer ')
/// (case-sensitive, one space) — other schemes are "No token provided".
#[tokio::test]
async fn bearer_requires_exact_prefix_like_node() {
    let (r, pool) = build_router(&["auth"]);
    pool.get()
        .unwrap()
        .execute_batch(
            "INSERT INTO users (id, username, password_hash, role, share_token, share_enabled, api_key) VALUES (1,'user1','oidc_locked:unused','admin','tok-1',1,'tok-api');
             INSERT INTO sessions (token, user_id, expires_at) VALUES ('tok-u1',1,'2999-01-01 00:00:00');")
        .unwrap();
    for hv in [
        "Token tok-u1",
        "bearer tok-u1",
        "Basic tok-u1",
        "BEARER tok-u1",
        "Bearer  tok-u1",
    ] {
        let h = vec![("authorization", hv.to_string())];
        let (status, _, body) = request(
            &r,
            TestRequest {
                peer: peer(),
                method: "GET",
                uri: "/api/auth/me",
                headers: &h,
                body: None,
            },
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{hv}");
        assert_eq!(
            body, "{\"error\":\"Access denied. No token provided.\"}",
            "{hv}"
        );
    }
    // split(' ')[1] after the prefix: trailing segments ignored.
    let h = vec![("authorization", "Bearer tok-u1 extra".to_string())];
    let (status, _, _) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "GET",
            uri: "/api/auth/me",
            headers: &h,
            body: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

/// M2: a key spray of live buckets must not cost an O(n) scan per hit.
#[test]
fn limiter_key_spray_is_amortised_and_semantics_hold() {
    let lim = FixedWindowLimiter::new(3, 900_000);
    let t0 = std::time::Instant::now();
    for i in 0..60_000u32 {
        lim.hit(&format!("k{i}"), 1_000);
    }
    for i in 60_000..80_000u32 {
        lim.hit(&format!("k{i}"), 2_000);
    }
    assert!(
        t0.elapsed() < std::time::Duration::from_secs(3),
        "spray took {:?}",
        t0.elapsed()
    );
    // window semantics unchanged after pruning cycles
    let v = lim.hit("k1", 3_000);
    assert_eq!((v.blocked, v.remaining, v.reset_secs), (false, 1, 898));
    // expired windows (pruned or not) restart fresh
    let v = lim.hit("k1", 1_000_000);
    assert_eq!((v.blocked, v.remaining, v.reset_secs), (false, 2, 900));
}

/// L4: proxy-addr returns the chosen hop verbatim when it doesn't parse.
#[test]
fn client_ip_key_hops_keeps_unparseable_entry() {
    let mut h = HeaderMap::new();
    h.insert("x-forwarded-for", "garbage".parse().unwrap());
    let p: SocketAddr = "127.0.0.1:5000".parse().unwrap();
    assert_eq!(client_ip_key(Some(p.ip()), &h, &Trust::Hops(1)), "garbage");
}

/// L1: a corrupted iteration count makes Node's pbkdf2Sync throw → 500,
/// immediately (never a multi-hour PBKDF2).
#[tokio::test]
async fn login_with_corrupted_hash_iterations_is_500_fast() {
    let (r, pool) = build_router(&["auth"]);
    pool.get()
        .unwrap()
        .execute_batch(
            "INSERT INTO users (id, username, password_hash, role, share_token, share_enabled) VALUES
              (1,'bad1','abc:0123456789abcdef:00','member','t1',0),
              (2,'bad2','0:0123456789abcdef:00','member','t2',0);",
        )
        .unwrap();
    for u in ["bad2", "bad1"] {
        let t0 = std::time::Instant::now();
        let (status, _, body) = request(
            &r,
            TestRequest {
                peer: peer(),
                method: "POST",
                uri: "/api/auth/login",
                headers: &json_ct(),
                body: Some(format!(
                    "{{\"username\":\"{u}\",\"password\":\"whatever1\"}}"
                )),
            },
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{u}");
        assert_eq!(body, "{\"error\":\"Login failed\"}");
        assert!(t0.elapsed() < std::time::Duration::from_secs(5));
    }
    // parseInt prefix semantics: '10000abc' → 10000 (legacy vector still verifies)
    assert!(scrybox_server::auth_support::verify_password(
        "legacypw",
        "10000abc:0123456789abcdef:725b920e3fbc3b4e902d65d5ad631559d2c6a789b459b70c0c3d1262d7ce493de420d2ee023c1e53fab08770458623691d70b9adece2a61ae871c0b595d3f76c"
    ));
}

/// L2: JS `.length` counts UTF-16 units — four emoji are 8 and pass the
/// length check (so a wrong current password yields 401, not 400);
/// `password: null` throws in Node → 500.
#[tokio::test]
async fn settings_password_length_is_utf16_and_null_is_500() {
    let (r, pool) = build_router(&["auth"]);
    seed_password_users(&pool);
    pool.get()
        .unwrap()
        .execute_batch("INSERT INTO sessions (token, user_id, expires_at) VALUES ('tok-u2',2,'2999-01-01 00:00:00');")
        .unwrap();
    let (status, _, body) = request(&r, TestRequest { peer: peer(), method: "PUT", uri: "/api/auth/settings", headers: &merge(&bearer("tok-u2"), &json_ct()), body: Some("{\"password\":\"\u{1F600}\u{1F600}\u{1F600}\u{1F600}\",\"current_password\":\"nope\"}".into()) })
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, "{\"error\":\"Current password is incorrect\"}");
    let (status, _, body) = request(
        &r,
        TestRequest {
            peer: peer(),
            method: "PUT",
            uri: "/api/auth/settings",
            headers: &merge(&bearer("tok-u2"), &json_ct()),
            body: Some("{\"password\":null}".into()),
        },
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, "{\"error\":\"Failed to update settings\"}");
}
