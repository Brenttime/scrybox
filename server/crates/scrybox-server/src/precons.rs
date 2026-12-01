//! LANE A — iter-35: precons group (route switch `precons`).
//! Port of `backend/src/routes/precons.js` + `backend/src/utils/preconData.js`
//! (+ the `scryfallApi.bulkFetchByIdentifier` leg the route injects as
//! `cardById`, run through the shared Scry client exactly like moxfield.rs —
//! the lane-B client is reused, never re-implemented).
//!
//!   GET  /api/precons?q=...   ranked search over the (cached) MTGJSON index
//!   POST /api/precons/import  fetch the deck list, resolve printings, create
//!                             the deck
//!
//! Both sit behind the global `app.use('/api', authenticateToken)` mount
//! (server.js:454) — EVERY /api/precons path (including unknown subpaths)
//! answers the auth 401 before Express would fall through to the static 404;
//! the two registered shapes therefore self-check group+method and forward
//! everything else, so nothing 405s and unknown shapes reach Node unchanged.
//!
//! Byte-parity surface (BRIEF rule 1): `res.json` body shape + key ORDER.
//! GET answers `{results, stale, mtgjsonDate}` where every result keeps the
//! mirror's 6-key writeIndex shape (name, code, setName, type, releaseDate,
//! `fileName` — the map is built here with `serde_json`'s `preserve_order`). POST
//! answers `{message, id, cards, notFound}` / `{error, notFound}`.
//!
//! Mirror-file sharing: getPreconIndex reads/writes data/precons.json — the
//! SAME host directory the Node container bind-mounts at /app/database, so
//! both processes share one mirror exactly like two Node processes would
//! (fixed `.tmp` name + rename, like Node's writeFileSync + renameSync).
//!
//! Hydration policy: any state where the Node twin would produce an answer
//! Rust cannot byte-guarantee locally (Scryfall client error, an unmatched
//! uniq row — Node answers that state as a PARTIAL deck with notFound>0)
//! forwards the WHOLE untouched request to Node before any local write, so
//! Node itself produces the response and performs the writes. When Rust can
//! reproduce Node's local-success shape exactly, it answers locally.
//!
//! rankPrecons' tertiary `a.name.localeCompare(b.name)` runs the SAME root
//! collator the `decks_reads` localeCompare twin pinned
//! (`decks_reads::root_collator`), so tie order is byte-faithful, not
//! code-point.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
};
use http_body_util::BodyExt;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde_json::{Map, Value};
use tokio::io::AsyncWriteExt;

use crate::auth::{authenticate_async, bearer_token};
use crate::card_cache::cache_normalized_cards;
use crate::card_norm::normalize_card;
use crate::collection::truthy;
use crate::decks_reads::root_collator;
use crate::scryfall::ScryOpts;
use crate::AppState;

/// preconData.MTGJSON.
pub const MTGJSON: &str = "https://mtgjson.com/api/v5";
/// `preconData.FETCH_TIMEOUT` — the module-local axios instance timeout.
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
/// `preconData.INDEX_MAX_AGE_MS` — re-download once `Date.now()`-fetchedAt
/// >= it.
const INDEX_MAX_AGE_MS: i64 = 24 * 60 * 60 * 1000;
/// express.json default limit (normalJson), the POST import body cap.
pub(crate) const BODY_LIMIT: usize = 1024 * 1024;

