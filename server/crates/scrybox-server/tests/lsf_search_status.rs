//! local-scryfall `/cards/search` answers an empty page the way
//! api.scryfall.com does (issue #248, probed upstream): zero matches → 404
//! `not_found`, a page past the last → 422 `validation_error`. The portal
//! JSON API (`/api/search`, `/api/cards/search`) keeps its 200 empty list.
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy; clippy allow-*-in-tests does not reach helpers)"
)]

use std::path::PathBuf;

use axum::{body::Body, http::Request, Router};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

const NO_MATCH: &str = "q=%21%22no+such+card+zz%22";
const PAST_END: &str = "q=t%3Aland&page=999";

/// The fixture router plus the temp data dir it was loaded from (kept
/// alive for the test's lifetime).
fn router() -> (Router, tempfile::TempDir) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    std::fs::copy(
        root.join("server/crates/scrybox-server/tests/fixtures/lsf/default-cards.jsonl.gz"),
        tmp.path().join("default-cards.jsonl.gz"),
    )
    .unwrap();
    let opts = local_scryfall::BootOpts {
        data_dir: Some(tmp.path().to_path_buf()),
        vendored_dir: Some(root.join("local-scryfall/data")),
        dev_fallbacks: false,
        file_envs: false,
    };
    let ix = local_scryfall::load_index(&opts).unwrap();
    let static_dir = root.join("local-scryfall/static");
    let r = local_scryfall::router(local_scryfall::state(ix), static_dir.to_str().unwrap());
    (r, tmp)
}

async fn get(r: &Router, uri: &str) -> (u16, Value) {
    let res = r
        .clone()
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let st = res.status().as_u16();
    let b = res.into_body().collect().await.unwrap().to_bytes();
    (st, serde_json::from_slice(&b).unwrap())
}

#[tokio::test]
async fn scryfall_alias_answers_empty_pages_like_scryfall() {
    let (r, _tmp) = router();

    let (st, v) = get(&r, &format!("/cards/search?{NO_MATCH}")).await;
    assert_eq!(st, 404, "{v}");
    assert_eq!(v["object"], "error");
    assert_eq!(v["code"], "not_found");

    let (st, v) = get(&r, &format!("/cards/search?{PAST_END}")).await;
    assert_eq!(st, 422, "{v}");
    assert_eq!(v["object"], "error");
    assert_eq!(v["code"], "validation_error");

    // A page with cards on it is untouched.
    let (st, v) = get(&r, "/cards/search?q=t%3Aland").await;
    assert_eq!(st, 200, "{v}");
    assert!(!v["data"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn portal_api_keeps_200_empty_list() {
    let (r, _tmp) = router();
    for path in ["/api/search", "/api/cards/search"] {
        let (st, v) = get(&r, &format!("{path}?{NO_MATCH}")).await;
        assert_eq!(st, 200, "{path} no match: {v}");
        assert_eq!(v["total_cards"], 0, "{path}");
        assert!(v["data"].as_array().unwrap().is_empty(), "{path}");

        let (st, v) = get(&r, &format!("{path}?{PAST_END}")).await;
        assert_eq!(st, 200, "{path} past end: {v}");
        assert!(v["data"].as_array().unwrap().is_empty(), "{path}");
    }
}
