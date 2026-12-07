//! Shared harness for the local-scryfall behaviour tests: builds ONE
//! memory-resident index from the small committed fixture under
//! `tests/fixtures/syntax/` (14 printings / 12 oracles + an oracle-tag
//! hierarchy) and sends every request through the real
//! `local_scryfall::router` in memory, so route matching, method
//! registration and query/body decoding are exercised. No sockets.
//!
//! SYNTHETIC FIXTURE: card names are real so queries read naturally, but
//! collector numbers, release dates, artists, prices and legalities are
//! invented to make each operator separable (e.g. Revised Grizzly Bears is
//! really #201, real Counterspell is Modern-legal, real Boros Charm is not
//! Pauper-legal). Expectations follow from THIS table plus Scryfall's
//! documented semantics, never from real-world card data.
//!
//! Fixture cheat-sheet (expected results in the tests are derived from this
//! table, never from snapshotting engine output):
//!
//! | name                    | set/cn      | rarity   | cost      | mv | colours | ci  | type                         | P/T/L  | usd     |
//! |-------------------------|-------------|----------|-----------|----|---------|-----|------------------------------|--------|---------|
//! | Lightning Bolt          | lea/161     | common   | {R}       | 1  | R       | R   | Instant                      |        | 300.00  |
//! | Lightning Bolt (reprint)| m10/146     | common   | {R}       | 1  | R       | R   | Instant                      |        | 1.50    |
//! | Lightning Bolt (reprint)| 2xm/137     | uncommon | {R}       | 1  | R       | R   | Instant (new art, Moeller)   |        | 2.00    |
//! | Llanowar Elves          | dom/168     | common   | {G}       | 1  | G       | G   | Creature — Elf Druid         | 1/1    | 0.25    |
//! | Serra Angel             | 3ed/40      | uncommon | {3}{W}{W} | 5  | W       | W   | Creature — Angel             | 4/4    | 20.00   |
//! | Counterspell            | 3ed/54      | uncommon | {U}{U}    | 2  | U       | U   | Instant                      |        | 50.00   |
//! | Dark Ritual             | 3ed/98      | common   | {B}       | 1  | B       | B   | Instant                      |        | 10.00   |
//! | Sol Ring                | 3ed/270     | uncommon | {1}       | 1  | —       | —   | Artifact                     |        | 1000.00 |
//! | Tarmogoyf               | fut/153     | rare     | {1}{G}    | 2  | G       | G   | Creature — Lhurgoyf          | */1+*  | 15.00   |
//! | Jace, the Mind Sculptor | wwk/31      | mythic   | {2}{U}{U} | 4  | U       | U   | Legendary Planeswalker — Jace| L3     | 80.00   |
//! | Island                  | 3ed/292     | common   | —         | 0  | —       | U   | Basic Land — Island          |        | 5.00    |
//! | Boros Charm             | gtc/148     | uncommon | {R}{W}    | 2  | R W     | R W | Instant (watermark boros)    |        | 0.50    |
//! | Grizzly Bears           | 3ed/198     | common   | {1}{G}    | 2  | G       | G   | Creature — Bear (no text)    | 2/2    | 1.00    |
//! | Goblin (token)          | tm10/5      | common   | —         | 0  | R       | R   | Token Creature — Goblin      | 1/1    | —       |
//!
//! Default search pool: 11 oracles. The Goblin token (layout `token`, set
//! type `token`) is an extra: hidden unless asked for (`include:extras`,
//! `is:token`, `t:token`, `s:tm10`). Note `lea` (and `2ed`) are on the
//! engine's calibrated hidden set-code list, so a lea-ONLY oracle would be
//! hidden too; Bolt stays visible through its m10/2xm printings. The 3ed
//! (Revised, 1994-04-01) cards are ordinary visible printings.
//!
//! Keywords: Serra Angel = Flying, Vigilance. Legalities: Sol Ring is
//! legacy-banned / vintage-restricted / not modern; Counterspell and Dark
//! Ritual are not modern-legal; Island is the only standard-legal card;
//! pauper = Bolt, Elves, Counterspell, Ritual, Island, Boros Charm.
//! Oracle tags: removal ⊃ burn{Bolt, Boros Charm} (alias burn-spell);
//! ramp ⊃ mana-dork{Elves}, mana-rock{Sol Ring}; ritual{Dark Ritual};
//! counterspell{Counterspell} (alias hard-counter); cycle-a <-> cycle-b
//! (mutual children) tagging Grizzly Bears; ghost-oracle tags only an oracle
//! absent from the pool; an `illustration`-type row `squirrel` must be
//! skipped by the oracle-tag loader.
use std::fmt::Write as _;
use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;

use axum::body::Body;
use axum::http::Request;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::Value;
use tower::ServiceExt;

use local_scryfall::api::SharedState;
use local_scryfall::index::Index;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/syntax")
}