/// `String.prototype.trim` twin (`WhiteSpace` + `LineTerminator` set) — same
/// helper the settings port pinned.
pub(crate) fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// JS `String(v)` over JSON values.
pub(crate) fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Array(items) => items.iter().map(js_string).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// `String(v || '')` — falsy (undefined/null/''/0/false) collapses to ''.
pub(crate) fn js_str_or_empty(v: Option<&Value>) -> String {
    match v {
        Some(v) if truthy(v) => js_string(v),
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Type whitelist (precons.js, verbatim)
// ---------------------------------------------------------------------------

/// `COMMANDER_TYPES` — Node's Set literal repeats 'Commander Deck'; a Set
/// dedupes, this is its content.
const COMMANDER_TYPES: &[&str] = &["Commander Deck", "MTGO Commander Deck", "Oathbreaker Deck"];

/// `PRECON_TYPES` — verbatim from precons.js (also repeats 'Commander Deck'
/// in source; deduped).
const PRECON_TYPES: &[&str] = &[
    "Commander Deck",
    "Theme Deck",
    "Intro Pack",
    "Planeswalker Deck",
    "Duel Deck",
    "Challenger Deck",
    "Pioneer Challenger Deck",
    "Event Deck",
    "Modern Event Deck",
    "Starter Deck",
    "Starter Kit",
    "Spellslinger Starter Kit",
    "Welcome Deck",
    "Game Night Deck",
    "Clash Pack",
    "Brawl Deck",
    "Guild Kit",
    "Archenemy Deck",
    "Planechase Deck",
    "Premium Deck",
    "Enhanced Deck",
    "Advanced Deck",
    "Challenge Deck",
    "Box Set",
];

/// `isPrecon(d)` — Set membership on d.type (exact string; a non-string
/// type simply never matches).
pub fn is_precon(d: &Value) -> bool {
    d.get("type")
        .and_then(|v| v.as_str())
        .is_some_and(|t| PRECON_TYPES.contains(&t))
}

/// defaultShape(type): (format, accentColor, targetSize); category is
/// always null in both branches (and `category || shape.category` keeps it
/// null for every falsy body value).
fn default_shape(type_: &str) -> (&'static str, &'static str, i64) {
    if COMMANDER_TYPES.contains(&type_) {
        ("Commander / EDH", "#8b5cf6", 100)
    } else {
        ("Standard", "#eab308", 60)
    }
}

// ---------------------------------------------------------------------------
// rankPrecons (preconData.js, verbatim semantics)
// ---------------------------------------------------------------------------

/// JS `String.prototype.indexOf` twin returning the UTF-16 code-unit
/// position Node's `_at` carries.
fn index_of(hay: &str, needle: &str) -> i64 {
    if needle.is_empty() {
        return 0;
    }
    match hay.find(needle) {
        Some(byte) => hay[..byte]
            .chars()
            .map(|c| if u32::from(c) > 0xFFFF { 2 } else { 1 })
            .sum(),
        None => -1,
    }
}

/// `for (const ch of needle)` iterates CODE POINTS; this is that iterator
/// over an already-lowercased needle.
fn code_points(s: &str) -> Vec<String> {
    s.chars().map(|c| c.to_string()).collect()
}

/// rankPrecons(decks, q): score fold (0 name-substring, 1 hay-substring,
/// 2 name-subsequence, drop otherwise) + the 3-key ascending sort
/// (_score, _at, name localeCompare). Returns clones with `_score`/`_at`
/// attached in Node's key order (they were appended last by the spread).
pub fn rank_precons(decks: &[Value], q: &str) -> Vec<Value> {
    let needle = q.to_lowercase();
    let needle_pts = code_points(&needle);
    let subseq = |hay: &str| -> bool {
        let mut i = 0usize;
        for ch in &needle_pts {
            match hay[i..].find(ch.as_str()) {
                Some(at) => i += at + ch.len(),
                None => return false,
            }
        }
        true
    };
    let mut scored: Vec<(i64, i64, String, Value)> = Vec::new();
    for d in decks {
        let name = js_str_or_empty(d.get("name")).to_lowercase();
        let hay = format!(
            "{} {} {} {}",
            name,
            js_str_or_empty(d.get("code")).to_lowercase(),
            js_str_or_empty(d.get("setName")).to_lowercase(),
            js_str_or_empty(d.get("type")).to_lowercase()
        );
        // Node's ladder (preconData.js, verbatim): name substring → 0,
        // hay substring → 1, name-subsequence → 2, else dropped.
        let score = if name.contains(&needle) {
            0
        } else if hay.contains(&needle) {
            1
        } else if subseq(&name) {
            2
        } else {
            -1
        };
        if score >= 0 {
            let at = index_of(&name, &needle);
            let mut v = d.clone();
            if let Some(obj) = v.as_object_mut() {
                obj.insert("_score".into(), Value::Number(score.into()));
                obj.insert("_at".into(), Value::Number(at.into()));
            }
            scored.push((score, at, js_str_or_empty(d.get("name")), v));
        }
    }
    // V8's sort and Rust's sort_by are both stable; the comparator is
    // Node's `a._score - b._score || a._at - b._at ||
    // a.name.localeCompare(b.name)` — note localeCompare runs on the RAW
    // (not lowercased) name, through the shared ICU collator twin.
    let coll = root_collator();
    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.cmp(&b.1))
            .then_with(|| coll.compare(a.2.as_str(), b.2.as_str()))
    });
    scored.into_iter().map(|(_, _, _, v)| v).collect()
}

