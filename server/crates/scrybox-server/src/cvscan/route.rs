//! POST /api/scan-match (routes/collection.js:279): the rate limiter, body
//! gates, the blocking match sweep, card-cache hydration legs, and warm-up.

// ---------------------------------------------------------------------------
// POST /api/scan-match (routes/collection.js:279)
// ---------------------------------------------------------------------------

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use std::net::SocketAddr;

use serde_json::{Map, Value};
use std::sync::{Arc, OnceLock};

use crate::auth::bearer_token;
use crate::cards_tags::read_body;
use crate::cardscan;
use crate::db::DbPool;
use crate::ip_limit::{self, FixedWindowLimiter, Verdict};
use crate::AppState;

use super::catalog::{is_built, load_all};
use super::engine::node_base64_decode;
use super::match_pipeline::{match_scan, parse_set_list, ScanJob as MatchJob};
use super::TOP_K;

/// `searchLimiter` cap: 300 requests per client IP per window. The 429
/// `Retry-After: "300;w=900"` header in `handle_scan_match` must stay in
/// sync with these two constants.
const SEARCH_LIMIT_MAX: u64 = 300;
/// `searchLimiter` window: 15 minutes, in milliseconds.
const SEARCH_LIMIT_WINDOW_MS: u64 = 15 * 60 * 1000;
/// Node: decoded length < 100 → 400 'Invalid image data'.
const MIN_IMAGE_BYTES: usize = 100;

/// express-rate-limit v8 searchLimiter twin: 300 / 15 min per client IP.
pub(crate) fn search_limiter() -> &'static FixedWindowLimiter {
    static L: OnceLock<FixedWindowLimiter> = OnceLock::new();
    L.get_or_init(|| FixedWindowLimiter::new(SEARCH_LIMIT_MAX, SEARCH_LIMIT_WINDOW_MS))
}

pub(crate) use crate::util::now_ms_u64 as now_ms;

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Bool(true) | Value::Array(_) | Value::Object(_)) => true,
    }
}

fn owns(st: &AppState) -> bool {
    st.owns("scan_match")
}

/// Whether `hydrate()`'s Scryfall fetch legs already ran locally (standalone
/// mode — a `card_cache` miss is then Node's null arm) or still mean
/// Forward-to-Node, which re-runs the whole request there.
#[derive(Clone, Copy)]
enum FetchLegs {
    Prefetched,
    ForwardOnMiss,
}

impl FetchLegs {
    fn is_prefetched(self) -> bool {
        matches!(self, Self::Prefetched)
    }
}

/// `getCardById`'s cache leg only (`SELECT * FROM card_cache WHERE id = ?`
/// then `parseCardRow`). A miss means Node WOULD FETCH from Scryfall —
/// unit-6a hydration policy: Forward the whole request rather than
/// half-answer.
enum Hydrate {
    Done(Map<String, Value>),
    Unchanged(Map<String, Value>),
    Forward,
}

fn hydrate_candidate(
    conn: &rusqlite::Connection,
    cand: &Map<String, Value>,
    lang_name: &str,
    fetch: FetchLegs,
) -> Result<Hydrate, String> {
    use rusqlite::types::Value as SqlValue;
    let card_id = match cand.get("cardId") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => return Ok(Hydrate::Unchanged(cand.clone())),
    };
    let row = crate::decks_reads::one_row(
        conn,
        "SELECT * FROM card_cache WHERE id = ?1",
        &[SqlValue::Text(card_id)],
    )
    .map_err(|e| e.to_string())?;
    let Some(row) = row else {
        // Node would scryGet(/cards/<uuid>) + cacheCards → Forward. When the
        // fetch leg already ran here (standalone), a miss is Node's
        // `if (!card) return cand`.
        if fetch.is_prefetched() {
            return Ok(Hydrate::Unchanged(cand.clone()));
        }
        return Ok(Hydrate::Forward);
    };
    let card = Value::Object(
        crate::decks_reads::parse_card_row(&row).map_err(|e| format!("parseCardRow: {e}"))?,
    );

    let (_code, scry) = crate::search::lang_codes(Some(lang_name));
    let mut use_card = card.clone();
    if scry != "en" {
        match localized_printing(conn, &card, &scry, fetch)? {
            LocLeg::Found(m) => use_card = Value::Object(m),
            LocLeg::Absent => {}
            LocLeg::Forward => return Ok(Hydrate::Forward),
        }
    }

    // {...cand, name, set, number, card} — existing keys keep their position,
    // the four hydration keys append in this order.
    let mut out = cand.clone();
    out.insert(
        "name".into(),
        use_card.get("name").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "set".into(),
        use_card.get("set_id").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "number".into(),
        use_card.get("number").cloned().unwrap_or(Value::Null),
    );
    out.insert("card".into(), use_card);
    Ok(Hydrate::Done(out))
}

