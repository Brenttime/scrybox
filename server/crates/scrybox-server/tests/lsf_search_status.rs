//! The standalone `scryfall-api` router answers an empty `/cards/search`
//! page the way api.scryfall.com does (issue #248, probed upstream): zero
//! matches → 404 `not_found`, a page past the last → 422
//! `validation_error`. Its portal JSON API (`/api/search`,
//! `/api/cards/search`) and every search path of the router Scrybox serves
//! in-process keep the 200 empty list Scrybox's own callers rely on.
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy; clippy allow-*-in-tests does not reach helpers)"
)]

use std::path::PathBuf;
use std::sync::Arc;

use axum::{body::Body, http::Request, Router};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

const NO_MATCH: &str = "q=%21%22no+such+card+zz%22";
const PAST_END: &str = "q=t%3Aland&page=999";

/// The fixture router plus the temp data dir it was loaded from (kept
/// alive for the test's lifetime).
fn routers() -> (Router, Router, tempfile::TempDir) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .unwrap();
    let data_dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        root.join("server/crates/scrybox-server/tests/fixtures/lsf/default-cards.jsonl.gz"),
        data_dir.path().join("default-cards.jsonl.gz"),
    )
    .unwrap();
    let opts = local_scryfall::BootOpts {
        data_dir: Some(data_dir.path().to_path_buf()),
        vendored_dir: Some(root.join("local-scryfall/data")),
        dev_fallbacks: false,
        file_envs: false,
    };
    let ix = local_scryfall::load_index(&opts).unwrap();
    let static_dir = root.join("local-scryfall/static");
    let state = local_scryfall::state(ix);
    let dir = static_dir.to_str().unwrap();
    let public = local_scryfall::scryfall_router(Arc::clone(&state), dir);
    let inproc = local_scryfall::router(state, dir);
    (public, inproc, data_dir)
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
async fn standalone_cards_search_answers_empty_pages_like_scryfall() {
    let (r, _inproc, _data_dir) = routers();

    let (st, v) = get(&r, &format!("/cards/search?{NO_MATCH}")).await;
    assert_eq!(st, 404, "{v}");
    assert_eq!(v["object"], "error");
    assert_eq!(v["code"], "not_found");
    assert_eq!(v["status"], 404);

    let (st, v) = get(&r, &format!("/cards/search?{PAST_END}")).await;
    assert_eq!(st, 422, "{v}");
    assert_eq!(v["object"], "error");
    assert_eq!(v["code"], "validation_error");
    assert_eq!(v["status"], 422);

    // A page with cards on it is untouched.
    let (st, v) = get(&r, "/cards/search?q=t%3Aland").await;
    assert_eq!(st, 200, "{v}");
    assert!(v["data"].as_array().is_some_and(|d| !d.is_empty()), "{v}");
}

#[tokio::test]
async fn portal_api_and_inproc_router_keep_200_empty_list() {
    let (public, inproc, _data_dir) = routers();
    let cases = [
        (&public, "/api/search"),
        (&public, "/api/cards/search"),
        (&inproc, "/api/search"),
        (&inproc, "/api/cards/search"),
        (&inproc, "/cards/search"),
    ];
    for (r, path) in cases {
        let (st, v) = get(r, &format!("{path}?{NO_MATCH}")).await;
        assert_eq!(st, 200, "{path} no match: {v}");
        assert_eq!(v["total_cards"], 0, "{path}");
        assert_eq!(v["data"], json!([]), "{path}");

        let (st, v) = get(r, &format!("{path}?{PAST_END}")).await;
        assert_eq!(st, 200, "{path} past end: {v}");
        assert_eq!(v["data"], json!([]), "{path}");
    }
}