// ---------------------------------------------------------------------------
// MTGJSON fetch (preconData.js `client = axios.create({ timeout: 60000,
// headers: { 'User-Agent': 'Scrybox/1.0' } })` twin)
// ---------------------------------------------------------------------------

type HttpsClient = Client<hyper_rustls::HttpsConnector<HttpConnector>, String>;

fn https_client() -> Result<&'static HttpsClient, String> {
    static C: OnceLock<Result<HttpsClient, String>> = OnceLock::new();
    let init = C.get_or_init(|| {
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        connector.enforce_http(false);
        hyper_rustls::HttpsConnectorBuilder::new()
            .with_native_roots()
            .map_err(|e| format!("native TLS roots unavailable: {e}"))
            .map(|roots| {
                let https = roots.https_or_http().enable_http1().build();
                Client::builder(TokioExecutor::new()).build(https)
            })
    });
    init.as_ref().map_err(Clone::clone)
}

/// `client.get(url)` twin. The Err string is the axios rejection message
/// the route templates into its own error text (`err.message`).
pub async fn fetch_json(url: &str) -> Result<Value, (String, Option<u16>)> {
    let req = hyper::Request::get(url)
        .header("user-agent", HeaderValue::from_static("Scrybox/1.0"))
        .body(String::new())
        .map_err(|e| (format!("{url}: {e}"), None))?;
    let client = https_client().map_err(|e| (format!("{url}: {e}"), None))?;
    let res = tokio::time::timeout(FETCH_TIMEOUT, client.request(req))
        .await
        // AxiosError message for the instance timeout (no response → no
        // AxiosError.status → the route's `err.status ? err.status : 500`).
        .map_err(|e| {
            tracing::debug!(%e, "precons fetch timed out");
            ("timeout of 60000ms exceeded".to_string(), None)
        })?
        .map_err(|e| (format!("{url}: {e}"), None))?;
    let status = res.status().as_u16();
    if !(200..300).contains(&status) {
        // AxiosError with the default validateStatus carries BOTH: the
        // message verbatim AND .status = response.status (axios 1.18 probe:
        // `e.status` is the numeric code) — the route's catch forwards it.
        return Err((
            format!("Request failed with status code {status}"),
            Some(status),
        ));
    }
    let body = BodyExt::collect(res.into_body())
        .await
        .map_err(|e| (format!("{url}: {e}"), None))?
        .to_bytes();
    // JSON parse failure: axios (json default) would reject with a SyntaxError
    // — no .status → 500. Rare; the message differs but the STATUS matches.
    serde_json::from_slice::<Value>(&body)
        .map_err(|e| (format!("{url}: invalid JSON response ({e})"), None))
}

// ---------------------------------------------------------------------------
// getPreconIndex (preconData.js)
// ---------------------------------------------------------------------------

pub struct IndexOutcome {
    /// The mirror/writeIndex deck objects (6 keys, Node order).
    pub decks: Vec<Value>,
    /// 'cache' | 'fresh' | 'stale' — the route derives `stale` from this.
    pub source: &'static str,
    /// `(payload.meta && payload.meta.date) || ''` (fresh/write path) or the
    /// mirror's field (cache/stale paths); the route answers `|| ''` on
    /// falsy, so anything non-truthy collapses to ''.
    pub mtgjson_date: Value,
}

/// Error carrying the Node `err.status` the route reads (else 500).
pub struct PreconError {
    pub status: u16,
    pub message: String,
}

use crate::util::now_ms;

/// `new Date().toISOString()` twin.
fn now_iso() -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(now_ms())
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_default()
}

/// `Date.parse(s)` twin for the mirror's fetchedAt (ISO 8601 written by
/// toISOString; anything else parses to NaN → age check false).
fn date_parse(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.timestamp_millis())
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f")
                .ok()
                .map(|ndt| ndt.and_utc().timestamp_millis())
        })
}

fn read_index(path: &Path) -> Option<Value> {
    let bytes = std::fs::read(path).ok()?;
    let raw: Value = serde_json::from_slice(&bytes).ok()?;
    // `raw && Array.isArray(raw.decks) && raw.decks.length`
    if raw
        .get("decks")
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty())
    {
        Some(raw)
    } else {
        None
    }
}

