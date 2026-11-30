//! Stateless catalog reads (Lane B unit 2b): `GET /api/admin/catalogs/languages`
//! and `GET /api/scan-sets` — the `catalog.listLanguages` + `catalog.setCounts`
//! + `cvScan.builtLangs` half of `catalog.js`/`cvScan.js`.
//!
//! The build-control routes (GET /catalogs, GET /catalogs/progress, POST
//! /catalogs/build, POST /catalogs/stop) stay on Node: the build engine keeps
//! its `current` job in the Node process (ONNX embed phase is Lane B unit 6),
//! so a Rust-served progress view would contradict a running Node build.
//! These two routes read only SQLite + the catalog meta files, so they are
//! deterministic across processes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::response::Response;
use serde_json::{Map, Value};

use crate::auth::{authenticate, bearer_token, AuthUser};
use crate::cards_tags::{json_error, json_response, query_param};
use crate::collection_writes::{
    internal_error, is_json_ct, node_exact, parse_body, read_parts, too_large, BodyOutcome,
    BODY_NORMAL,
};
use crate::db::DbPool;
use crate::AppState;

// ---------------------------------------------------------------------------
// utils/languages.js twin (shared/languages.json)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct LangEntry {
    pub(crate) code: String,
    pub(crate) name: String,
    pub(crate) scryfall: Option<String>,
}

pub(crate) fn load_languages(st: &AppState) -> Option<Vec<LangEntry>> {
    load_languages_dir(st.shared_dir.as_deref())
}

pub(crate) fn load_languages_dir(dir: Option<&Path>) -> Option<Vec<LangEntry>> {
    let file = dir?.join("languages.json");
    let text = std::fs::read_to_string(file).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let arr = v.as_array()?;
    let out = arr
        .iter()
        .filter_map(|e| {
            Some(LangEntry {
                code: e.get("code")?.as_str()?.to_string(),
                name: e.get("name")?.as_str()?.to_string(),
                scryfall: e.get("scryfall").and_then(|s| s.as_str()).map(String::from),
            })
        })
        .collect::<Vec<_>>();
    // Node's require() would fail the module on a malformed table; treat an
    // empty/garbage parse as "cannot answer" and let the caller proxy.
    if out.is_empty() {
        return None;
    }
    Some(out)
}

pub(crate) fn resolve_lang<'a>(langs: &'a [LangEntry], input: &str) -> &'a LangEntry {
    // resolve(): trim + lowercase, then byCode, byName (name lowercased),
    // byProvider (Scryfall's own spelling); unknown falls back to the first
    // entry (English) rather than throwing.
    let lower = input.trim().to_lowercase();
    langs
        .iter()
        .find(|l| l.code == lower)
        .or_else(|| langs.iter().find(|l| l.name.to_lowercase() == lower))
        .or_else(|| {
            langs
                .iter()
                .find(|l| l.scryfall.as_deref().map(str::to_lowercase) == Some(lower.clone()))
        })
        .unwrap_or(&langs[0])
}

/// `languages.toName(input)` — display name; anything unknown is English.
pub(crate) fn to_name(langs: &[LangEntry], input: Option<&str>) -> String {
    resolve_lang(langs, input.unwrap_or("")).name.clone()
}

/// `languages.toCode(input)` — `resolve(input).code`.
pub(crate) fn to_code(langs: &[LangEntry], input: &str) -> String {
    resolve_lang(langs, input).code.clone()
}

// ---------------------------------------------------------------------------
// catalog.js / cvScan.js file helpers (MODEL_DIR half)
// ---------------------------------------------------------------------------

fn model_dir(st: &AppState) -> Option<PathBuf> {
    st.model_dir.clone()
}

/// catalog.js/cvScan.js `suffix` — English keeps the bare filename.
fn suffix(lang: &str) -> String {
    if lang.is_empty() || lang == "en" || lang == "English" {
        String::new()
    } else {
        format!("-{}", lang.to_lowercase())
    }
}

