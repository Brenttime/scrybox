//! TOTORO mono — the local Scryfall engine IN-PROCESS (hermetic proof).
//!
//! One test function: the engine, the Scry client env and the portal gate
//! are process-global (env + `OnceLock`), so every arm runs sequentially.
//!
//! * Red/green inside the test: with the in-process engine NOT configured
//!   (the pre-mono default) the portal answers the 502 "Card portal
//!   unavailable" arm and the sidecar walk base is None; with
//!   `SCRYBOX_LSF_DATA_DIR` set (and no external URL) the very same legs are
//!   answered by the engine without any socket.
//! * Self-differential: the same index served by the STANDALONE router
//!   (`scryfall-api` bin's router, over TCP like the sidecar) vs the
//!   in-process `ScryfallEngine` — status, content-type, cache-control and
//!   body bytes must be identical for every probe.
//! * Explicit external URL keeps the HTTP fallback (`SCRYBOX_SIDECAR_URL` /
//!   `LOCAL_SCRYFALL_URL` win over the in-process sentinel).
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy; clippy allow-*-in-tests does not reach helpers)"
)]

use std::{collections::BTreeSet, path::PathBuf, time::Duration};

use axum::{body::Body, http::Request, Router};
use http_body_util::BodyExt;
use tower::ServiceExt;

use scrybox_server::{app, lsf, AppState, Config};

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .unwrap()
}

fn cfg_with(routes: &[&str], dir: &std::path::Path) -> Config {
    rusqlite::Connection::open(dir.join("t.db")).unwrap();
    std::env::set_var("SCRYBOX_NODE_UPSTREAM", "");
    let mut c = Config::from_env().unwrap();
    c.rust_routes = routes
        .iter()
        .map(ToString::to_string)
        .collect::<BTreeSet<_>>();
    c.db_path = Some(dir.join("t.db"));
    c
}

async fn collect(res: axum::response::Response) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let status = res.status().as_u16();
    let keep = ["content-type", "cache-control", "location"];
    let mut h: Vec<(String, String)> = res
        .headers()
        .iter()
        .filter(|(k, _)| keep.contains(&k.as_str()))
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
        .collect();
    h.sort();
    let b = res.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, h, scrub(&b))
}

/// `took_ms` is wall-clock timing — the only field two runs of the same
/// handler may legitimately disagree on. Everything else is compared raw.
fn scrub(b: &[u8]) -> Vec<u8> {
    let re = regex::bytes::Regex::new(r#""took_ms":[0-9.]+"#).unwrap();
    re.replace_all(b, &b"\"took_ms\":0"[..]).into_owned()
}

async fn http_get(addr: std::net::SocketAddr, path: &str) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let client = hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
        .build_http::<Body>();
    let req = Request::get(format!("http://{addr}{path}"))
        .header("host", "scryfall-local:8420")
        .body(Body::empty())
        .unwrap();
    let res = client.request(req).await.unwrap();
    collect(res.map(Body::new)).await
}

async fn inproc_get(path: &str) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let client = hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
        .build_http::<Body>();
    let req = Request::get(format!("{}{path}", lsf::INPROC_BASE))
        .body(Body::empty())
        .unwrap();
    collect(
        lsf::send(&client, req)
            .await
            .expect("in-process engine answered"),
    )
    .await
}