async fn write_index(
    path: &Path,
    payload: &Value,
    set_names: &Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    // writeIndex: map payload.data to the 6-key shape, setName from the
    // (UPPER-cased code) SetList map, keep only rows with name && fileName.
    let rows = payload
        .get("data")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut decks: Vec<Value> = Vec::new();
    for d in &rows {
        let obj: Map<String, Value> = [
            ("name", js_str_or_empty(d.get("name"))),
            ("code", js_str_or_empty(d.get("code"))),
            (
                "setName",
                set_names
                    .get(&js_str_or_empty(d.get("code")).to_uppercase())
                    .map(js_string)
                    .unwrap_or_default(),
            ),
            ("type", js_str_or_empty(d.get("type"))),
            ("releaseDate", js_str_or_empty(d.get("releaseDate"))),
            ("fileName", js_str_or_empty(d.get("fileName"))),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), Value::String(v)))
        .collect();
        // The two keys are inserted unconditionally above; map(truthy) keeps
        // the Node `if (obj.name && obj.fileName)` truth table without the
        // checked-then-unwrapped panic edge (errors-maint L1).
        if obj.get("name").is_some_and(truthy) && obj.get("fileName").is_some_and(truthy) {
            decks.push(Value::Object(obj));
        }
    }
    if decks.is_empty() {
        return Err("DeckList payload carried no decks".into());
    }
    let mut doc = Map::new();
    doc.insert("fetchedAt".into(), Value::String(now_iso()));
    let mtgjson_date = payload
        .get("meta")
        .and_then(|m| m.get("date"))
        .filter(|v| truthy(v))
        .cloned()
        .unwrap_or(Value::String(String::new()));
    doc.insert("mtgjsonDate".into(), mtgjson_date);
    doc.insert("decks".into(), Value::Array(decks));
    // `${indexPath}.tmp` + rename — the SAME fixed temp name Node uses, so
    // the two processes also share the tmp path exactly.
    let staged_path = path.with_file_name(format!(
        "{}.tmp",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("precons.json")
    ));
    let bytes = serde_json::to_vec(&Value::Object(doc.clone())).map_err(|e| e.to_string())?;
    if let Some(parent) = path.parent() {
        if let Err(e) = tokio::fs::create_dir_all(parent).await {
            tracing::debug!(error = %e, "precons: index parent dir create failed");
        }
    }
    let mut f = tokio::fs::File::create(&staged_path)
        .await
        .map_err(|e| e.to_string())?;
    f.write_all(&bytes).await.map_err(|e| e.to_string())?;
    f.flush().await.map_err(|e| e.to_string())?;
    drop(f);
    tokio::fs::rename(&staged_path, path)
        .await
        .map_err(|e| e.to_string())?;
    Ok(doc)
}