fn local_bin(model: &Path, game: &str, lang: &str) -> PathBuf {
    model.join(format!("milo-{game}{}-local.bin", suffix(lang)))
}

fn local_meta(model: &Path, game: &str, lang: &str) -> PathBuf {
    model.join(format!("milo-{game}{}-local.json", suffix(lang)))
}

/// cvScan.hasLocal — a locally built catalog needs both halves.
fn has_local(model: &Path, game: &str, lang: &str) -> bool {
    local_bin(model, game, lang).exists() && local_meta(model, game, lang).exists()
}

/// cvScan.isBuilt — models present AND (this language, or the English
/// fallback, or the published .npz catalog).
fn is_built(model: &Path, game: &str, lang: &str) -> bool {
    if !model.join("cornelius.onnx").exists() || !model.join("milo.onnx").exists() {
        return false;
    }
    if has_local(model, game, lang) {
        return true;
    }
    has_local(model, game, "English") || model.join(format!("milo-{game}.npz")).exists()
}

/// catalog.embeddedIds — `new Set(JSON.parse(text).ids)` inside a try/catch:
/// parse OK with ids missing/null is an EMPTY set (still `local`), a string
/// iterates its chars, a non-iterable throws (=> None), parse failure => None.
fn embedded_ids(meta: &Path) -> Option<HashSet<String>> {
    let text = std::fs::read_to_string(meta).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    match v.get("ids") {
        None | Some(Value::Null) => Some(HashSet::new()),
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .map(|x| match x {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    Value::Bool(b) => b.to_string(),
                    _ => String::new(),
                })
                .collect(),
        ),
        Some(Value::String(s)) => Some(s.chars().map(|c| c.to_string()).collect()),
        Some(_) => None,
    }
}

/// catalog.listLanguages `built.rows` — `JSON.parse(text).ids.length`:
/// array -> len, string -> char count, missing/other -> null (throw).
fn meta_rows(meta: &Path) -> Option<usize> {
    let text = std::fs::read_to_string(meta).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    match v.get("ids") {
        Some(Value::Array(items)) => Some(items.len()),
        Some(Value::String(s)) => Some(s.chars().count()),
        _ => None,
    }
}

/// `built` field of a language row: `{"rows": n}` from the local meta file,
/// or JSON null when the meta has no usable ids.
fn built_meta_value(meta: &Path) -> Value {
    match meta_rows(meta) {
        Some(rows) => {
            let mut m = Map::new();
            m.insert("rows".into(), Value::from(rows as i64));
            Value::Object(m)
        }
        None => Value::Null,
    }
}

// ---------------------------------------------------------------------------
// GET /api/admin/catalogs/languages
// ---------------------------------------------------------------------------

/// `router.use(authenticateToken, requireAdmin)` from routes/admin.js —
/// after the shared auth gate, an API key is refused on the admin surface
/// and the role must be admin.
fn admin_gate(user: &AuthUser) -> Option<Response> {
    if user.via_api_key {
        return Some(json_error(
            axum::http::StatusCode::FORBIDDEN,
            "API keys cannot access admin endpoints. Use a login session.",
        ));
    }
    if user.role.as_deref() != Some("admin") {
        return Some(json_error(
            axum::http::StatusCode::FORBIDDEN,
            "Access denied. Administrator privileges required.",
        ));
    }
    None
}

/// Which Express router surface a method miss is replayed through: the admin
/// router adds `requireAdmin` after the shared `authenticateToken` gate, the
/// public router does not (enum over bool, SB011).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteSurface {
    Admin,
    Public,
}

