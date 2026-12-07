//! Issue #242 — `order:`/`direction:` inside `q` sort the results.
//!
//! Scryfall docs/syntax (Display Keywords): "Change how results are sorted
//! with order:cmc, ...". Probed upstream: `order:cmc` / `dir:desc` in `q`
//! sort, in-query knobs beat the URL `order`/`dir`, a bad in-query value is
//! ignored, and `-order:cmc` still sorts without filtering. Only the
//! primary sort key is asserted, never tie order.
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy; clippy allow-*-in-tests does not reach helpers)"
)]

use std::path::PathBuf;

use axum::{body::Body, http::Request};
use http_body_util::BodyExt;
use tower::ServiceExt;

type Router = axum::Router;

fn router() -> Router {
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
    let ix = local_scryfall::load_index(&opts).expect("fixture index");
    let static_dir = root.join("local-scryfall/static");
    local_scryfall::router(local_scryfall::state(ix), static_dir.to_str().unwrap())
}

/// (name, cmc) of every card on the first page.
async fn search(r: &Router, query: &str) -> Vec<(String, f64)> {
    let res = r
        .clone()
        .oneshot(
            Request::get(format!("/cards/search?{query}&limit=500"))
                .header("host", "h:1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let b = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["has_more"], false, "{query}: must fit one page");
    v["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["name"].as_str().unwrap().to_string(),
                c["cmc"].as_f64().unwrap(),
            )
        })
        .collect()
}

fn cmcs(rows: &[(String, f64)]) -> Vec<f64> {
    rows.iter().map(|r| r.1).collect()
}

fn names_sorted(rows: &[(String, f64)]) -> Vec<String> {
    let mut n: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
    n.sort();
    n
}

#[tokio::test]
async fn order_and_direction_inside_q_sort_by_primary_key() {
    let r = router();
    let base = search(&r, "q=t%3Acreature").await;
    assert!(base.len() > 2, "fixture needs several creatures");
    assert!(
        !cmcs(&base).is_sorted(),
        "fixture must not already be in cmc order, or the test is vacuous"
    );

    for q in [
        "q=t%3Acreature%20order%3Acmc",
        "q=t%3Acreature%20sort%3Acmc",
        // in-query knob overrides the URL param (probed upstream)
        "q=t%3Acreature%20order%3Acmc&order=name",
        "q=t%3Acreature%20order%3Acmc%20dir%3Aasc&dir=desc",
        // negated knob still sorts and filters nothing (probed upstream)
        "q=t%3Acreature%20-order%3Acmc",
        // a bad in-query value is ignored; the URL setting stays
        "q=t%3Acreature%20order%3Abogus&order=cmc",
    ] {
        let rows = search(&r, q).await;
        assert_eq!(
            names_sorted(&rows),
            names_sorted(&base),
            "{q}: same match set"
        );
        assert!(cmcs(&rows).is_sorted(), "{q}: cmc ascending: {rows:?}");
    }

    for q in [
        "q=t%3Acreature%20order%3Acmc%20direction%3Adesc",
        "q=t%3Acreature%20order%3Acmc%20dir%3Adesc",
        "q=t%3Acreature%20order%3Acmc%20dir%3Abogus&dir=desc",
    ] {
        let rows = search(&r, q).await;
        assert_eq!(
            names_sorted(&rows),
            names_sorted(&base),
            "{q}: same match set"
        );
        let mut rev = cmcs(&rows);
        rev.reverse();
        assert!(rev.is_sorted(), "{q}: cmc descending: {rows:?}");
    }
}