/// The probe corpus for the self-differential arm (searches, portal static
/// files, misses) — one shape per category the standalone router answers.
const PROBES: [&str; 28] = [
    "/cards/search?q=bolt",
    "/cards/search?q=lightning%20bolt",
    "/cards/search?q=t%3Acreature",
    "/cards/search?q=c%3Ag%20t%3Aelf",
    "/cards/search?q=unique%3Aprints%20forest",
    "/cards/search?q=is%3Aland",
    "/cards/search?q=cmc%3E%3D3",
    "/cards/search?q=o%3A%22draw%20a%20card%22",
    "/cards/search?q=bolt&order=released",
    "/cards/search?q=island&unique=prints&page=2",
    "/cards/search?q=xyzzynotacard",
    "/cards/search?q=%28",
    "/cards/search?q=",
    "/cards/search?q=!%22Fire%20//%20Ice%22",
    "/api/search?q=opt",
    "/api/cards/search?q=lotus",
    "/api/suggest?q=light",
    "/api/suggest?q=s",
    "/api/sets",
    "/sets",
    "/cards/named-nope",
    "/api/card/nope",
    "/index.html",
    "/app.js",
    "/styles.css",
    "/sets.html",
    "/sets/lea",
    "/nope.txt",
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inprocess_engine_replaces_sidecar_byte_identically() {
    for key in [
        "LOCAL_SCRYFALL_URL",
        "SCRYBOX_SIDECAR_URL",
        "SCRYFALL_DATA_DIR",
        "SCRYBOX_LSF_DATA_DIR",
        "SCRYBOX_LSF",
    ] {
        std::env::remove_var(key);
    }
    std::env::set_var("LOCAL_WEB_PORTAL_ENABLED", "true");
    std::env::set_var("LOCAL_SCRYFALL_ENABLED", "true");

    // ---------------- RED arm: engine not configured (pre-mono default) ----
    let tmp = tempfile::tempdir().unwrap();
    red_arm_engine_not_configured(tmp.path()).await;

    // ---------------- GREEN arm: in-process engine ------------------------
    let eng = green_arm_start_inproc_engine(tmp.path()).await;
    let state = green_arm_env_selects_sentinel(tmp.path());
    green_arm_scry_and_walk_answer_inprocess(&state).await;
    green_arm_portal_served_by_same_binary(tmp.path()).await;
    self_differential_vs_standalone(eng).await;
}

/// RED arm: with the in-process engine NOT configured the portal answers the
/// 502 "Card portal unavailable" arm and the sidecar walk base is None.
async fn red_arm_engine_not_configured(dir: &std::path::Path) {
    assert!(
        !lsf::inproc_configured(),
        "expected !lsf::inproc_configured()"
    );
    let cfg = cfg_with(&["static_assets"], dir);
    assert_eq!(
        cfg.sidecar_url, None,
        "no engine, no explicit URL -> no walk base"
    );
    let router: Router = app(AppState::new(cfg));
    let (status, _, body) = collect(
        router
            .oneshot(
                Request::get("/scryfall-portal/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        status, 502,
        "pre-mono: unreachable sidecar -> portal unavailable"
    );
    assert!(
        String::from_utf8_lossy(&body).contains("Card portal unavailable"),
        "expected String::from_utf8_lossy(&body).contains('Card portal unavailable')"
    );
}

/// GREEN arm setup: seed the data dir with the fixture index, boot the
/// engine in-process and await readiness.
async fn green_arm_start_inproc_engine(
    dir: &std::path::Path,
) -> &'static std::sync::Arc<lsf::InProcessEngine> {
    let root = repo();
    let data_dir = dir.join("scryfall-data");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::copy(
        root.join("server/crates/scrybox-server/tests/fixtures/lsf/default-cards.jsonl.gz"),
        data_dir.join("default-cards.jsonl.gz"),
    )
    .unwrap();
    std::env::set_var("SCRYBOX_LSF_DATA_DIR", &data_dir);
    std::env::set_var("SCRYBOX_LSF_FETCH", "off");
    std::env::set_var("SCRYBOX_LSF_REFRESH_AT", "off");
    std::env::set_var("SCRYBOX_LSF_STATIC_DIR", root.join("local-scryfall/static"));
    std::env::set_var("SCRYBOX_LSF_VENDORED_DIR", root.join("local-scryfall/data"));
    assert!(
        lsf::inproc_configured(),
        "expected lsf::inproc_configured()"
    );
    lsf::start_from_env();
    assert!(
        lsf::wait_ready(Duration::from_secs(120)).await,
        "engine never became ready"
    );
    let engine = lsf::inproc().unwrap();
    assert!(
        engine.first_ready_ms() > 0,
        "expected engine.first_ready_ms() > 0"
    );
    engine
}

/// Config / Scry env pick the in-process sentinel... but an explicit external
/// URL keeps the HTTP fallback. Returns the app state built on the sentinel.
fn green_arm_env_selects_sentinel(dir: &std::path::Path) -> AppState {
    let cfg = cfg_with(&["static_assets"], dir);
    assert_eq!(
        cfg.sidecar_url.as_deref(),
        Some(lsf::INPROC_BASE),
        "expected cfg.sidecar_url.as_deref(), Some(lsf::INPROC_BASE)"
    );
    let state = AppState::new(cfg);
    assert_eq!(
        state.scry.env().local_url,
        lsf::INPROC_BASE,
        "expected state.scry.env().local_url, lsf::INPROC_BASE"
    );
    std::env::set_var("SCRYBOX_SIDECAR_URL", "http://10.9.9.9:8420/");
    std::env::set_var("LOCAL_SCRYFALL_URL", "http://10.9.9.9:8420");
    assert_eq!(
        Config::from_env().unwrap().sidecar_url.as_deref(),
        Some("http://10.9.9.9:8420"),
        "expected Config::from_env().unwrap().sidecar_url.as_deref(), Some('http://10.9.9.9:8420')"
    );
    assert_eq!(
        scrybox_server::scryfall::ScryEnv::from_env().local_url,
        "http://10.9.9.9:8420",
        "expected scrybox_server::scryfall::ScryEnv::from_env().local_url, 'http://10.9.9.9:8420'"
    );
    std::env::remove_var("SCRYBOX_SIDECAR_URL");
    std::env::remove_var("LOCAL_SCRYFALL_URL");
    state
}

/// Scry client (`LOCAL_SCRYFALL` swap) and the sidecar walk leg: no socket,
/// the engine answers.
async fn green_arm_scry_and_walk_answer_inprocess(state: &AppState) {
    let search = state
        .scry
        .get(
            "https://api.scryfall.com/cards/search?q=bolt",
            &scrybox_server::scryfall::ScryOpts::default(),
        )
        .await
        .expect("scry via in-process engine")
        .expect("json");
    assert!(search["total_cards"].as_u64().unwrap() >= 1, "{search}");
    assert!(search["data"].as_array().unwrap().iter().any(|card| card["name"] == "Lightning Bolt"), "expected search['data'].as_array().unwrap().iter().any(|card| card['name'] == 'Lightning Bolt')");

    let walk = scrybox_server::sidecar::walk_name(
        state,
        &scrybox_server::sidecar::NameWalkRequest {
            base: lsf::INPROC_BASE,
            clean_name: "Lightning Bolt",
            lang_name: "English",
            offset: 0,
            limit: 50,
        },
    )
    .await
    .ok()
    .expect("walk answered in-process");
    assert_eq!(walk.source, "scryfall", "expected walk.source, 'scryfall'");
    assert_ne!(
        walk.cards,
        Vec::<serde_json::Value>::new(),
        "expected walk.cards, Vec::<serde_json::Value>::new()"
    );
}

/// Portal through the scrybox app: served from the same binary.
async fn green_arm_portal_served_by_same_binary(dir: &std::path::Path) {
    let router: Router = app(AppState::new(cfg_with(&["static_assets"], dir)));
    let (code, _, body) = collect(
        router
            .clone()
            .oneshot(
                Request::get("/scryfall-portal/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(code, 200, "expected code, 200");
    let html = String::from_utf8_lossy(&body);
    assert!(
        html.contains("/scryfall-portal/"),
        "portal HTML rewritten onto the prefix"
    );
    let (code, _, body) = collect(
        router
            .oneshot(
                Request::get("/scryfall-portal/api/search?q=opt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(code, 200, "expected code, 200");
    assert!(
        String::from_utf8_lossy(&body).contains("\"Opt\""),
        "expected String::from_utf8_lossy(&body).contains(''Opt'')"
    );
}

/// Self-differential: the same index served by the STANDALONE router (over
/// TCP like the sidecar) vs the in-process engine — status, headers and body
/// bytes must be identical for every probe.
async fn self_differential_vs_standalone(eng: &lsf::InProcessEngine) {
    let static_dir = repo().join("local-scryfall/static");
    let opts = eng.boot_opts();
    let ix = local_scryfall::load_index(&opts).unwrap();
    let standalone =
        local_scryfall::router(local_scryfall::state(ix), static_dir.to_str().unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, standalone).await.unwrap() });

    let mut diffs = Vec::new();
    for probe in PROBES {
        let inproc = inproc_get(probe).await;
        let sidecar = http_get(addr, probe).await;
        if inproc != sidecar {
            let at = inproc
                .2
                .iter()
                .zip(sidecar.2.iter())
                .position(|(x, y)| x != y)
                .unwrap_or(inproc.2.len().min(sidecar.2.len()));
            let lo = at.saturating_sub(60);
            diffs.push(format!(
                "{probe}: inproc {} {:?} {}B vs standalone {} {:?} {}B @{at}: {:?} | {:?}",
                inproc.0,
                inproc.1,
                inproc.2.len(),
                sidecar.0,
                sidecar.1,
                sidecar.2.len(),
                String::from_utf8_lossy(&inproc.2[lo..(at + 60).min(inproc.2.len())]),
                String::from_utf8_lossy(&sidecar.2[lo..(at + 60).min(sidecar.2.len())])
            ));
        }
    }
    // A real card id from the engine, by id + collection POST.
    let (_, _, body) = inproc_get("/cards/search?q=bolt").await;
    let first: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let card_id = first["data"][0]["id"].as_str().unwrap().to_string();
    let (inproc, sidecar) = (
        inproc_get(&format!("/cards/{card_id}")).await,
        http_get(addr, &format!("/cards/{card_id}")).await,
    );
    assert_eq!(inproc.0, 200, "expected inproc.0, 200");
    if inproc != sidecar {
        diffs.push(format!("/cards/{card_id} differs"));
    }
    assert!(
        diffs.is_empty(),
        "in-process vs standalone diffs:\n{}",
        diffs.join("\n")
    );
}