/// Node-zero: the method has no route here. Node runs the global
/// normalJson (1 MiB strict → 413 / 500), the auth gate (+ requireAdmin on
/// the admin router), then finalhandler's 404. Hybrid replays to Node.
async fn standalone_miss(st: &AppState, req: Request, surface: RouteSurface) -> Response {
    let pool = match st.db.clone() {
        Some(p) if st.cfg.node_upstream.is_empty() => p,
        _ => return crate::proxy(State(st.clone()), req).await,
    };
    let (parts, bytes, oversize) = read_parts(req, BODY_NORMAL).await;
    if oversize && is_json_ct(&parts.headers) {
        return too_large();
    }
    match parse_body(&parts.headers, &bytes) {
        BodyOutcome::TooLarge => return too_large(),
        BodyOutcome::Invalid => return internal_error(),
        BodyOutcome::Parsed(_) => {}
    }
    let is_get = parts.method == axum::http::Method::GET;
    let token = bearer_token(&parts.headers).map(String::from);
    let user = match authenticate(&pool, token.as_deref(), is_get) {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    if !is_get {
        crate::stats::on_native_write(st, user.id);
    }
    if surface == RouteSurface::Admin {
        if let Some(res) = admin_gate(&user) {
            return res;
        }
    }
    crate::static_assets::express_default_404(&parts.method, parts.uri.path())
}

/// express answers HEAD through router.get; in Node-zero mode nobody else will.
fn get_like(st: &AppState, m: &axum::http::Method) -> bool {
    m == axum::http::Method::GET
        || (m == axum::http::Method::HEAD && st.cfg.node_upstream.is_empty())
}

/// Shared bearer auth for the two GET handlers: authenticate the extracted
/// Bearer token against the read pool as a GET. Auth failures replay Node's
/// exact response verbatim. Takes the token owned (extracted before the
/// await) so the future never borrows the request across an await point —
/// `Request<Body>` is `Send` but not `Sync`, so a borrow there would make
/// the handler future `!Send` and axum would reject it.
#[expect(
    clippy::result_large_err,
    reason = "Err is the route's ready-made HTTP reply"
)]
async fn authorize_get(pool: Arc<DbPool>, token: Option<String>) -> Result<AuthUser, Response> {
    let outcome = authenticate(&pool, token.as_deref(), true);
    match outcome {
        Ok(u) => Ok(u),
        Err(res) => Err(node_exact(res).await),
    }
}

/// The Node-way Bearer token + raw query string for a request the handler
/// has decided to answer in Rust itself (sync extraction: keep the request
/// borrow away from any await point).
fn token_and_query(req: &Request) -> (Option<String>, Option<String>) {
    (
        bearer_token(req.headers()).map(String::from),
        req.uri().query().map(String::from),
    )
}

pub async fn handle_catalog_languages(State(st): State<AppState>, req: Request) -> Response {
    if !st.owns("catalog_art") {
        return crate::proxy(State(st), req).await;
    }
    if !get_like(&st, req.method()) {
        return standalone_miss(&st, req, RouteSurface::Admin).await;
    }
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st.clone()), req).await;
    };
    // No languages table => the route cannot answer like Node; proxy.
    let Some(langs) = load_languages(&st) else {
        return crate::proxy(State(st.clone()), req).await;
    };
    // Node: catalog.listLanguages(String(req.query.game || 'mtg')) — but the
    // whole router sits behind authenticateToken + requireAdmin first.
    let (token, query) = token_and_query(&req);
    let user = match authorize_get(Arc::clone(&pool), token).await {
        Ok(u) => u,
        Err(res) => return res,
    };
    if let Some(res) = admin_gate(&user) {
        return res;
    }
    let game_raw = query_param(query.as_deref(), "game").unwrap_or_default();
    let game = if game_raw.is_empty() {
        "mtg".to_string()
    } else {
        game_raw
    };
    if game != "mtg" {
        return languages_response(Vec::new());
    }
    // Node's MODEL_DIR defaults (CV_MODEL_DIR || <backend>/data/models);
    // Node-zero takes the same default instead of forwarding.
    let model = match model_dir(&st) {
        Some(m) => m,
        None if st.cfg.node_upstream.is_empty() => match crate::cvscan::model_dir_pub() {
            Some(m) => m,
            None => return internal_error(),
        },
        None => return crate::proxy(State(st.clone()), req).await,
    };

    match list_language_rows(&pool, &langs, &model) {
        Ok(list) => languages_response(list),
        Err(e) => {
            tracing::error!(error = %e, "catalog languages listing failed");
            json_error(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "Could not list languages",
            )
        }
    }
}

