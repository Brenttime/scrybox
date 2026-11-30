//! TOTORO mono — LIVE differential: the in-process engine vs the running
//! `scryfall-local` sidecar container (the production engine).
//!
//! Gated on two envs (SKIPs loudly otherwise — it needs the live sidecar
//! and a copy of ITS bulk data, which only exist on the docker host):
//!   `SCRYBOX_LSF_DIFF_URL`   e.g. `<http://172.29.0.2:8420>` (docker inspect scryfall-local)
//!   `SCRYBOX_LSF_DIFF_DATA`  a COPY of the sidecar's `/data` (same files it booted from)
//! Optional `SCRYBOX_LSF_DIFF_REPORT=<path>` writes a JSON summary.
//!
//! Corpus: `tests/fixtures/scryq_expected.json` (291 Scryfall-syntax queries
//! shared with the scryq differential) + `tests/fixtures/lsf/diff_queries.json`
//! (`local-scryfall/tests.sh` queries + side-index/price/edge-case extras),
//! deduped; each as /cards/search page 1, a third also with page=2 /
//! unique=prints / order variants, plus suggest, card-by-id,
//! /cards/collection POST, /sets, /api/sets, /api/set/{code} and the static
//! portal files. Per request: status, content-type, cache-control and the
//! FULL body bytes (only `took_ms` wall-clock scrubbed); for searches the
//! ids, their order and `total_cards` are additionally tallied.
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy; clippy allow-*-in-tests does not reach helpers)"
)]
#![expect(
    clippy::print_stderr,
    reason = "eprintln! is the SKIP/progress report of this live-differential harness (SB012 targets server code only)"
)]

use std::time::{Duration, Instant};

use axum::{body::Body, http::Request};
use http_body_util::BodyExt;
use serde_json::Value;

use scrybox_server::lsf;
use scrybox_server::scryfall::ScryOpts;

type Resp = (u16, Vec<(String, String)>, Vec<u8>);

