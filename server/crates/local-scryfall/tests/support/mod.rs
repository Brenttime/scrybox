//! Shared harness for the local-scryfall behaviour tests: builds ONE
//! memory-resident index from the small committed fixture under
//! `tests/fixtures/syntax/` (14 printings / 12 oracles + an oracle-tag
//! hierarchy) and drives the real axum handlers in-process. No network.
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
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;

use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;
use axum::Json;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::Value;

use local_scryfall::api::{self, SharedState};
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
    ST.get_or_init(|| {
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
    })
    .clone()
}

fn enc(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

pub async fn body_json(res: Response) -> (u16, Value) {
    let status = res.status().as_u16();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// GET /cards/search with ordered params (q first when present).
pub async fn search_params(params: &[(&str, &str)]) -> (u16, Value) {
    let raw = params
        .iter()
        .map(|(k, v)| format!("{k}={}", enc(v)))
        .collect::<Vec<_>>()
        .join("&");
    let map: HashMap<String, String> = params
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    let mut headers = HeaderMap::new();
    headers.insert("host", HeaderValue::from_static("lsf.test"));
    body_json(api::search(State(state()), headers, RawQuery(Some(raw)), Query(map)).await).await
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

/// Search, assert 200 and return the page's names.
pub async fn ok_names(q: &str) -> Vec<String> {
    let (st, v) = search(q).await;
    assert_eq!(st, 200, "{q:?} -> {v}");
    names(&v)
}

pub async fn card(id: &str) -> (u16, Value) {
    body_json(api::card(State(state()), Path(id.to_string())).await).await
}

pub async fn collection(body: Value) -> (u16, Value) {
    body_json(api::collection(State(state()), Json(body)).await).await
}

pub async fn suggest(params: &[(&str, &str)]) -> (u16, Value) {
    let map: HashMap<String, String> = params
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    body_json(api::suggest(State(state()), Query(map)).await).await
}
