//! Cross-user replay of a WARM collection-scope q answer
//! (`/api/search?scope=collection&q=…`). The q leg caches its answer; the
//! user must be part of that cache identity, and one user's ETag must never
//! replay as a 304 for another user's (different) holdings. Public-route
//! only, so it survives the collq params refactor (#197).

use crate::harness::{get, now_ms, router_for_sidecar_mode, seed_cqc, seeded_db, CqcSeed};
use crate::stubs::spawn_fake_node;
use axum::http::{header, StatusCode};
use rusqlite::Connection;
use serde_json::Value;

const URL: &str = "/api/search?scope=collection&q=sol%20ring&limit=60&page=1";

fn rows_of(body: &[u8]) -> Vec<(i64, i64)> {
    let v: Value = serde_json::from_slice(body).unwrap();
    v.as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["entry_id"].as_i64().unwrap(),
                r["quantity"].as_i64().unwrap(),
            )
        })
        .collect()
}

#[tokio::test]
async fn collq_warm_answer_never_replays_across_users() {
    let dir = tempfile::tempdir().unwrap();
    let path = seeded_db(dir.path());
    // Durable match list so no sidecar walk is needed (none is wired).
    seed_cqc(
        &path,
        &CqcSeed {
            query: "sol ring",
            lang: "en",
            names: r#"["sol ring"]"#,
            total: 4,
            complete: 1,
            resolved_at: now_ms(),
        },
    );
    Connection::open(&path)
        .unwrap()
        .execute_batch(
            "INSERT INTO sessions (token, user_id, expires_at) VALUES ('tok-u2', 2, '2099-01-01 00:00:00');",
        )
        .unwrap();
    let upstream = spawn_fake_node().await;
    let r = router_for_sidecar_mode(path, &["search"], &format!("http://{upstream}"));

    // User 1 (entries 1,2,3: cc1 x2, cc6 x1, cc7 x1), twice so it is warm.
    let u1 = [("authorization", "Bearer tok-session")];
    let (s, _h, _b) = get(&r, URL, &u1).await;
    assert_eq!(s, StatusCode::OK);
    let (s, h1, b1) = get(&r, URL, &u1).await;
    assert_eq!(s, StatusCode::OK);
    assert!(h1.get("x-node").is_none(), "user 1 must be served natively");
    assert_eq!(rows_of(&b1), vec![(1, 2), (2, 1), (3, 1)]);

    // User 2 (entry 4: cc1 x5) on the same URL, replaying user 1's ETag
    // when one is sent: must get its OWN rows, never a 304 or user 1's body.
    let etag = h1
        .get(header::ETAG)
        .map(|v| v.to_str().unwrap().to_string());
    let mut u2 = vec![("authorization", "Bearer tok-u2")];
    if let Some(tag) = etag.as_deref() {
        u2.push(("if-none-match", tag));
    }
    let (s, h2, b2) = get(&r, URL, &u2).await;
    assert_eq!(s, StatusCode::OK, "user 1's ETag replayed for user 2");
    assert!(h2.get("x-node").is_none(), "user 2 must be served natively");
    assert_eq!(h2["x-total-count"], "1");
    assert_eq!(rows_of(&b2), vec![(4, 5)]);
    if let (Some(t1), Some(t2)) = (etag.as_deref(), h2.get(header::ETAG)) {
        assert_ne!(t2.to_str().unwrap(), t1, "different bodies, same ETag");
    }

    // And user 1 is still served its own rows afterwards.
    let (s, _h, b) = get(&r, URL, &u1).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(rows_of(&b), vec![(1, 2), (2, 1), (3, 1)]);
}