/// The result of `getPrintingInLang`'s cache-only leg for one candidate.
enum LocLeg {
    Found(Map<String, Value>),
    Absent,
    Forward,
}

/// `getPrintingInLang` (`card.set_id`, `card.number`, lang) cache-only leg:
/// the localized printing row, Node's null (`Absent` — used only when the
/// fetch leg already ran), or the would-fetch (`Forward`).
fn localized_printing(
    conn: &rusqlite::Connection,
    card: &Value,
    scry_lang: &str,
    fetch: FetchLegs,
) -> Result<LocLeg, String> {
    use rusqlite::types::Value as SqlValue;
    let set_id = card.get("set_id").cloned().unwrap_or(Value::Null);
    let number = card.get("number").cloned().unwrap_or(Value::Null);
    let set_str = match &set_id {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => crate::mfx_payload::js_to_string(other),
    };
    if set_str.is_empty() || !truthy(Some(&number)) {
        return Ok(LocLeg::Absent);
    }
    let name = crate::search::to_name(Some(scry_lang));
    let number_str = if number.is_string() {
        number.as_str().unwrap_or_default().to_string()
    } else {
        crate::mfx_payload::js_to_string(&number)
    };
    let loc = crate::decks_reads::one_row(
        conn,
        "SELECT * FROM card_cache WHERE set_id = ?1 AND number = ?2 AND language = ?3 LIMIT 1",
        &[
            SqlValue::Text(set_str.to_lowercase()),
            SqlValue::Text(number_str),
            SqlValue::Text(name),
        ],
    )
    .map_err(|e| e.to_string())?;
    match loc {
        Some(loc_row) => Ok(LocLeg::Found(
            crate::decks_reads::parse_card_row(&loc_row)
                .map_err(|e| format!("parseCardRow: {e}"))?,
        )),
        // getPrintingInLang null → `localized || card`.
        None if fetch.is_prefetched() => Ok(LocLeg::Absent),
        // Node would scryGet the localized printing → Forward.
        None => Ok(LocLeg::Forward),
    }
}

/// The request kept replay-ready after `read_body` split it (P-9): every
/// gate that declines to answer replays the untouched parts + body +
/// headers to the Node upstream.
struct PendingRequest {
    parts: Parts,
    bytes: Vec<u8>,
    headers: HeaderMap,
}

impl PendingRequest {
    fn into_replay(self) -> Request {
        let mut req = Request::from_parts(self.parts, Body::from(self.bytes));
        *req.headers_mut() = self.headers;
        req
    }
}

fn scan_failed() -> Response {
    cardscan::res_json(
        StatusCode::INTERNAL_SERVER_ERROR,
        &serde_json::json!({ "error": "Scan match failed" }),
    )
}

fn scan_failed_limited(verdict: &Verdict) -> Response {
    with_limit_headers(scan_failed(), verdict)
}

fn too_many_searches_limited(verdict: &Verdict) -> Response {
    with_limit_headers(
        crate::cards_tags::json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many searches. Please slow down and try again shortly.",
        ),
        verdict,
    )
}

fn missing_image_limited(verdict: &Verdict) -> Response {
    with_limit_headers(
        cardscan::res_json(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({ "error": "Missing image" }),
        ),
        verdict,
    )
}

/// express-rate-limit v8 headers: `policy`/`limit` are the static twins of
/// the `SEARCH_LIMIT_*` constants; `remaining`/`reset` carry the verdict.
fn with_limit_headers(mut res: Response, verdict: &Verdict) -> Response {
    let h = res.headers_mut();
    h.insert("ratelimit-policy", HeaderValue::from_static("300;w=900"));
    h.insert("ratelimit-limit", HeaderValue::from_static("300"));
    // INFALLIBLE: decimal integer strings are always valid header values.
    h.insert(
        "ratelimit-remaining",
        HeaderValue::from_str(&verdict.remaining.to_string()).expect("digits are a valid header"),
    );
    // INFALLIBLE: decimal integer strings are always valid header values.
    h.insert(
        "ratelimit-reset",
        HeaderValue::from_str(&verdict.reset_secs.to_string()).expect("digits are a valid header"),
    );
    if verdict.blocked {
        // INFALLIBLE: decimal integer strings are always valid header values.
        h.insert(
            "retry-after",
            HeaderValue::from_str(&verdict.reset_secs.to_string())
                .expect("digits are a valid header"),
        );
    }
    res
}