/// gzip a committed plain-text fixture into `dir` (the loaders read .gz).
fn gzip_into(src: &str, dir: &std::path::Path, dst: &str) -> PathBuf {
    let raw = std::fs::read(fixture_dir().join(src)).unwrap();
    let out = dir.join(dst);
    let mut enc = GzEncoder::new(std::fs::File::create(&out).unwrap(), Compression::fast());
    enc.write_all(&raw).unwrap();
    enc.finish().unwrap();
    out
}

/// The fixture index, built once per test binary.
pub fn state() -> SharedState {
    static ST: OnceLock<SharedState> = OnceLock::new();
    SharedState::clone(ST.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!(
            "lsf-syntax-fixture-{}-{}",
            std::process::id(),
            env!("CARGO_CRATE_NAME")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cards = gzip_into("cards.jsonl", &dir, "default-cards.jsonl.gz");
        let tags = gzip_into("oracle-tags.jsonl", &dir, "oracle-tags.jsonl.gz");
        let mut ix = Index::try_load(&cards).unwrap();
        assert!(ix.load_tags(&tags), "fixture oracle tags must load");
        std::fs::remove_dir_all(&dir).ok();
        local_scryfall::state(ix)
    }))
}

fn enc(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            o.push(b as char);
        } else {
            write!(o, "%{b:02X}").unwrap();
        }
    }
    o
}

/// One request through the real `local_scryfall::router` in memory
/// (`tower::ServiceExt::oneshot`): route matching, method registration,
/// query and JSON-body decoding all run; no socket is opened.
pub async fn http(method: &str, target: &str, body: Option<&Value>) -> (u16, Value) {
    let app = local_scryfall::router(state(), "/nonexistent-lsf-static");
    http_on(app, method, target, body).await
}

async fn http_on(
    app: axum::Router,
    method: &str,
    target: &str,
    body: Option<&Value>,
) -> (u16, Value) {
    let req = Request::builder()
        .method(method)
        .uri(target)
        .header("host", "lsf.test")
        .header("content-type", "application/json")
        .body(Body::from(body.map(Value::to_string).unwrap_or_default()))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    let status = res.status().as_u16();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let json = serde_json::from_slice(&bytes)
        .unwrap_or_else(|e| panic!("{method} {target}: non-JSON body ({e})"));
    (status, json)
}

fn query_string(params: &[(&str, &str)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{k}={}", enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// GET /cards/search with ordered params (q first when present).
pub async fn search_params(params: &[(&str, &str)]) -> (u16, Value) {
    http(
        "GET",
        &format!("/cards/search?{}", query_string(params)),
        None,
    )
    .await
}

/// GET /cards/search through the standalone Scryfall-compatible
/// `local_scryfall::scryfall_router` (404/422 for empty pages, #248).
pub async fn scryfall_search_params(params: &[(&str, &str)]) -> (u16, Value) {
    let app = local_scryfall::scryfall_router(state(), "/nonexistent-lsf-static");
    let target = format!("/cards/search?{}", query_string(params));
    http_on(app, "GET", &target, None).await
}

pub async fn search(q: &str) -> (u16, Value) {
    search_params(&[("q", q)]).await
}

/// Names of `data[]` in page order.
pub fn names(v: &Value) -> Vec<String> {
    v["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect()
}

pub fn warnings(v: &Value) -> Vec<String> {
    v["warnings"]
        .as_array()
        .map(|a| a.iter().map(|w| w.as_str().unwrap().to_string()).collect())
        .unwrap_or_default()
}

/// The match set of a search response. The match set is the contract
/// here, not the transport: a 200 list, or Scryfall's 404 `not_found`
/// error (its answer for zero matches), both read as names. Any other
/// status or error fails.
pub fn match_names(q: &str, st: u16, v: &Value) -> Vec<String> {
    match st {
        200 => names(v),
        404 if v["object"] == "error" && v["code"] == "not_found" => Vec::new(),
        _ => panic!("{q:?} -> {st} {v}"),
    }
}

/// Search and return its match set (see [`match_names`]).
pub async fn ok_names(q: &str) -> Vec<String> {
    let (st, v) = search(q).await;
    match_names(q, st, &v)
}

/// GET `{prefix}{id}`, each `/`-separated segment percent-encoded.
pub async fn card_at(prefix: &str, id: &str) -> (u16, Value) {
    let path = id.split('/').map(enc).collect::<Vec<_>>().join("/");
    http("GET", &format!("{prefix}{path}"), None).await
}

pub async fn collection(body: Value) -> (u16, Value) {
    http("POST", "/cards/collection", Some(&body)).await
}

pub async fn suggest(params: &[(&str, &str)]) -> (u16, Value) {
    http(
        "GET",
        &format!("/api/suggest?{}", query_string(params)),
        None,
    )
    .await
}