/// setNameMap: `payload.data` rows with code && name → { UPPER(code): name }.
fn set_name_map(payload: Option<&Value>) -> Map<String, Value> {
    let mut map = Map::new();
    for s in payload
        .and_then(|p| p.get("data"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
    {
        // let-else binding: same `code && name` truth table, no re-unwrap
        // a few lines away (errors-maint L1).
        let (Some(code), Some(name)) = (s.get("code"), s.get("name")) else {
            continue;
        };
        if truthy(code) && truthy(name) {
            map.insert(js_string(code).to_uppercase(), name.clone());
        }
    }
    map
}

fn cached_fields(cached: &Value) -> (Vec<Value>, Value) {
    let decks = cached
        .get("decks")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mtgjson_date = cached.get("mtgjsonDate").cloned().unwrap_or(Value::Null);
    (decks, mtgjson_date)
}

/// getPreconIndex: serve a fresh mirror; else download `DeckList.json` +
/// `SetList.json` in parallel (`Promise.all`, `SetList` best-effort), rewrite
/// the mirror, fall back to the mirror on ANY failure, else 502.
pub async fn get_precon_index(base: &str, index_path: &Path) -> Result<IndexOutcome, PreconError> {
    let cached = read_index(index_path);
    // `hasSetNames` + the 24 h window decide the re-download; an
    // unparseable fetchedAt is Date.parse → NaN → the age comparison is
    // false → a set-name-carrying mirror serves INDEFINITELY, Node alike.
    let needs_fetch = match &cached {
        None => true,
        Some(c) => {
            let has_set_names = c
                .get("decks")
                .and_then(|v| v.as_array())
                .is_some_and(|a| a.iter().any(|d| d.get("setName").is_some_and(truthy)));
            if has_set_names {
                match c
                    .get("fetchedAt")
                    .and_then(|v| v.as_str())
                    .and_then(date_parse)
                {
                    Some(ms) => now_ms() - ms >= INDEX_MAX_AGE_MS,
                    None => false,
                }
            } else {
                true
            }
        }
    };
    if !needs_fetch {
        // needs_fetch is `true` whenever `cached` is None (see the match
        // above), so the cache arm can only run with Some; binding it here
        // removes the .as_ref().unwrap() edge (errors-maint L1).
        if let Some(c) = cached.as_ref() {
            let (decks, mtgjson_date) = cached_fields(c);
            return Ok(IndexOutcome {
                decks,
                source: "cache",
                mtgjson_date,
            });
        }
        // Unreachable: fall through to the fetch path.
    }
    // Promise.all([client.get(INDEX_URL), client.get(SETLIST_URL).catch(→null)])
    let index_url = format!("{base}/DeckList.json");
    let setlist_url = format!("{base}/SetList.json");
    let (deck_list, set_list) = tokio::join!(fetch_json(&index_url), fetch_json(&setlist_url));
    let set_names = match set_list {
        Ok(payload) => set_name_map(Some(&payload)),
        Err(_) => Map::new(), // .catch(() => null) → setNameMap skipped
    };
    let outcome = match deck_list {
        Ok(payload) => match write_index(index_path, &payload, &set_names).await {
            Ok(doc) => Ok(IndexOutcome {
                decks: doc
                    .get("decks")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default(),
                source: "fresh",
                mtgjson_date: doc.get("mtgjsonDate").cloned().unwrap_or(Value::Null),
            }),
            Err(message) => Err(message),
        },
        Err((message, _status)) => Err(message), // catch wraps with status 502 anyway
    };
    outcome.or_else(|message| match &cached {
        // catch { if (cached) return {...cached, source:'stale'} }
        Some(c) => {
            let (decks, mtgjson_date) = cached_fields(c);
            Ok(IndexOutcome {
                decks,
                source: "stale",
                mtgjson_date,
            })
        }
        // No mirror and no network: nothing to search.
        None => Err(PreconError {
            status: 502,
            message: format!("Precon index unavailable ({message})"),
        }),
    })
}

// ---------------------------------------------------------------------------
// getPreconCardList (preconData.js)
// ---------------------------------------------------------------------------

/// cleanFileName: `String(s || '').replace(/[^A-Za-z0-9_]+/g, '')` — strips
/// EVERY run of foreign characters (does not basename-split, does not
/// reject: 'etc/passwd.json' sanitises to 'etcpasswdjson').
pub fn clean_file_name(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect()
}

/// getPreconCardList: clean the name, fetch `${DECKS_URL}${safe}.json`
/// (encodeURIComponent is the identity on the cleaned charset), require
/// `data.mainBoard`, and fold the mainBoard/commander sections.
pub async fn get_precon_card_list(base: &str, file_name: &str) -> Result<Value, PreconError> {
    let safe = clean_file_name(file_name);
    if safe.is_empty() {
        return Err(PreconError {
            status: 400,
            message: "Invalid precon file name".into(),
        });
    }
    // AxiosError rejection: .status = the upstream HTTP status when there IS
    // a response (the route's `err.status ? err.status : 500` forwards it);
    // network/timeout rejections have none → 500 with the axios message.
    let payload = fetch_json(&format!("{base}/decks/{safe}.json"))
        .await
        .map_err(|(message, status)| PreconError {
            status: status.unwrap_or(500),
            message,
        })?;
    let deck_data = match payload.get("data").filter(|v| !v.is_null()) {
        Some(d) if d.get("mainBoard").and_then(|v| v.as_array()).is_some() => d.clone(),
        _ => {
            return Err(PreconError {
                status: 502,
                message: "Malformed MTGJSON deck file".into(),
            })
        }
    };
    let mut cards: Vec<Value> = Vec::new();
    for (key, section) in [("mainBoard", "mainboard"), ("commander", "commander")] {
        for c in deck_data
            .get(key)
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let count = match c.get("count") {
                Some(v) if v.as_f64().is_some_and(f64::is_finite) => v.clone(),
                _ => Value::from(1),
            };
            let scryfall_id = c
                .get("identifiers")
                .and_then(|i| i.get("scryfallId"))
                .filter(|v| truthy(v))
                .map(js_string)
                .unwrap_or_default();
            let mut row = Map::new();
            row.insert(
                "setCode".into(),
                Value::String(js_str_or_empty(c.get("setCode"))),
            );
            row.insert(
                "number".into(),
                Value::String(js_str_or_empty(c.get("number"))),
            );
            row.insert("count".into(), count);
            row.insert("scryfallId".into(), Value::String(scryfall_id));
            row.insert("section".into(), Value::String(section.to_string()));
            cards.push(Value::Object(row));
        }
    }
    let nullable = |v: Option<&Value>| -> Value {
        match v {
            Some(v) if truthy(v) => v.clone(),
            _ => Value::Null,
        }
    };
    let mut out = Map::new();
    out.insert("name".into(), nullable(deck_data.get("name")));
    out.insert("code".into(), nullable(deck_data.get("code")));
    out.insert("type".into(), nullable(deck_data.get("type")));
    out.insert("releaseDate".into(), nullable(deck_data.get("releaseDate")));
    out.insert("cards".into(), Value::Array(cards));
    Ok(Value::Object(out))
}

// ---------------------------------------------------------------------------
// bulkFetchByIdentifier (scryfallApi.js) twin on the shared Scry client
// ---------------------------------------------------------------------------

/// `scryfallUuid`: strip a leading `mtg-`, then the 8-4-4-4-12 hex shape.
const UUID_PART_LENS: [usize; 5] = [8, 4, 4, 4, 12];

fn scryfall_uuid(v: Option<&Value>) -> Option<String> {
    let raw = match v {
        Some(v) if !v.is_null() => js_string(v),
        _ => String::new(),
    };
    let raw = raw.strip_prefix("mtg-").unwrap_or(&raw).to_string();
    let parts: Vec<&str> = raw.split('-').collect();
    if parts.len() != 5 {
        return None;
    }
    for (p, l) in parts.iter().zip(UUID_PART_LENS) {
        if p.len() != l || !p.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
    }
    Some(raw)
}

#[derive(Clone)]
pub(crate) struct BulkOut {
    pub(crate) cards: Vec<Value>,
    /// (uniq-row index, normalized card) in RESPONSE order, Node's pairs.
    pub(crate) pairs: Vec<(usize, Map<String, Value>)>,
    pub(crate) not_found: i64,
}

/// scryfallApi.bulkFetchByIdentifier twin, DEFAULT config (sidecar-eligible
/// via the shared Scry client — NOT the upstream-pinned sweep job): 75-row
/// batches, byKey Map (last set wins), scryPostRetried's 4 attempts.
pub(crate) async fn bulk_fetch_by_identifier(
    st: &AppState,
    rows: &[Map<String, Value>],
) -> Result<BulkOut, String> {
    bulk_fetch_by_identifier_opts(st, rows, &ScryOpts::default()).await
}

/// Builds Scryfall's `/cards/collection` identifier list for one chunk of
/// uniq rows, plus the byKey lookup table (key -> row index, last set wins
/// via `by_key_push`). Mirrors the Node twin's per-row ladder: uuid id,
/// then set|number, then name.
fn build_collection_identifiers(
    chunk: &[Map<String, Value>],
) -> (Vec<Value>, Vec<(String, usize)>) {
    let mut identifiers: Vec<Value> = Vec::with_capacity(chunk.len());
    let mut by_key: Vec<(String, usize)> = Vec::with_capacity(chunk.len());
    for (i, row) in chunk.iter().enumerate() {
        if let Some(uuid) = scryfall_uuid(
            // `scryfallUuid(row.id || row.card_id)` — JS || falls through
            // any FALSY id (missing, null, ''), not just missing.
            row.get("id")
                .filter(|v| truthy(v))
                .or_else(|| row.get("card_id").filter(|v| truthy(v))),
        ) {
            by_key_push(&mut by_key, format!("id:{}", uuid.to_lowercase()), i);
            identifiers.push(serde_json::json!({ "id": uuid }));
            continue;
        }
        // filter(!is_null) replaces the set_present/num_present flags the
        // old checked-then-unwrapped shape needed (errors-maint L1).
        let set_opt = row.get("set_id").filter(|v| !v.is_null());
        let num_opt = row.get("number").filter(|v| !v.is_null());
        if let (Some(set_v), Some(num_v)) = (set_opt, num_opt) {
            let set_id = js_string(set_v).to_lowercase();
            let num = js_string(num_v);
            if !set_id.is_empty() && !num.is_empty() {
                by_key_push(
                    &mut by_key,
                    format!("sn:{}|{}", set_id, num.to_lowercase()),
                    i,
                );
                let mut idm = Map::new();
                idm.insert("set".into(), Value::String(set_id));
                idm.insert("collector_number".into(), Value::String(num));
                identifiers.push(Value::Object(idm));
                continue;
            }
        }
        let name = js_str_or_empty(row.get("name"));
        by_key_push(&mut by_key, format!("n:{}", name.to_lowercase()), i);
        identifiers.push(serde_json::json!({ "name": name }));
    }
    (identifiers, by_key)
}

/// byKey match ladder for one response card: id, then set|number, then
/// name (first hit wins), yielding the chunk-relative row index.
fn find_row_index(
    by_key: &[(String, usize)],
    raw: &Value,
    normm: &Map<String, Value>,
) -> Option<usize> {
    by_key
        .iter()
        .find(|(k, _)| {
            *k == format!(
                "id:{}",
                js_string(&raw.get("id").cloned().unwrap_or(Value::Null)).to_lowercase()
            )
        })
        .or_else(|| {
            by_key.iter().find(|(k, _)| {
                *k == format!(
                    "sn:{}|{}",
                    js_str_or_empty(normm.get("set_id")).to_lowercase(),
                    js_string(
                        &normm
                            .get("number")
                            .cloned()
                            .unwrap_or(Value::String(String::new()))
                    )
                    .to_lowercase()
                )
            })
        })
        .or_else(|| {
            by_key.iter().find(|(k, _)| {
                *k == format!("n:{}", js_str_or_empty(normm.get("name")).to_lowercase())
            })
        })
        .map(|(_, i)| *i)
}

/// The same twin with caller-chosen `ScryOpts` — `mergeSearchPrices` pins
/// `{upstream: true}` (`TCGplayer` quotes only exist on the real API; the
/// sidecar answers price-less).
pub(crate) async fn bulk_fetch_by_identifier_opts(
    st: &AppState,
    rows: &[Map<String, Value>],
    opts: &ScryOpts,
) -> Result<BulkOut, String> {
    let mut out = BulkOut {
        cards: Vec::new(),
        pairs: Vec::new(),
        not_found: 0,
    };
    for (ci, chunk) in rows.chunks(75).enumerate() {
        let chunk_start = ci * 75;
        let (identifiers, by_key) = build_collection_identifiers(chunk);
        let mut body = Map::new();
        body.insert("identifiers".into(), Value::Array(identifiers));
        let resp = st
            .scry
            .post_retried("/cards/collection", Value::Object(body), opts, 4)
            .await
            // axios-shaped `err.message` (route catches interpolate it).
            .map_err(|e| e.axios_message())?;
        // `(resp.data && resp.data.not_found) || []`
        out.not_found += resp
            .as_ref()
            .and_then(|v| v.get("not_found"))
            .and_then(|v| v.as_array())
            .map_or(0, |a| a.len() as i64);
        for raw in resp
            .as_ref()
            .and_then(|v| v.get("data"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let norm = normalize_card(&raw, None);
            out.cards.push(norm.clone());
            let normm = norm.as_object().cloned().unwrap_or_default();
            if let Some(i) = find_row_index(&by_key, &raw, &normm) {
                out.pairs.push((chunk_start + i, normm));
            }
        }
    }
    Ok(out)
}

/// JS `Map.set` on the Vec-backed map: overwrite the value, keep position.
fn by_key_push(map: &mut Vec<(String, usize)>, key: String, i: usize) {
    if let Some(slot) = map.iter_mut().find(|(k, _)| *k == key) {
        slot.1 = i;
    } else {
        map.push((key, i));
    }
}

// ---------------------------------------------------------------------------
// Query-string semantics for req.query.q — served by the shared live-pinned
// qs twin (lists_reads::qs_string), incl. repeated-key array join, `q[]`/
// `q[<n>]` array forms, other-bracket -> '[object Object]', and qs's
// swallow-the-URIError decoder ('%zz' stays literal, request still 200s —
// container qs probe).
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

pub(crate) fn json_response(status: StatusCode, map: &Map<String, Value>) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        axum::Json(Value::Object(map.clone())),
    )
        .into_response()
}