/// Two fields the SIDECAR ITSELF does not reproduce request-to-request:
/// `took_ms` (wall clock) and the query-param ORDER inside `self` /
/// `next_page` (`api.rs` `page_link` iterates a std `HashMap` — `RandomState` —
/// so the live container answers `?dir=asc&q=..&order=..` on one request
/// and `?order=..&q=..&dir=asc` on the next; measured with curl x4). The
/// params themselves are compared — only their order is canonicalised.
fn scrub(b: &[u8]) -> Vec<u8> {
    let re = regex::bytes::Regex::new(r#""took_ms":[0-9.]+"#).unwrap();
    let b = re.replace_all(b, &b"\"took_ms\":0"[..]).into_owned();
    let link = regex::bytes::Regex::new(r#""(self|next_page)":"([^"?]*)\?([^"]*)""#).unwrap();
    link.replace_all(&b, |c: &regex::bytes::Captures<'_>| {
        let q = String::from_utf8_lossy(&c[3]).into_owned();
        let mut parts: Vec<&str> = q.split('&').collect();
        let last = parts.pop().unwrap_or(""); // page/offset always appended last
        parts.sort_unstable();
        parts.push(last);
        format!(
            "\"{}\":\"{}?{}\"",
            String::from_utf8_lossy(&c[1]),
            String::from_utf8_lossy(&c[2]),
            parts.join("&")
        )
        .into_bytes()
    })
    .into_owned()
}

async fn collect(res: axum::response::Response) -> Resp {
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

fn enc(s: &str) -> String {
    scrybox_server::sidecar::encode_uri_component(s)
}

/// Build the exact request both engines must answer (the sidecar's own
/// host header and UA; JSON content-type only on POST legs).
fn build_request(base: &str, path: &str, post: Option<&String>) -> Request<Body> {
    let method = if post.is_some() { "POST" } else { "GET" };
    let mut builder = Request::builder()
        .method(method)
        .uri(format!("{base}{path}"))
        .header("host", "scryfall-local:8420")
        .header("user-agent", "Scrybox/1.0");
    if post.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    builder
        .body(post.cloned().map_or_else(Body::empty, Body::from))
        .unwrap()
}

/// One in-process-vs-live request pair plus the accumulated byte-diff report.
struct DiffHarness {
    client: hyper_util::client::legacy::Client<
        hyper_util::client::legacy::connect::HttpConnector,
        Body,
    >,
    live: String,
    diffs: Vec<String>,
    requests: usize,
}

impl DiffHarness {
    fn new(live: String) -> Self {
        Self {
            client: hyper_util::client::legacy::Client::builder(
                hyper_util::rt::TokioExecutor::new(),
            )
            .build_http::<Body>(),
            live,
            diffs: Vec::new(),
            requests: 0,
        }
    }

    /// The same request against both engines: in-process sentinel, then live.
    async fn both(&self, path: &str, post: Option<String>) -> (Resp, Resp) {
        let inproc = collect(
            lsf::send(
                &self.client,
                build_request(lsf::INPROC_BASE, path, post.as_ref()),
            )
            .await
            .expect("inproc"),
        )
        .await;
        let live = collect(
            self.client
                .request(build_request(&self.live, path, post.as_ref()))
                .await
                .expect("live sidecar")
                .map(Body::new),
        )
        .await;
        (inproc, live)
    }

    /// Record one byte-comparison (status, headers and scrubbed body).
    fn compare(&mut self, what: &str, a: &Resp, b: &Resp) {
        self.requests += 1;
        if a == b {
            return;
        }
        let at =
            a.2.iter()
                .zip(b.2.iter())
                .position(|(x, y)| x != y)
                .unwrap_or(a.2.len().min(b.2.len()));
        let lo = at.saturating_sub(80);
        self.diffs.push(format!(
            "{what}: inproc {} {:?} {}B vs live {} {:?} {}B @{at}: {:?} | {:?}",
            a.0,
            a.1,
            a.2.len(),
            b.0,
            b.1,
            b.2.len(),
            String::from_utf8_lossy(&a.2[lo..(at + 80).min(a.2.len())]),
            String::from_utf8_lossy(&b.2[lo..(at + 80).min(b.2.len())])
        ));
    }
}

/// The deduped query corpus: the scryq expected table plus the local
/// sidecar test-suite queries.
fn load_corpus() -> Vec<String> {
    let mut queries: Vec<String> = Vec::new();
    let corpus: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/scryq_expected.json")).unwrap();
    queries.extend(corpus.iter().map(|r| r["q"].as_str().unwrap().to_string()));
    let extra: Vec<String> =
        serde_json::from_str(include_str!("fixtures/lsf/diff_queries.json")).unwrap();
    queries.extend(extra);
    let mut seen = std::collections::HashSet::new();
    queries.retain(|q| seen.insert(q.clone()));
    queries
}

/// Search-phase tallies the summary reports (id order, totals, non-empties).
#[derive(Default)]
struct SearchTally {
    searches: usize,
    id_order_equal: usize,
    totals_equal: usize,
    nonempty: usize,
    ids_seen: Vec<String>,
}

fn card_ids(j: Option<&Value>) -> Vec<String> {
    j.and_then(|j| j["data"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|c| c["id"].as_str().map(str::to_string))
        .collect()
}

fn total_cards(j: Option<&Value>) -> Option<Value> {
    j.map(|j| j["total_cards"].clone())
}

async fn run_search_corpus(h: &mut DiffHarness, queries: &[String]) -> SearchTally {
    let mut tally = SearchTally::default();
    for (i, q) in queries.iter().enumerate() {
        let mut variants = vec![format!("/cards/search?q={}", enc(q))];
        if i % 3 == 0 {
            variants.push(format!("/cards/search?q={}&page=2", enc(q)));
            variants.push(format!("/cards/search?q={}&unique=prints", enc(q)));
            variants.push(format!("/cards/search?q={}&order=released&dir=asc", enc(q)));
        }
        for path in variants {
            let (a, b) = h.both(&path, None).await;
            tally.searches += 1;
            let ja: Option<Value> = serde_json::from_slice(&a.2).ok();
            let jb: Option<Value> = serde_json::from_slice(&b.2).ok();
            let (ia, ib) = (card_ids(ja.as_ref()), card_ids(jb.as_ref()));
            if ia == ib {
                tally.id_order_equal += 1;
            }
            if total_cards(ja.as_ref()) == total_cards(jb.as_ref()) {
                tally.totals_equal += 1;
            }
            let has_ids = !ia.is_empty();
            tally.nonempty += usize::from(has_ids);
            if has_ids && tally.ids_seen.len() < 60 {
                tally.ids_seen.push(ia[0].clone());
            }
            h.compare(&path, &a, &b);
        }
    }
    tally
}

/// Portal statics, set pages and a few misses — the non-query corpus.
fn fixed_paths() -> Vec<String> {
    let mut fixed: Vec<String> = [
        "/sets",
        "/api/sets",
        "/api/sets?q=dominaria",
        "/api/healthz-not",
        "/",
        "/index.html",
        "/app.js",
        "/styles.css",
        "/sets.html",
        "/sets.js",
        "/set.html",
        "/set.js",
        "/sets.css",
        "/sets/lea",
        "/nope",
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    for code in [
        "lea", "dom", "mh2", "sld", "m21", "zen", "neo", "one", "woe", "lci", "mkm", "otj", "blb",
        "dsk", "fdn", "plst", "cmm", "40k", "who", "ltr",
    ] {
        fixed.push(format!("/api/set/{code}"));
    }
    fixed
}

/// Normalise a scry.get answer for comparison: drop the per-request keys
/// the engines are allowed to stamp differently.
fn norm_scry(
    r: Result<Option<Value>, (Option<u16>, bool)>,
) -> Result<Option<Value>, (Option<u16>, bool)> {
    r.map(|maybe| {
        maybe.map(|mut v| {
            if let Some(m) = v.as_object_mut() {
                m.remove("took_ms");
                m.remove("self");
                m.remove("next_page");
            }
            v
        })
    })
}

/// Through scrybox's own consumers: Scry client (`LOCAL_SCRYFALL` swap) and
/// the sidecar name walk, in-process sentinel vs the live sidecar URL.
async fn run_consumer_checks(diffs: &mut Vec<String>, queries: &[String], live: &str) -> usize {
    std::env::set_var("LOCAL_SCRYFALL_ENABLED", "true");
    std::env::set_var("SCRYBOX_NODE_UPSTREAM", "");
    let scratch = tempfile::tempdir().unwrap();
    rusqlite::Connection::open(scratch.path().join("t.db")).unwrap();
    let mut cfg = scrybox_server::Config::from_env().unwrap();
    cfg.db_path = Some(scratch.path().join("t.db"));
    std::env::remove_var("LOCAL_SCRYFALL_URL");
    let st_in = scrybox_server::AppState::new(cfg.clone());
    std::env::set_var("LOCAL_SCRYFALL_URL", live);
    let st_live = scrybox_server::AppState::new(cfg);
    std::env::remove_var("LOCAL_SCRYFALL_URL");
    assert_eq!(
        st_in.scry.env().local_url,
        lsf::INPROC_BASE,
        "in-proc state must swap the scry base to the sentinel"
    );
    let mut consumer_checks = 0usize;
    for q in queries.iter().take(120) {
        let u = format!("https://api.scryfall.com/cards/search?q={}", enc(q));
        let a = st_in
            .scry
            .get(&u, &ScryOpts::default())
            .await
            .map_err(|e| (e.status, e.message.contains("timeout")));
        let b = st_live
            .scry
            .get(&u, &ScryOpts::default())
            .await
            .map_err(|e| (e.status, e.message.contains("timeout")));
        consumer_checks += 1;
        if norm_scry(a) != norm_scry(b) {
            diffs.push(format!("scry.get {q:?} differs"));
        }
    }
    for name in [
        "Lightning Bolt",
        "Shalai, Voice of Plenty",
        "Fire // Ice",
        "Black Lotus",
        "Opt",
        "Llanowar Elves",
        "Sol Ring",
        "Nonexistent Cardname Zz",
    ] {
        let a = scrybox_server::sidecar::walk_name(
            &st_in,
            &scrybox_server::sidecar::NameWalkRequest {
                base: lsf::INPROC_BASE,
                clean_name: name,
                lang_name: "English",
                offset: 0,
                limit: 200,
            },
        )
        .await
        .ok()
        .map(|o| (o.cards, o.total, o.source));
        let b = scrybox_server::sidecar::walk_name(
            &st_live,
            &scrybox_server::sidecar::NameWalkRequest {
                base: live,
                clean_name: name,
                lang_name: "English",
                offset: 0,
                limit: 200,
            },
        )
        .await
        .ok()
        .map(|o| (o.cards, o.total, o.source));
        consumer_checks += 1;
        if a != b {
            diffs.push(format!("walk_name {name:?} differs"));
        }
    }
    consumer_checks
}

/// Boot the in-process engine on the sidecar's data copy; returns the
/// boot-to-ready wall time in ms.
async fn boot_inproc_engine(data_dir: &str, root: &std::path::Path) -> u128 {
    std::env::set_var("SCRYBOX_LSF_DATA_DIR", data_dir);
    std::env::set_var("SCRYBOX_LSF_FETCH", "off");
    std::env::set_var("SCRYBOX_LSF_REFRESH_AT", "off");
    std::env::set_var("SCRYBOX_LSF_STATIC_DIR", root.join("local-scryfall/static"));
    std::env::set_var("SCRYBOX_LSF_VENDORED_DIR", root.join("local-scryfall/data"));
    let t0 = Instant::now();
    lsf::start_from_env();
    assert!(
        lsf::wait_ready(Duration::from_secs(600)).await,
        "engine never became ready"
    );
    let boot_ms = t0.elapsed().as_millis();
    eprintln!("in-process engine ready in {boot_ms} ms");
    boot_ms
}

fn print_report(summary: &Value) {
    eprintln!("{}", serde_json::to_string_pretty(summary).unwrap());
    if let Ok(p) = std::env::var("SCRYBOX_LSF_DIFF_REPORT") {
        std::fs::write(p, serde_json::to_string_pretty(summary).unwrap()).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inprocess_matches_live_sidecar() {
    let (Ok(live), Ok(data)) = (
        std::env::var("SCRYBOX_LSF_DIFF_URL"),
        std::env::var("SCRYBOX_LSF_DIFF_DATA"),
    ) else {
        eprintln!("SKIP lsf_differential: set SCRYBOX_LSF_DIFF_URL + SCRYBOX_LSF_DIFF_DATA (live sidecar + copy of its data)");
        return;
    };
    let live = live.trim_end_matches('/').to_string();
    // SCRYBOX_LSF_REPO_ROOT: the binary may be built on another host (remote
    // cargo) and run here, where the compile-time manifest dir does not exist.
    let root = std::env::var("SCRYBOX_LSF_REPO_ROOT")
        .map_or_else(
            |_| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.."),
            std::path::PathBuf::from,
        )
        .canonicalize()
        .unwrap();
    let boot_ms = boot_inproc_engine(&data, &root).await;

    let mut harness = DiffHarness::new(live.clone());
    let queries = load_corpus();
    let mut tally = run_search_corpus(&mut harness, &queries).await;

    // suggest
    for q in queries.iter().take(80) {
        let p = format!("/api/suggest?q={}", enc(q));
        let (a, b) = harness.both(&p, None).await;
        harness.compare(&p, &a, &b);
    }
    // by id + api/card
    tally.ids_seen.sort_unstable();
    tally.ids_seen.dedup();
    for id in &tally.ids_seen {
        for p in [format!("/cards/{id}"), format!("/api/card/{id}")] {
            let (a, b) = harness.both(&p, None).await;
            harness.compare(&p, &a, &b);
        }
    }
    // collection POST (ids + a name + a set/cn + a miss)
    let mut idents: Vec<Value> = tally
        .ids_seen
        .iter()
        .take(40)
        .map(|i| serde_json::json!({ "id": i }))
        .collect();
    idents.push(serde_json::json!({"name": "Lightning Bolt"}));
    idents.push(serde_json::json!({"set": "lea", "collector_number": "161"}));
    idents.push(serde_json::json!({"id": "00000000-0000-0000-0000-000000000000"}));
    let body = serde_json::json!({ "identifiers": idents }).to_string();
    let (a, b) = harness.both("/cards/collection", Some(body)).await;
    harness.compare("/cards/collection POST", &a, &b);
    // sets + portal statics
    for p in fixed_paths() {
        let (a, b) = harness.both(&p, None).await;
        harness.compare(&p, &a, &b);
    }

    let consumer_checks = run_consumer_checks(&mut harness.diffs, &queries, &live).await;

    let summary = serde_json::json!({
        "consumer_checks": consumer_checks,
        "boot_to_ready_ms": boot_ms as u64,
        "distinct_queries": queries.len(),
        "requests": harness.requests,
        "search_requests": tally.searches,
        "search_nonempty": tally.nonempty,
        "search_ids_and_order_equal": tally.id_order_equal,
        "search_totals_equal": tally.totals_equal,
        "byte_diffs": harness.diffs.len(),
        "diffs": harness.diffs,
    });
    print_report(&summary);
    assert!(queries.len() >= 300, "corpus too small: {}", queries.len());
    assert!(
        harness.diffs.is_empty(),
        "{} byte diffs vs live sidecar",
        summary["byte_diffs"]
    );
}