/// Everything before the limiter counts the request: pool presence,
/// authenticateToken (async pool checkout), and the bigJson body read +
/// strict-JSON parse. Answer/Replay map to the handler's early returns.
enum Gate {
    Answer(Response),
    Replay(Request),
    Ready {
        pool: Arc<DbPool>,
        pending: PendingRequest,
        body: Value,
    },
}

async fn authenticate_and_read_body(st: &AppState, req: Request) -> Gate {
    // authenticateToken (global /api gate, runs before bigJson + the limiter).
    // M5 (REVIEW) same-class (iter-55): auth via get_async (idle-pop /
    // blocking-pool hop, never a worker park) — marketplace iter-83/84 shape,
    // cardscan_park scan_match pin (red-before-fix measured).
    let pool = match st.db.as_ref() {
        Some(p) => Arc::clone(p),
        None => return Gate::Replay(req),
    };
    let token = bearer_token(req.headers()).map(str::to_string);
    let user = match crate::auth::authenticate_async(&pool, token.as_deref(), false).await {
        Ok(u) => u,
        Err(res) => {
            // Auth failed with a body still queued: drain-and-discard with
            // Node-comparable bounds (REVIEW-auth.md H1 — the old
            // to_bytes(.., usize::MAX) "drain" buffered the whole stream).
            let (_parts, mut body) = req.into_parts();
            crate::drain_request_body(&mut body).await;
            return Gate::Answer(res);
        }
    };
    // Node bumps the user's stats generation on this authenticated POST
    // (invalidateOnWrite runs before the collection router).
    crate::stats::on_native_write(st, user.id);

    // authenticateToken has passed; this is a bigJson path (server.js:461) —
    // the post-auth parser 413s on >15mb JSON, everything else rides the
    // parser-skip semantics with an empty body.
    let (parts, bytes, oversize) = read_body(req, crate::collection_writes::BODY_BIG).await;
    if oversize && crate::collection_writes::is_json_ct(&parts.headers) {
        return Gate::Answer(crate::collection_writes::too_large());
    }
    let headers = parts.headers.clone();
    let pending = PendingRequest {
        parts,
        bytes,
        headers,
    };
    match cardscan::parse_outer_json(&pending.headers, &pending.bytes) {
        Ok(v) => Gate::Ready {
            pool,
            pending,
            body: v,
        },
        // strict bigJson rejects scalars/null/oversize — Node's parser owns
        // that error page; replay the untouched request.
        // Node-zero: bigJson's SyntaxError reaches the global handler's 500
        // (server.js:634) BEFORE the limiter counts the request.
        Err(()) if cardscan::standalone(st) => {
            Gate::Answer(crate::collection_writes::internal_error())
        }
        Err(()) => Gate::Replay(pending.into_replay()),
    }
}

/// A validated scan-match job: everything `match_scan` needs, extracted
/// after the post-limiter body gates passed.
struct ScanJob {
    image: Vec<u8>,
    sets: Vec<String>,
    lang_name: String,
    cropped: bool,
}

/// Outcome of the post-limiter body gates. Answers carry the limiter
/// headers already applied; Forward sends the whole request to Node.
enum ScanGate {
    Answer(Response),
    Forward,
    Proceed(ScanJob),
}

fn not_built_limited(lang_name: &str, verdict: &Verdict) -> Response {
    with_limit_headers(
        cardscan::res_json(
            StatusCode::SERVICE_UNAVAILABLE,
            &serde_json::json!({
                "lang": lang_name,
                "candidates": [],
                "verified": false,
                "notBuilt": true,
                "error": "No scan catalog is built for this language yet. An admin can build one from Settings → Scan catalogs.",
            }),
        ),
        verdict,
    )
}