pub(crate) use crate::util::json_error;

fn internal_error() -> Response {
    json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
}

async fn read_capped(mut body: Body, limit: usize) -> (Vec<u8>, bool) {
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = body.frame().await {
        match chunk {
            Ok(f) => {
                if let Ok(frame_bytes) = f.into_data() {
                    if buf.len() + frame_bytes.len() > limit {
                        return (buf, true);
                    }
                    buf.extend_from_slice(&frame_bytes);
                }
            }
            Err(_) => return (buf, false),
        }
    }
    (buf, false)
}

/// express.json (default limit 1mb, strict) twin for the POST import:
/// non-JSON content-types leave req.body === {} (body-parser skips, the
/// route's `req.body || {}` keeps {}), malformed JSON answers the generic
/// 500 (global errorHandler), >1 MiB the 413 shape.
pub(crate) async fn read_json_body(req: Request, limit: usize) -> (Value, Option<Response>) {
    let is_json = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.to_ascii_lowercase()
                .replace(' ', "")
                .contains("application/json")
        });
    if !is_json {
        return (Value::Object(Map::new()), None);
    }
    let (b, too_big) = read_capped(req.into_body(), limit).await;
    if too_big {
        return (
            Value::Null,
            Some(json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Upload too large. Try exporting/importing in smaller batches.",
            )),
        );
    }
    if b.is_empty() {
        return (Value::Object(Map::new()), None);
    }
    if let Ok(v @ (Value::Object(_) | Value::Array(_))) = serde_json::from_slice::<Value>(&b) {
        return (v, None);
    }
    tracing::error!("precons: invalid JSON body");
    (Value::Null, Some(internal_error()))
}