/// The `{ "languages": [...] }` envelope both the non-mtg short-circuit and
/// the successful listing answer with.
fn languages_response(list: Vec<Value>) -> Response {
    let mut m = Map::new();
    m.insert("languages".into(), Value::Array(list));
    json_response(axum::http::StatusCode::OK, &Value::Object(m))
}

/// catalog.listLanguages rows: the shared `card_cache` aggregate (cached /
/// withArt per language) joined against the language table. English is a row
/// of its own on /catalogs, so it is skipped here.
fn list_language_rows(
    pool: &DbPool,
    langs: &[LangEntry],
    model: &Path,
) -> Result<Vec<Value>, String> {
    let conn = pool.get().map_err(|e| format!("read pool: {e}"))?;
    // catalog.listLanguages / list share this aggregate.
    let mut stmt = conn
        .prepare_cached(
            "SELECT language, COUNT(*) cached, \
             SUM(CASE WHEN image_url IS NOT NULL AND image_url != '' THEN 1 ELSE 0 END) withArt \
             FROM card_cache GROUP BY language",
        )
        .map_err(|e| e.to_string())?;
    let rows: Vec<(Option<String>, i64, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map_err(|e| e.to_string())?
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    // `r.language || 'English'` — NULL and '' are both falsy in JS.
    let have: HashMap<String, (i64, i64)> = rows
        .into_iter()
        .map(|(l, c, a)| {
            let key = match l.as_deref() {
                None | Some("") => "English".to_string(),
                Some(s) => s.to_string(),
            };
            (key, (c, a))
        })
        .collect();

    let mut out = Vec::new();
    for l in langs {
        if l.code == "en" {
            continue; // English is a row of its own on /catalogs
        }
        let name = to_name(langs, Some(&l.code));
        let (cached, with_art) = have.get(&name).copied().unwrap_or((0, 0));
        let built = built_meta_value(&local_meta(model, "mtg", &name));
        let mut o = Map::new();
        o.insert("game".into(), Value::String("mtg".into()));
        o.insert("lang".into(), Value::String(name));
        o.insert("code".into(), Value::String(l.code.clone()));
        o.insert("cached".into(), Value::from(cached));
        o.insert("withArt".into(), Value::from(with_art));
        o.insert("built".into(), built);
        out.push(Value::Object(o));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// GET /api/scan-sets  (routes/collection.js 1b, behind the global /api gate)
// ---------------------------------------------------------------------------

pub async fn handle_scan_sets(State(st): State<AppState>, req: Request) -> Response {
    if !st.owns("catalog_art") {
        return crate::proxy(State(st), req).await;
    }
    if !get_like(&st, req.method()) {
        return standalone_miss(&st, req, RouteSurface::Public).await;
    }
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st.clone()), req).await;
    };
    let Some(langs) = load_languages(&st) else {
        return crate::proxy(State(st.clone()), req).await;
    };
    let Some(model) = model_dir(&st) else {
        return crate::proxy(State(st.clone()), req).await;
    };
    // Global gate only — scan-sets is not admin-only, so the identity is
    // resolved (and rejected on failure) but never inspected beyond that.
    let (token, query) = token_and_query(&req);
    let user = match authorize_get(Arc::clone(&pool), token).await {
        Ok(u) => u,
        Err(res) => return res,
    };
    // The identity is deliberately discarded after the gate passes
    // (explicit drop, not `let _ =`, per H-ERR-3).
    drop(user);
    let lang = to_name(&langs, query_param(query.as_deref(), "lang").as_deref());

    match scan_sets_payload(&langs, &pool, &model, &lang) {
        Ok(v) => json_response(axum::http::StatusCode::OK, &v),
        Err(e) => {
            tracing::error!(error = %e, "scan-sets failed");
            json_error(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "Could not read catalog set counts",
            )
        }
    }
}