/// The post-limiter body gates in Node's order: image presence and
/// decodability, language, catalog-built, `set` parse, ORT availability.
/// Node's order pins the not-built 503 ahead of the garbage-`set` 500.
fn gate_scan_request(st: &AppState, body: &Value, verdict: &Verdict) -> ScanGate {
    // const { image, set = '', lang, cropped = false } = req.body || {}
    let Value::Object(body_obj) = body else {
        // body-parser strict accepts arrays too; destructuring an array
        // yields all-undefined → the Missing image 400.
        return ScanGate::Answer(missing_image_limited(verdict));
    };
    let Some(Value::String(image)) = body_obj.get("image") else {
        return ScanGate::Answer(missing_image_limited(verdict));
    };
    if image.is_empty() {
        return ScanGate::Answer(missing_image_limited(verdict));
    }
    let base64 = match image.find(',') {
        Some(i) => &image[i + 1..],
        None => image.as_str(),
    };
    let buf = node_base64_decode(base64);
    if buf.len() < MIN_IMAGE_BYTES {
        return ScanGate::Answer(with_limit_headers(
            cardscan::res_json(
                StatusCode::BAD_REQUEST,
                &serde_json::json!({ "error": "Invalid image data" }),
            ),
            verdict,
        ));
    }
    let lang_input: Option<String> = match body_obj.get("lang") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(crate::mfx_payload::js_to_string(other)),
    };
    let lang_name = crate::search::to_name(lang_input.as_deref());
    let cropped = truthy(body_obj.get("cropped"));

    // Node's order: the isBuilt gate is checked BEFORE the match() call, and
    // parseSetList only throws while evaluating match()'s arguments — so a
    // not-built language with a garbage `set` answers 503, not 500.
    if !is_built("mtg", &lang_name) {
        return ScanGate::Answer(not_built_limited(&lang_name, verdict));
    }
    // set is a number/object/array: (set||'').split throws upstream → 500.
    let Ok(sets) = parse_set_list(body_obj.get("set")) else {
        return ScanGate::Answer(scan_failed_limited(verdict));
    };
    // No ORT dylib configured → the pipeline cannot run here; Node (with its
    // own bundled runtime) answers the whole request.
    if std::env::var("ORT_DYLIB_PATH")
        .unwrap_or_default()
        .is_empty()
    {
        // Node-zero: no runtime and nobody to forward to — the model load
        // failing inside Node's try is its catch-all 500.
        if cardscan::standalone(st) {
            tracing::error!("scan-match: ORT_DYLIB_PATH unset in standalone mode");
            return ScanGate::Answer(scan_failed_limited(verdict));
        }
        return ScanGate::Forward;
    }
    ScanGate::Proceed(ScanJob {
        image: buf,
        sets,
        lang_name,
        cropped,
    })
}

/// `match_scan` on the blocking pool (ONE hop — the ONNX sweep must never
/// park a runtime worker). Any fault maps to Node's catch-all 500.
#[expect(clippy::result_large_err, reason = "route-edge error type")]
async fn run_match_scan(pool: &Arc<DbPool>, job: &ScanJob) -> Result<Map<String, Value>, Response> {
    let buf = job.image.clone();
    let sets = job.sets.clone();
    let lang = job.lang_name.clone();
    let cropped = job.cropped;
    let pool2 = Arc::clone(pool);
    let task = tokio::task::spawn_blocking(move || {
        match_scan(&MatchJob {
            buf: &buf,
            game: "mtg",
            top_k: TOP_K,
            sets: &sets,
            lang: Some(&lang),
            crop: cropped.into(),
            pool: &pool2,
        })
    });
    // Node's catch prints the message and answers the same 500 either way.
    let value = match task.await {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            tracing::warn!("scan-match match_scan failed: {}", e.0);
            return Err(scan_failed());
        }
        Err(join) => {
            tracing::warn!("scan-match match_scan panicked: {join}");
            return Err(scan_failed());
        }
    };
    // The hydrate fold needs the result object; anything else is a broken
    // pipeline answer → Node's catch-all 500.
    match value {
        Value::Object(m) => Ok(m),
        _ => Err(scan_failed()),
    }
}

/// Outcome of the blocking-pool hydrate fold: hydrated candidates, a failed
/// pool checkout (Node's throw → 500), or a would-fetch (Forward to Node).
enum HydrateLeg {
    Done(Vec<Value>),
    Pool,
    Forward,
}

/// Hydrate candidates ({name,set,number,card}); any would-fetch forwards the
/// WHOLE request so Node re-runs it end-to-end (unit-6a policy).
///
/// M5 (REVIEW) same-class (iter-55): the pool checkout + hydrate loop run
/// on the blocking pool (ONE hop), never inline on the runtime worker —
/// `db.rs` `get()` parks on the live-cap Condvar and a parked worker starves
/// the runtime (iter-82 shape; cardscan `ScanLeg` iter-54 / marketplace
/// iter-83/84 twin). A join panic mirrors the Forward arm (DB fault → 500).
async fn hydrate_candidates(
    pool: &Arc<DbPool>,
    cands: Vec<Value>,
    lang_name: &str,
    fetch: FetchLegs,
) -> HydrateLeg {
    let pool_h = Arc::clone(pool);
    let lang_h = lang_name.to_string();
    tokio::task::spawn_blocking(move || -> HydrateLeg {
        let Ok(conn) = pool_h.get() else {
            return HydrateLeg::Pool;
        };
        let mut hydrated = Vec::with_capacity(cands.len());
        for cand in &cands {
            let cand_map = match cand {
                Value::Object(m) => m.clone(),
                other => {
                    hydrated.push(other.clone());
                    continue;
                }
            };
            match hydrate_candidate(&conn, &cand_map, &lang_h, fetch) {
                Ok(Hydrate::Done(m) | Hydrate::Unchanged(m)) => hydrated.push(Value::Object(m)),
                // would-fetch or DB oddity: whole-request replay to Node.
                Ok(Hydrate::Forward) | Err(_) => {
                    tracing::warn!(card = ?cand_map.get("cardId"), "scan-match hydrate Forward-to-Node");
                    return HydrateLeg::Forward;
                }
            }
        }
        HydrateLeg::Done(hydrated)
    })
    .await
    .unwrap_or_else(|join| {
        tracing::warn!("scan-match hydrate panicked: {join}");
        HydrateLeg::Forward
    })
}