/// GET /api/precons — routes/precons.js GET /.
pub async fn route_precons(State(st): State<AppState>, req: Request) -> Response {
    if !st.owns("precons") || req.method() != Method::GET {
        return crate::proxy(State(st), req).await;
    }
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st), req).await;
    };
    let headers: HeaderMap = req.headers().clone();
    let token = bearer_token(&headers).map(str::to_string);
    if let Err(res) = authenticate_async(&pool, token.as_deref(), true).await {
        return res;
    }
    let q = js_trim(&crate::lists_reads::qs_string(req.uri().query(), "q")).to_string();
    if q.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "q is required");
    }
    let base = st.mtgjson_base.clone();
    let path = st.precons_index_path.clone();
    match get_precon_index(&base, &path).await {
        Ok(index) => {
            let filtered: Vec<Value> = index
                .decks
                .iter()
                .filter(|d| is_precon(d))
                .cloned()
                .collect();
            let results: Vec<Value> = rank_precons(&filtered, &q)
                .into_iter()
                .take(50)
                .map(|d| {
                    let mut obj = d.as_object().cloned().unwrap_or_default();
                    obj.remove("_score");
                    obj.remove("_at");
                    Value::Object(obj)
                })
                .collect();
            let mut out = Map::new();
            out.insert("results".into(), Value::Array(results));
            out.insert("stale".into(), Value::Bool(index.source == "stale"));
            out.insert(
                "mtgjsonDate".into(),
                if truthy(&index.mtgjson_date) {
                    index.mtgjson_date
                } else {
                    Value::String(String::new())
                },
            );
            json_response(StatusCode::OK, &out)
        }
        Err(e) => {
            let status =
                StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            json_error(status, &format!("Precon search failed: {}", e.message))
        }
    }
}

mod import;

pub use import::route_import;
pub(crate) use import::{js_number, num_out};

/// `PathBuf` re-export for `AppState` wiring without importing `PathBuf` here.
pub fn default_index_path(db_path: Option<&PathBuf>) -> PathBuf {
    db_path
        .and_then(|p| p.parent())
        .map_or_else(|| PathBuf::from("precons.json"), |d| d.join("precons.json"))
}