/// The scan-sets JSON body: set counts for the requested language, the
/// local/published build flags, and the built-language list.
fn scan_sets_payload(
    langs: &[LangEntry],
    pool: &DbPool,
    model: &Path,
    lang: &str,
) -> Result<Value, String> {
    let embedded = embedded_ids(&local_meta(model, "mtg", lang));
    let sets = set_counts(pool, lang, embedded.as_ref())?;
    let local = embedded.is_some();
    let published = !local && is_built(model, "mtg", lang);

    let mut o = Map::new();
    o.insert("game".into(), Value::String("mtg".into()));
    o.insert("lang".into(), Value::String(lang.to_string()));
    o.insert("sets".into(), Value::Object(sets));
    o.insert("local".into(), Value::Bool(local));
    o.insert("published".into(), Value::Bool(published));
    o.insert("builtLangs".into(), Value::Array(built_langs(langs, model)));
    Ok(Value::Object(o))
}

/// catalog.setCounts — one pass over `card_cache`, counts keyed by the
/// lowercased set code (what the scan filter matches on), insertion
/// order = row order (same unindexed scan Node performs).
fn set_counts(
    pool: &DbPool,
    lang: &str,
    embedded: Option<&HashSet<String>>,
) -> Result<Map<String, Value>, String> {
    let conn = pool.get().map_err(|e| format!("read pool: {e}"))?;
    let mut stmt = conn
        .prepare_cached(
            "SELECT id, LOWER(set_id) sid FROM card_cache \
             WHERE language = ?1 AND set_id IS NOT NULL AND set_id != '' \
               AND image_url IS NOT NULL AND image_url != ''",
        )
        .map_err(|e| e.to_string())?;
    let rows: Vec<(String, String)> = stmt
        .query_map([lang], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|e| e.to_string())?
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    let mut sets: Map<String, Value> = Map::new();
    for (id, sid) in rows {
        let entry = sets.entry(sid).or_insert_with(new_set_entry);
        // errors-maint L1: the entry is either the object we just
        // built or one built the same way earlier, so bind it instead
        // of unwrapping; bump reads defensively (no panic edge).
        if let Some(counts) = entry.as_object_mut() {
            bump_count(counts, "cached");
            if embedded.is_some_and(|ids| ids.contains(&id)) {
                bump_count(counts, "embedded");
            }
        }
    }
    Ok(sets)
}

/// The zeroed `{cached, embedded}` object a set code first opens with.
fn new_set_entry() -> Value {
    let mut m = Map::new();
    m.insert("cached".into(), Value::from(0i64));
    m.insert("embedded".into(), Value::from(0i64));
    Value::Object(m)
}

/// `counts[key] += 1`, reading defensively (missing/non-number counts as 0).
fn bump_count(counts: &mut Map<String, Value>, key: &str) {
    let cur = counts.get(key).and_then(Value::as_i64).unwrap_or(0);
    counts.insert(key.into(), Value::from(cur + 1));
}

/// cvScan.builtLangs — languages with a catalog OF THEIR OWN.
/// English also answers from a published .npz, which is not a local
/// build, so it rides at the front when no English local pair exists.
fn built_langs(langs: &[LangEntry], model: &Path) -> Vec<Value> {
    let names: Vec<String> = langs.iter().map(|l| l.name.clone()).collect();
    let mut built: Vec<Value> = names
        .into_iter()
        .filter(|n| has_local(model, "mtg", n))
        .map(Value::String)
        .collect();
    if !built.iter().any(|v| v.as_str() == Some("English")) && model.join("milo-mtg.npz").exists() {
        built.insert(0, Value::String("English".into()));
    }
    built
}