/// `POST /api/scan-match` — `cvScan.match()` twin: body/auth gates, rate
/// limit, data-URL image decode, `match_scan` on the blocking pool,
/// candidate hydration, and the res.json reply with the limiter headers.
pub async fn handle_scan_match(
    State(st): State<AppState>,
    cc: ConnectInfo<SocketAddr>,
    req: Request,
) -> Response {
    if req.method() != Method::POST || !owns(&st) {
        return crate::proxy(State(st), req).await;
    }
    let (pool, pending, body) = match authenticate_and_read_body(&st, req).await {
        Gate::Answer(res) => return res,
        Gate::Replay(req) => return crate::proxy(State(st), req).await,
        Gate::Ready {
            pool,
            pending,
            body,
        } => (pool, pending, body),
    };

    // searchLimiter AFTER auth (Node's middleware order): 300 / 15 min / IP.
    let key = ip_limit::client_ip_key(Some(cc.0.ip()), &pending.headers, &st.trust_proxy);
    let verdict = search_limiter().hit(&key, now_ms());
    if verdict.blocked {
        return too_many_searches_limited(&verdict);
    }

    let job = match gate_scan_request(&st, &body, &verdict) {
        ScanGate::Answer(res) => return res,
        ScanGate::Forward => return crate::proxy(State(st), pending.into_replay()).await,
        ScanGate::Proceed(job) => job,
    };
    let mut result = match run_match_scan(&pool, &job).await {
        Ok(m) => m,
        Err(res) => return with_limit_headers(res, &verdict),
    };
    let cands = result
        .get("candidates")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    // Standalone (no Node upstream): there is nobody to Forward to, so run
    // Node's own fetch legs here — getCardById / getPrintingInLang scryGet +
    // cacheCards for every card_cache miss — then hydrate with misses mapped
    // to Node's null arms instead of Forward.
    let fetch = if cardscan::standalone(&st) {
        FetchLegs::Prefetched
    } else {
        FetchLegs::ForwardOnMiss
    };
    if fetch.is_prefetched() {
        prefetch_missing(&st.scry, &pool, &cands, &job.lang_name).await;
    }
    let hydrated = match hydrate_candidates(&pool, cands, &job.lang_name, fetch).await {
        HydrateLeg::Done(h) => h,
        HydrateLeg::Pool => return with_limit_headers(scan_failed(), &verdict),
        HydrateLeg::Forward => {
            // Standalone: Forward is impossible (fetch legs exhausted); a DB
            // fault is a throw inside Node's try → its 500.
            if fetch.is_prefetched() {
                return with_limit_headers(scan_failed(), &verdict);
            }
            return crate::proxy(State(st), pending.into_replay()).await;
        }
    };
    result.insert("candidates".into(), Value::Array(hydrated));
    with_limit_headers(
        cardscan::res_json(StatusCode::OK, &Value::Object(result)),
        &verdict,
    )
}

/// `scryfallApi.getCardById` with its fetch leg: `card_cache` first, else
/// `scryGet('/cards/<rawId>')` → `cacheCards([normalizeCard(data)])`. None =
/// Node's null (404, transport error, or a throwing cache write).
pub(crate) async fn fetch_card_by_id(
    scry: &crate::scryfall::Scry,
    pool: &Arc<DbPool>,
    card_id: &str,
) -> Option<Map<String, Value>> {
    use rusqlite::types::Value as SqlValue;
    {
        // M5: the cache read must not park a runtime worker on the live-cap
        // Condvar (cardscan handlers prefetch through here; cardscan_park pins).
        let conn = pool.get_async().await.ok()?;
        if let Some(row) = crate::decks_reads::one_row(
            &conn,
            "SELECT * FROM card_cache WHERE id = ?1",
            &[SqlValue::Text(card_id.to_string())],
        )
        .ok()?
        {
            return crate::decks_reads::parse_card_row(&row).ok();
        }
    }
    let raw = card_id.strip_prefix("mtg-").unwrap_or(card_id);
    let path = format!("/cards/{}", crate::sidecar::encode_uri_component(raw));
    let v = match scry
        .get_opt(&path, &crate::scryfall::ScryOpts::default())
        .await
    {
        Ok(Some(v)) if v.is_object() => v,
        _ => return None,
    };
    let norm = crate::sidecar::normalize_card(&v, &crate::search::to_name(None));
    let pool = Arc::clone(pool);
    let n2 = norm.clone();
    let wrote = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let conn = pool.get().map_err(|e| e.to_string())?;
        crate::card_cache::cache_normalized_cards(&conn, std::slice::from_ref(&n2))
            .map_err(|e| e.to_string())
    })
    .await;
    match wrote {
        Ok(Ok(())) => Some(norm),
        _ => None,
    }
}

/// Standalone twin of the fetch halves of Node's `scryfallApi.getCardById`
/// (`scryGet('/cards/<rawId>')` → `cacheCards([normalizeCard(data)])`) and
/// `getPrintingInLang` (`scryGet('/cards/<set>/<number>/<code>')`, kept only
/// when Scryfall really answered in that language). Every failure is Node's
/// swallowed catch → null; the caller then hydrates with `fetch_exhausted`.
pub(crate) async fn prefetch_missing(
    scry: &crate::scryfall::Scry,
    pool: &Arc<DbPool>,
    cands: &[Value],
    lang_name: &str,
) {
    let (want_code, scry_code) = crate::search::lang_codes(Some(lang_name));
    let opts = crate::scryfall::ScryOpts::default();
    let lang = PrefetchLang {
        want: want_code,
        scry: scry_code,
        opts: &opts,
    };
    for cand in cands {
        prefetch_candidate(scry, pool, &lang, cand).await;
    }
}

/// The language pair + shared request options driving one prefetch pass
/// (P-9: the tuple the two fetch legs always travelled with, named).
struct PrefetchLang<'a> {
    want: String,
    scry: String,
    opts: &'a crate::scryfall::ScryOpts,
}

/// A candidate's two fetch legs: the base card, then — for a non-English
/// request — the localized printing. Node's swallowed catches all return
/// early as null.
async fn prefetch_candidate(
    scry: &crate::scryfall::Scry,
    pool: &Arc<DbPool>,
    lang: &PrefetchLang<'_>,
    cand: &Value,
) {
    use rusqlite::types::Value as SqlValue;
    let Some(card_id) = cand
        .get("cardId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    let Some(card) = fetch_card_by_id(scry, pool, card_id).await else {
        return;
    };
    if lang.scry == "en" {
        return;
    }
    let js = |v: Option<&Value>| match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(o) => crate::mfx_payload::js_to_string(o),
    };
    let set = js(card.get("set_id")).to_lowercase();
    let number = js(card.get("number"));
    if set.is_empty() || number.is_empty() {
        return;
    }
    let name = crate::search::to_name(Some(&lang.scry));
    let cached = |sql: &'static str, params: Vec<SqlValue>| -> Option<Map<String, Value>> {
        let conn = pool.get().ok()?;
        let row = crate::decks_reads::one_row(&conn, sql, &params).ok()??;
        crate::decks_reads::parse_card_row(&row).ok()
    };
    if cached(
        "SELECT * FROM card_cache WHERE set_id = ?1 AND number = ?2 AND language = ?3 LIMIT 1",
        vec![
            SqlValue::Text(set.clone()),
            SqlValue::Text(number.clone()),
            SqlValue::Text(name.clone()),
        ],
    )
    .is_some()
    {
        return;
    }
    let path = format!(
        "/cards/{}/{}/{}",
        crate::sidecar::encode_uri_component(&set),
        crate::sidecar::encode_uri_component(&number),
        lang.scry
    );
    let Ok(Some(v)) = scry.get_opt(&path, lang.opts).await else {
        return;
    };
    if !v.is_object() {
        return;
    }
    let norm = crate::sidecar::normalize_card(&v, &name);
    let got = crate::search::lang_codes(norm.get("language").and_then(Value::as_str)).0;
    if got == lang.want {
        cache_card(pool, norm).await;
    }
}

/// cacheCards twin: the normalized card into `card_cache` on the blocking
/// pool. Node's swallowed catch → null: a failed write is dropped; log it
/// (H-ERR-3: no silent swallow).
async fn cache_card(pool: &Arc<DbPool>, norm: Map<String, Value>) {
    let pool = Arc::clone(pool);
    let wrote = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let conn = pool.get().map_err(|e| e.to_string())?;
        crate::card_cache::cache_normalized_cards(&conn, std::slice::from_ref(&norm))
            .map_err(|e| e.to_string())
    })
    .await;
    match wrote {
        Ok(Ok(())) => {}
        Ok(Err(err)) => tracing::warn!("scan-match prefetch cache write failed: {err}"),
        Err(join) => tracing::warn!("scan-match prefetch cache write panicked: {join}"),
    }
}

/// Boot-warm opt-in (Gate D iter-23; owner ruling 2026-11-11 — heavy assets
/// load lazily on first use). Node's `server.js` warms `cvScan` at boot;
/// Rust does NOT unless `SCRYBOX_CVSCAN_WARM` is 1/true: the eager warm
/// pins ~168 MB of `VmHWM` (ort dylib + ONNX sessions + English catalog npz +
/// `rowSets`) from t=0 with zero request demand. `match_scan()` lazy-loads
/// and caches on first use either way, so opt-out only shifts the cost to
/// the first scan-match request.
pub fn warm_requested() -> bool {
    std::env::var("SCRYBOX_CVSCAN_WARM").is_ok_and(|v| v == "1" || v == "true")
}

/// `server.js` startup warm twin: preload models + the English catalog so
/// the first scan pays npz/ORT init costs once, at boot, not in a request.
/// Gated by `warm_requested()` — opt-in since Gate D iter-23.
pub fn spawn_warm() {
    tokio::spawn(async move {
        // A warm fault is non-fatal (the first scan lazy-loads anyway);
        // log it instead of swallowing (H-ERR-3).
        let warm = tokio::task::spawn_blocking(|| {
            if is_built("mtg", "English") && load_all("mtg", None).is_err() {
                tracing::warn!("cvscan boot warm: English catalog load failed");
            }
        });
        if let Err(join) = warm.await {
            tracing::warn!("cvscan boot warm panicked: {join}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::IntoResponse;
    use std::sync::Mutex;
    // MVP standalone: a card_cache miss used to Forward the whole scan-match
    // request to Node — with no Node upstream that was a 502 for every scan
    // whose candidate the install had never cached. The fetch legs now run
    // locally (getCardById / getPrintingInLang twins).
    type Hits = Arc<Mutex<Vec<String>>>;

    fn card_json(id: &str, lang: &str, name: &str) -> Value {
        serde_json::json!({
            "object": "card", "id": id, "name": name, "lang": lang, "printed_name": name,
            "set": "eld", "set_name": "Throne of Eldraine", "collector_number": "126",
            "rarity": "common", "type_line": "Instant", "cmc": 2.0, "color_identity": ["R"],
            "image_uris": {"normal": "http://x/n.jpg"}, "prices": {"usd": "0.10"}
        })
    }

    fn serve_card(hits: &Hits, id: &str) -> Response {
        hits.lock().unwrap().push(format!("/cards/{id}"));
        if id == "aaaaaaaa-0000-0000-0000-000000000001" {
            axum::Json(card_json(id, "en", "Fling")).into_response()
        } else {
            (
                StatusCode::NOT_FOUND,
                axum::Json(serde_json::json!({"object": "error", "status": 404})),
            )
                .into_response()
        }
    }

    fn serve_localized(hits: &Hits, set: &str, num: &str, lang: &str) -> Response {
        hits.lock()
            .unwrap()
            .push(format!("/cards/{set}/{num}/{lang}"));
        axum::Json(card_json(
            "aaaaaaaa-0000-0000-0000-0000000000ja",
            lang,
            "Fling-ja",
        ))
        .into_response()
    }

    async fn scry_mock() -> (crate::scryfall::Scry, Hits) {
        use axum::extract::Path;
        use axum::routing::get;
        use axum::Router;
        let hits: Hits = Arc::new(Mutex::new(Vec::<String>::new()));
        let r = Router::new()
            .route(
                "/cards/{id}",
                get({
                    let hits = Arc::clone(&hits);
                    move |Path(id): Path<String>| {
                        let hits = Arc::clone(&hits);
                        async move { serve_card(&hits, &id) }
                    }
                }),
            )
            .route(
                "/cards/{set}/{num}/{lang}",
                get({
                    let hits = Arc::clone(&hits);
                    move |Path((set, num, lang)): Path<(String, String, String)>| {
                        let hits = Arc::clone(&hits);
                        async move { serve_localized(&hits, &set, &num, &lang) }
                    }
                }),
            );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, r).await.unwrap() });
        let scry = crate::scryfall::Scry::new(crate::scryfall::ScryEnv {
            local: false,
            local_url: format!("http://{addr}"),
            base_url: format!("http://{addr}"),
            gap_scale: 0.0,
        });
        (scry, hits)
    }

    fn mvp_pool() -> (tempfile::TempDir, Arc<DbPool>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(include_str!("../../tests/schema_fixture.sql"))
            .unwrap();
        (dir, Arc::new(DbPool::open(path, 2).unwrap()))
    }

    #[tokio::test]
    async fn standalone_prefetch_hydrates_card_cache_miss() {
        let (scry, hits) = scry_mock().await;
        let (_d, pool) = mvp_pool();
        let cands = vec![
            serde_json::json!({"cardId": "mtg-aaaaaaaa-0000-0000-0000-000000000001", "score": 0.9}),
            serde_json::json!({"cardId": "mtg-aaaaaaaa-0000-0000-0000-0000dead", "score": 0.1}),
        ];
        prefetch_missing(&scry, &pool, &cands, "English").await;
        let conn = pool.get().unwrap();
        // Fetched + cached: hydrates fully (was Forward → standalone 502).
        match hydrate_candidate(
            &conn,
            cands[0].as_object().unwrap(),
            "English",
            FetchLegs::Prefetched,
        )
        .unwrap()
        {
            Hydrate::Done(m) => {
                assert_eq!(m["name"], "Fling");
                assert_eq!(m["set"], "eld");
                assert_eq!(m["number"], "126");
            }
            _ => panic!("expected Done after standalone fetch"),
        }
        // Scryfall 404: Node's `if (!card) return cand` — unchanged, never Forward.
        match hydrate_candidate(
            &conn,
            cands[1].as_object().unwrap(),
            "English",
            FetchLegs::Prefetched,
        )
        .unwrap()
        {
            Hydrate::Unchanged(m) => assert_eq!(&Value::Object(m), &cands[1]),
            _ => panic!("expected Unchanged for a Scryfall 404"),
        }
        // Proxy mode keeps the Forward contract.
        assert!(matches!(
            hydrate_candidate(
                &conn,
                cands[1].as_object().unwrap(),
                "English",
                FetchLegs::ForwardOnMiss
            )
            .unwrap(),
            Hydrate::Forward
        ));
        // A second prefetch is served from card_cache (no refetch of the hit).
        let n = hits
            .lock()
            .unwrap()
            .iter()
            .filter(|h| h.ends_with("000000000001"))
            .count();
        prefetch_missing(&scry, &pool, &cands[..1], "English").await;
        assert_eq!(
            hits.lock()
                .unwrap()
                .iter()
                .filter(|h| h.ends_with("000000000001"))
                .count(),
            n
        );
    }

    #[tokio::test]
    async fn standalone_prefetch_fetches_localized_printing() {
        let (scry, hits) = scry_mock().await;
        let (_d, pool) = mvp_pool();
        let cands = vec![serde_json::json!({"cardId": "mtg-aaaaaaaa-0000-0000-0000-000000000001"})];
        prefetch_missing(&scry, &pool, &cands, "Japanese").await;
        assert!(
            hits.lock()
                .unwrap()
                .iter()
                .any(|h| h == "/cards/eld/126/ja"),
            "{:?}",
            hits.lock().unwrap()
        );
        let conn = pool.get().unwrap();
        match hydrate_candidate(
            &conn,
            cands[0].as_object().unwrap(),
            "Japanese",
            FetchLegs::Prefetched,
        )
        .unwrap()
        {
            Hydrate::Done(m) => assert_eq!(m["card"]["language"], "Japanese"),
            _ => panic!("expected localized Done"),
        }
    }
    #[test]
    fn boot_warm_is_opt_in() {
        // Gate D iter-23 (owner ruling: heavy assets lazy-load on first use).
        // The eager boot warm pinned ~168 MB of the 229 MB boot VmHWM floor;
        // default must be OFF, and 1/true must opt back into Node's shape.
        std::env::remove_var("SCRYBOX_CVSCAN_WARM");
        assert!(!warm_requested(), "default must be lazy");
        std::env::set_var("SCRYBOX_CVSCAN_WARM", "1");
        assert!(warm_requested());
        std::env::set_var("SCRYBOX_CVSCAN_WARM", "true");
        assert!(warm_requested());
        std::env::set_var("SCRYBOX_CVSCAN_WARM", "0");
        assert!(!warm_requested());
        std::env::set_var("SCRYBOX_CVSCAN_WARM", "yes");
        assert!(!warm_requested(), "only 1/true opt in");
        std::env::remove_var("SCRYBOX_CVSCAN_WARM");
    }

    #[test]
    fn truthy_js_table() {
        assert!(truthy(Some(&serde_json::json!([])))); // [] truthy
        assert!(truthy(Some(&serde_json::json!({}))));
        assert!(!truthy(Some(&serde_json::json!(""))));
        assert!(!truthy(Some(&serde_json::json!(0))));
        assert!(!truthy(Some(&Value::Null)));
        assert!(truthy(Some(&serde_json::json!("x"))));
    }
}
