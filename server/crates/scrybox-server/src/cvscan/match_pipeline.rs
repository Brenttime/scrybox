//! The `match()` twins from cvScan.js: `scoreCards` and `matchScan` — the
//! set-scoped cosine sweep, candidate dedup/gating, and crop-jpeg assembly.

use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::catalog::{is_built, load_all, load_models, row_sets, touch_scan_use, Catalog};
use super::engine::{
    detect_and_dewarp, run_session, search_top_k, to_tensor, use_client_crop, CatRows, Det,
};
use super::image_twin::{decode_rgb, encode_jpeg, resize_width_allow_up, RawRgb};
use super::{gap_floor, CROP_SIDE, EMBED_SIZE, GAP_K};

// ---------------------------------------------------------------------------
// match() — cvScan.js:355
// ---------------------------------------------------------------------------

/// Pipeline failure. The route maps EVERY variant to the same 500
/// `{error:'Scan match failed'}` (Node's catch-all).
#[derive(Debug)]
pub struct MatchError(pub String);

/// The pieces of `req.body` the route reads, with JS coercion semantics.
pub struct MatchReq {
    pub image: Vec<u8>,
    pub sets: Vec<String>,
    pub lang: String,
    pub cropped: bool,
}

/// Where the card frame scored by the pipeline comes from — Node's plain
/// `cropped` boolean expressed as an enum (enum-over-bool). Node's callers
/// still hand in a `bool`; it converts through [`From<bool>`] at the
/// compatibility boundary and the pipeline itself only branches on this type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CropMode {
    /// Browser already cropped to a card rect (`useClientCrop`): resize-fill to 448.
    ClientCrop,
    /// Full frame: cornelius detection + dewarp (`detectAndDewarp`).
    Detect,
}

impl From<bool> for CropMode {
    fn from(cropped: bool) -> Self {
        if cropped {
            CropMode::ClientCrop
        } else {
            CropMode::Detect
        }
    }
}

/// JS String(x) for set tokens / truthiness gate inside parseSetList.
pub(super) fn parse_set_list(set: Option<&Value>) -> Result<Vec<String>, ()> {
    // (setQuery || '').split(',').map(trim).filter(Boolean) — a non-string,
    // non-nullish set reaches (x).split → TypeError → route 500s (Err).
    let s = match set {
        None | Some(Value::Null | Value::Bool(false)) => String::new(),
        Some(Value::String(s)) => s.clone(),
        // Numbers/objects/arrays: (x || '') keeps the value, .split throws.
        _ => return Err(()),
    };
    Ok(s.split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(String::from)
        .collect())
}

/// JS `String(x)` for card id fields (only used on truthy values, which the
/// Node twin reaches via `truthy(card.get(k))`).
fn js_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => crate::precons::js_string(other),
    }
}

/// Node's `truthy(v)` with the `|| false` default the ranking loop uses.
fn card_truthy(v: Option<&Value>) -> bool {
    crate::collection::truthy(v.unwrap_or(&Value::Null))
}

/// cvScan.scoreCards twin (the image-ranked search leg of searchCards):
/// embed the captured image once, then rankCardsByEmbedding — per card the
/// max dot product over every catalog row whose id (with `_back` stripped)
/// is the card's id / `mtg-`-less id / `scryfall_id` / tcgplayer ids, f32
/// operands accumulated in f64 exactly like the JS loop. Scored cards gain
/// `score` and `__match: {score}` (inserted BEFORE `owned_qty`, which Node
/// attaches only after ranking); the list is then stably sorted by score
/// desc (unscored = -Infinity), ties by `image_url` presence. Any failure
/// returns the cards untouched (Node's catch → `return cards`).
///
/// The `cropped` parameter is a Node-parity compatibility boundary: callers
/// outside this module pass the raw boolean from the request; the pipeline
/// immediately works on [`CropMode`].
pub fn score_cards(
    buf: &[u8],
    game: &str,
    cards: Vec<Value>,
    lang: &str,
    cropped: impl Into<CropMode>,
) -> Vec<Value> {
    score_cards_with(buf, game, cards, lang, cropped.into())
}

fn score_cards_with(
    buf: &[u8],
    game: &str,
    cards: Vec<Value>,
    lang: &str,
    crop: CropMode,
) -> Vec<Value> {
    if cards.len() <= 1 || buf.is_empty() || !is_built(game, lang) {
        return cards;
    }
    let lang_opt = if lang.is_empty() { None } else { Some(lang) };
    let emb = match embed_card_frame(buf, game, lang_opt, crop) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!("cvScan.scoreCards failed: {e}");
            return cards;
        }
    };
    let Ok(cats) = load_all(game, lang_opt) else {
        return cards;
    };
    // idMap per catalog: raw id (\_back stripped) → row indices.
    let maps: Vec<HashMap<String, Vec<usize>>> = cats.iter().map(build_id_map).collect();
    let mut scored: Vec<(Option<f64>, Value)> = Vec::with_capacity(cards.len());
    for card in cards {
        let ids = card_lookup_ids(&card);
        let max = best_dot(&emb, &cats, &maps, &ids);
        scored.push((max, with_score(card, max)));
    }
    sort_scored(scored)
}

/// Embed the scan image once (Node's decode → crop → milo leg). Any failure
/// is the catch-all error that leaves the card list untouched.
fn embed_card_frame(
    buf: &[u8],
    game: &str,
    lang_opt: Option<&str>,
    crop: CropMode,
) -> Result<Vec<f32>, String> {
    touch_scan_use();
    let cats = load_all(game, lang_opt)?;
    if cats.is_empty() {
        return Err("no catalogs".into());
    }
    let models = load_models()?;
    let decoded = decode_rgb(buf)?;
    let det = match crop {
        CropMode::ClientCrop => use_client_crop(&decoded),
        CropMode::Detect => detect_and_dewarp(&models.corn, &decoded)?,
    };
    let mut outs = run_session(
        &models.milo,
        to_tensor(&det.rgb, EMBED_SIZE),
        EMBED_SIZE,
        &["embedding"],
    )?;
    if outs.is_empty() {
        return Err("no embedding".into());
    }
    Ok(outs.remove(0))
}

/// One catalog's idMap: `_back`-stripped raw id → every row index carrying it.
fn build_id_map(c: &Arc<Catalog>) -> HashMap<String, Vec<usize>> {
    let mut m: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, id) in c.ids.iter().enumerate().take(c.n) {
        let raw = id.strip_suffix("_back").unwrap_or(id).to_string();
        m.entry(raw).or_default().push(i);
    }
    m
}

/// The catalog ids one card matches on (its `id`, the `mtg-`-less id, and the
/// external ids), de-duplicated in first-seen order like the Node loop.
fn card_lookup_ids(card: &Value) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut add = |s: String| {
        if !ids.contains(&s) {
            ids.push(s);
        }
    };
    if card_truthy(card.get("id")) {
        // INFALLIBLE: card_truthy(card.get("id")) above implies Some.
        let id = js_str(card.get("id").expect("id present"));
        add(id.clone());
        add(id.strip_prefix("mtg-").unwrap_or(&id).to_string());
    }
    for k in ["scryfall_id", "tcgplayer_id", "tcgplayer_product_id"] {
        if card_truthy(card.get(k)) {
            // INFALLIBLE: card_truthy(card.get(k)) above implies Some.
            add(js_str(card.get(k).expect("key present")));
        }
    }
    ids
}

/// Max dot product of `emb` over every catalog row whose stripped id is in
/// `ids` — the JS ranking loop, f32 operands accumulated in f64.
fn best_dot(
    emb: &[f32],
    cats: &[Arc<Catalog>],
    maps: &[HashMap<String, Vec<usize>>],
    ids: &[String],
) -> Option<f64> {
    let mut max: Option<f64> = None;
    for (c, m) in cats.iter().zip(maps.iter()) {
        for pid in ids {
            let Some(idx) = m.get(pid) else {
                continue;
            };
            for &i in idx {
                let dot = row_dot(emb, &c.cat, i * c.dim, c.dim);
                if max.is_none_or(|cur| dot > cur) {
                    max = Some(dot);
                }
            }
        }
    }
    max
}

/// Dot product of `emb` against one catalog row at `off`, in f64 (JS parity:
/// a truncated query contributes NaN exactly like the Node's undefined reads).
fn row_dot(emb: &[f32], cat: &[f32], off: usize, dim: usize) -> f64 {
    let mut dot = 0f64;
    for d in 0..dim {
        dot += f64::from(emb.get(d).copied().unwrap_or(f32::NAN)) * f64::from(cat[off + d]);
    }
    dot
}

/// Attach `score` + `__match: {score}` before `owned_qty` (Node key order),
/// replacing any pre-existing pair. Unscored / non-object cards pass through.
fn with_score(card: Value, max: Option<f64>) -> Value {
    let Some(sc) = max else {
        return card;
    };
    let Value::Object(obj) = card else {
        return card;
    };
    let mut out = Map::with_capacity(obj.len() + 2);
    let had_owned = obj.contains_key("owned_qty");
    let mut owned: Option<Value> = None;
    for (k, v) in obj {
        if k == "owned_qty" {
            owned = Some(v);
            continue;
        }
        if k == "score" || k == "__match" {
            continue;
        }
        out.insert(k, v);
    }
    let num = serde_json::Number::from_f64(sc).map_or(Value::Null, Value::Number);
    out.insert("score".into(), num.clone());
    let mut mm = Map::new();
    mm.insert("score".into(), num);
    out.insert("__match".into(), Value::Object(mm));
    if had_owned {
        out.insert("owned_qty".into(), owned.unwrap_or(Value::Null));
    }
    Value::Object(out)
}

/// Stable sort by score desc (unscored = -Infinity), ties by `image_url`
/// truthiness — JS Array#sort semantics.
#[expect(
    clippy::float_cmp,
    reason = "exact score equality is the JS comparator's tie test: equal scores must fall through to the image_url tiebreak"
)]
fn sort_scored(mut scored: Vec<(Option<f64>, Value)>) -> Vec<Value> {
    scored.sort_by(|(a, ca), (b, cb)| {
        let a = a.unwrap_or(f64::NEG_INFINITY);
        let b = b.unwrap_or(f64::NEG_INFINITY);
        if a != b {
            return b.partial_cmp(&a).unwrap_or(std::cmp::Ordering::Equal);
        }
        // bool's Ord matches the Node 0/1 image_url weights (false < true).
        card_truthy(cb.get("image_url")).cmp(&card_truthy(ca.get("image_url")))
    });
    scored.into_iter().map(|(_, c)| c).collect()
}

/// Model/catalog contract check for [`match_scan`]: `search_top_k` reads
/// `dim` values out of `emb` and its `.get()` fallback turns a truncated
/// embedding into NaN similarities, which the finite-retain in the sweep
/// loop drops — an ordinary catalog miss masking a broken model/catalog
/// pair. Reject the mismatch up front instead (HTTP 500, like every other
/// broken contract here).
fn check_embedding_dims<'a>(
    emb: &[f32],
    catalogs: impl Iterator<Item = &'a Catalog>,
) -> Result<(), MatchError> {
    for c in catalogs {
        if emb.len() < c.dim {
            return Err(MatchError(format!(
                "milo: embedding has {} values, catalog {} needs {}",
                emb.len(),
                c.lang,
                c.dim
            )));
        }
    }
    Ok(())
}

/// One catalog selected for the sweep, plus its set filter when the request
/// carried set tokens (rowSets column, shared with the scoping pass).
struct ScopedCatalog {
    catalog: Arc<Catalog>,
    set_of: Option<Arc<Vec<Option<String>>>>,
}

/// The set-scoping outcome: catalogs to sweep, the lowercased wanted set
/// tokens, and the scoped row count (None for the unscoped fallback sweep).
struct ScanScope {
    search: Vec<ScopedCatalog>,
    wanted: Vec<String>,
    scoped_rows: Option<usize>,
}

/// One sweep hit: catalog row, similarity, and which selected catalog it
/// came from (the gap is measured inside the producing catalog).
struct Hit {
    row: usize,
    sim: f32,
    catalog: usize,
}

/// Detection + sweep outcome echoed into the reply.
struct ScanOutcome<'a> {
    det: &'a Det,
    winner: Option<(f32, Option<f64>)>,
}

/// Everything one scan-match run reads: the encoded image bytes, the
/// game/catalog selectors, the crop source, and the pool the set scoping
/// joins against. Callers build one and hand it to [`match_scan`].
pub struct ScanJob<'a> {
    pub buf: &'a [u8],
    pub game: &'a str,
    pub top_k: usize,
    pub sets: &'a [String],
    pub lang: Option<&'a str>,
    pub crop: CropMode,
    pub pool: &'a crate::db::DbPool,
}

/// Full pipeline; returns the res.json body (pre-hydration) in Node's key order.
///
/// # Errors
/// `MatchError` where Node's `match()` try/catch would have thrown: an
/// undecodable image, an ONNX run failure (including a model missing a
/// named output), or a broken catalog. Every variant maps to the route's
/// single 500 `{error:'Scan match failed'}`.
pub(super) fn run_scan_job(job: &ScanJob<'_>) -> Result<Value, MatchError> {
    // Activity stamp for the idle-unload janitor (iter-42, see CATALOGS).
    touch_scan_use();
    let cats = load_all(job.game, job.lang).map_err(MatchError)?;
    let scope = select_scoped_catalogs(&cats, job.sets, job.game, job.pool)?;

    let models = load_models().map_err(MatchError)?;
    let decoded = decode_rgb(job.buf).map_err(MatchError)?;
    let det = match job.crop {
        CropMode::ClientCrop => use_client_crop(&decoded),
        CropMode::Detect => detect_and_dewarp(&models.corn, &decoded).map_err(MatchError)?,
    };

    let emb = run_session(
        &models.milo,
        to_tensor(&det.rgb, EMBED_SIZE),
        EMBED_SIZE,
        &["embedding"],
    )
    .map_err(MatchError)?
    // run_session yields one tensor per requested name; pop() keeps a
    // broken model contract an error instead of a panic.
    .pop()
    .ok_or_else(|| MatchError("milo: no embedding output".into()))?;
    check_embedding_dims(&emb, scope.search.iter().map(|s| s.catalog.as_ref()))?;

    let want: HashSet<&str> = scope.wanted.iter().map(String::as_str).collect();
    let (mut hits, winner) = sweep_catalogs(&scope.search, &emb, job.top_k, &want);
    // Stable sort, descending (JS Array#sort is stable).
    hits.sort_by(|a, b| {
        b.sim
            .partial_cmp(&a.sim)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let candidates = assemble_candidates(&hits, &scope.search, job.game, job.top_k);

    let crop_jpeg = crop_data_url(&det)?;
    let outcome = ScanOutcome { det: &det, winner };
    Ok(build_reply(
        job.game, candidates, crop_jpeg, &scope, &outcome,
    ))
}

/// Public scan-match entry point: runs the full pipeline for one [`ScanJob`].
///
/// # Errors
/// [`MatchError`] on an undecodable image, an ONNX run failure or a broken
/// catalog (the route maps every variant to its single 500).
pub fn match_scan(job: &ScanJob<'_>) -> Result<Value, MatchError> {
    run_scan_job(job)
}

/// Set scoping is a per-catalog FILTER (drop catalogs with no rows in scope;
/// all-empty falls back to an unscoped sweep of every catalog).
fn select_scoped_catalogs(
    cats: &[Arc<Catalog>],
    sets: &[String],
    game: &str,
    pool: &crate::db::DbPool,
) -> Result<ScanScope, MatchError> {
    let wanted: Vec<String> = sets
        .iter()
        .map(|x| x.to_lowercase())
        .filter(|x| !x.is_empty())
        .collect();
    if wanted.is_empty() {
        let search = cats
            .iter()
            .map(|c| ScopedCatalog {
                catalog: Arc::clone(c),
                set_of: None,
            })
            .collect();
        return Ok(ScanScope {
            search,
            wanted,
            scoped_rows: None,
        });
    }
    let want: HashSet<&str> = wanted.iter().map(String::as_str).collect();
    let mut search: Vec<ScopedCatalog> = Vec::new();
    let mut scoped_rows = 0usize;
    for c in cats {
        let set_of = row_sets(c, game, pool).map_err(MatchError)?;
        let rows = set_of
            .iter()
            .filter(|v| v.as_deref().is_some_and(|v| want.contains(v)))
            .count();
        if rows == 0 {
            continue;
        }
        search.push(ScopedCatalog {
            catalog: Arc::clone(c),
            set_of: Some(set_of),
        });
        scoped_rows += rows;
    }
    if search.is_empty() {
        // Unscoped fallback sweep of every catalog.
        let all = cats
            .iter()
            .map(|c| ScopedCatalog {
                catalog: Arc::clone(c),
                set_of: None,
            })
            .collect();
        return Ok(ScanScope {
            search: all,
            wanted,
            scoped_rows: None,
        });
    }
    Ok(ScanScope {
        search,
        wanted,
        scoped_rows: Some(scoped_rows),
    })
}

/// Per-catalog top-k sweeps (sims finite-filtered). Returns the merged hits
/// and the winner (highest first-row sim with its producing catalog's gap).
fn sweep_catalogs(
    search: &[ScopedCatalog],
    emb: &[f32],
    top_k: usize,
    want: &HashSet<&str>,
) -> (Vec<Hit>, Option<(f32, Option<f64>)>) {
    let mut hits: Vec<Hit> = Vec::new();
    let mut winner: Option<(f32, Option<f64>)> = None;
    let k = top_k.max(GAP_K);
    for (ci, sc) in search.iter().enumerate() {
        let allow_fn: Option<Box<dyn Fn(usize) -> bool>> = sc.set_of.as_ref().map(|so| {
            let so = Arc::clone(so);
            let want: HashSet<&str> = want.iter().copied().collect();
            // Annotation (not an `as` cast) performs the unsize coercion.
            let f: Box<dyn Fn(usize) -> bool> = Box::new(move |i: usize| -> bool {
                so.get(i)
                    .and_then(|v| v.as_deref())
                    .is_some_and(|v| want.contains(v))
            });
            f
        });
        let mut own = search_top_k(
            emb,
            CatRows {
                cat: &sc.catalog.cat,
                n: sc.catalog.n,
                dim: sc.catalog.dim,
            },
            k,
            allow_fn.as_deref(),
        );
        own.retain(|(_, s)| s.is_finite());
        if own.is_empty() {
            continue;
        }
        let gap = catalog_gap(&own);
        if winner
            .as_ref()
            .is_none_or(|(w, _)| f64::from(own[0].1) > f64::from(*w))
        {
            winner = Some((own[0].1, gap));
        }
        hits.extend(own.into_iter().map(|(row, sim)| Hit {
            row,
            sim,
            catalog: ci,
        }));
    }
    (hits, winner)
}

/// The winner-vs-neighbourhood gap: top sim minus the mean of the next
/// GAP_K-1 finite sims (ranks 2..11), None when fewer than two neighbours.
fn catalog_gap(own: &[(usize, f32)]) -> Option<f64> {
    let tail = &own[1.min(own.len())..own.len().min(GAP_K)];
    if tail.len() < 2 {
        return None;
    }
    let sum: f64 = tail.iter().map(|(_, s)| f64::from(*s)).sum();
    Some(f64::from(own[0].1) - sum / tail.len() as f64)
}

/// Dedupe by the `_back`-stripped id — per LANGUAGE, both faces of a DFC are
/// one printing, the same card in two catalogs is not. First (best) wins.
fn assemble_candidates(
    hits: &[Hit],
    search: &[ScopedCatalog],
    game: &str,
    top_k: usize,
) -> Vec<Map<String, Value>> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut candidates: Vec<Map<String, Value>> = Vec::new();
    for hit in hits {
        let c = &search[hit.catalog].catalog;
        let raw = c.ids.get(hit.row).unwrap_or_default().to_string();
        let id = raw.strip_suffix("_back").unwrap_or(&raw).to_string();
        if !seen.insert(id.clone()) {
            continue;
        }
        let card_id = if c.local {
            id.clone()
        } else {
            format!("{game}-{id}")
        };
        let mut m = Map::new();
        m.insert("cardId".into(), Value::String(card_id));
        m.insert(
            "score".into(),
            serde_json::Number::from_f64(f64::from(hit.sim)).map_or(Value::Null, Value::Number),
        );
        m.insert("catalogLang".into(), Value::String(c.lang.clone()));
        candidates.push(m);
        if candidates.len() >= top_k {
            break;
        }
    }
    candidates
}

/// The 448 dewarp re-encoded as the 220-wide base64 data-url crop Node ships.
fn crop_data_url(det: &Det) -> Result<String, MatchError> {
    let img = RawRgb {
        w: EMBED_SIZE,
        h: EMBED_SIZE,
        px: det.rgb.clone(),
    };
    let small = resize_width_allow_up(&img, CROP_SIDE);
    let jpeg = encode_jpeg(&small).map_err(MatchError)?;
    Ok(format!("data:image/jpeg;base64,{}", base64_encode(&jpeg)))
}

/// The reply body, keys in Node's res.json order.
fn build_reply(
    game: &str,
    candidates: Vec<Map<String, Value>>,
    crop_jpeg: String,
    scope: &ScanScope,
    outcome: &ScanOutcome<'_>,
) -> Value {
    let det = outcome.det;
    let score_of = |m: &Map<String, Value>| m.get("score").and_then(Value::as_f64).unwrap_or(0.0);
    let top = candidates.first();
    // `top` is `candidates.first()`, so it is Some whenever the list is
    // non-empty; the match reproduces the original branches exactly.
    let margin: f64 = match (top, candidates.get(1)) {
        (Some(t), Some(second)) => score_of(t) - score_of(second),
        (Some(t), None) => score_of(t),
        (None, _) => 0.0,
    };
    let gap = outcome.winner.and_then(|(_, g)| g);
    let not_in_catalog = top.is_none() || gap.is_some_and(|g| g < gap_floor());

    let mut out = Map::new();
    out.insert("game".into(), Value::String(game.into()));
    out.insert("verified".into(), Value::Bool(false));
    out.insert(
        "candidates".into(),
        Value::Array(candidates.into_iter().map(Value::Object).collect()),
    );
    out.insert("crop".into(), Value::String(crop_jpeg));
    if let Some(rows) = scope.scoped_rows {
        out.insert("scoped".into(), Value::String(scope.wanted.join(",")));
        out.insert("scopedRows".into(), Value::from(rows as u64));
    }
    out.insert("lang".into(), Value::String("en".into()));
    out.insert(
        "catalogs".into(),
        Value::Array(
            scope
                .search
                .iter()
                .map(|s| Value::String(s.catalog.lang.clone()))
                .collect(),
        ),
    );
    out.insert("detected".into(), Value::Bool(det.detected));
    out.insert(
        "sharpness".into(),
        serde_json::Number::from_f64(f64::from(det.sharpness)).map_or(Value::Null, Value::Number),
    );
    out.insert(
        "margin".into(),
        serde_json::Number::from_f64(margin).map_or(Value::from(0.0), Value::Number),
    );
    out.insert(
        "gap".into(),
        gap.and_then(serde_json::Number::from_f64)
            .map_or(Value::Null, Value::Number),
    );
    out.insert("notInCatalog".into(), Value::Bool(not_in_catalog));
    out.insert("engine".into(), Value::String("collectorvision".into()));
    Value::Object(out)
}

fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::super::catalog::{CatBuf, IdStore};
    use super::super::TOP_K;
    use super::*;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    #[test]
    fn check_embedding_dims_rejects_truncated_embedding() {
        let catalog = |dim: usize| {
            Arc::new(Catalog {
                lang: "English".into(),
                local: false,
                n: 1,
                dim,
                cat: CatBuf::Owned(vec![0.0; dim]),
                ids: IdStore::from_vec(&["id-0".to_string()]),
                set_of: Mutex::new(None),
            })
        };
        let check = |emb: &[f32], cats: &[Arc<Catalog>]| {
            check_embedding_dims(emb, cats.iter().map(Arc::as_ref))
        };
        let full = vec![0.0f32; 4];
        assert!(check(&full, &[catalog(4)]).is_ok(), "exact fit must pass");
        assert!(
            check(&full, &[catalog(2), catalog(4)]).is_ok(),
            "longer-than-dim emb is fine for every catalog"
        );
        // Truncated embedding => MatchError naming both lengths (HTTP 500,
        // not the ordinary catalog miss the NaN-similarity retain produced).
        let err = check(&[0.0f32; 3], &[catalog(4)]).unwrap_err();
        assert!(
            err.0.contains('3') && err.0.contains('4'),
            "message names lengths: {}",
            err.0
        );
        // The offender may be any selected catalog, not just the first.
        assert!(check(&[0.0f32; 3], &[catalog(2), catalog(4)]).is_err());
    }

    #[test]
    fn parse_set_list_js_coercion() {
        assert_eq!(parse_set_list(None).unwrap(), Vec::<String>::new());
        assert_eq!(
            parse_set_list(Some(&serde_json::json!(" who , zho,,"))).unwrap(),
            vec!["who".to_string(), "zho".to_string()]
        );
        // (5||'').split throws upstream; the route answers 500.
        assert!(parse_set_list(Some(&serde_json::json!(5))).is_err());
        assert!(parse_set_list(Some(&serde_json::json!(["who"]))).is_err());
        assert_eq!(
            parse_set_list(Some(&Value::Null)).unwrap(),
            Vec::<String>::new()
        );
    }

    // -----------------------------------------------------------------------
    // Recognition parity vs Node ground truth (unit-6b readiness criterion:
    // "at least as good as Node" on the eval corpus). node-truth.json is the
    // frozen :3312 capture of POST /api/scan-match over the lane eval corpus
    // (the lane data dir ../../data/scan-eval-corpus, CORPUS_DIR overrides;
    // regenerable with mkcorpus.py + mkvariants.py + node-scan-match.mjs,
    // which write that same dir — the old bench/scan-eval/corpus copy was
    // retired in iter-58). Requires the lane
    // artifacts (ORT dylib + models) — skipped, never failed, when absent.
    // -----------------------------------------------------------------------

    const ABS_SCORE: f64 = 5e-4;
    const ABS_SHARP: f64 = 5e-3;

    // brain-SKIP guard (lane-B iter-27): remote-cargo mirrors the worktree to
    // brain.local and runs cargo there after `touch ~/<mirror>/server/.rc-stamp`
    // (tools/remote-cargo/cargo:21). brain has no ORT dylib / models / corpus /
    // lane DB, so this test used to self-SKIP and the remote run still printed
    // `ok` — misleading recognition-parity evidence. Under a detected remote
    // run a SKIP is now a FAILURE unless SCRYBOX_ALLOW_EVAL_SKIP=1 is set
    // explicitly (e.g. for the pre-commit full-workspace run on brain).
    // Recognition-parity evidence must come from a LOCAL cargo run
    // (SCRYBOX_LOCAL_CARGO=1), where a missing-artifact SKIP stays soft.
    fn eval_skip(what: &str) {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let remote = manifest
            .ancestors()
            .any(|a| a.file_name() == Some(std::ffi::OsStr::new("rustbuild")))
            || manifest.join("../..").join(".rc-stamp").exists();
        let opt_out = std::env::var("SCRYBOX_ALLOW_EVAL_SKIP").is_ok_and(|v| v == "1");
        assert!(
            !remote || opt_out,
            "node_truth_parity_on_eval_corpus SKIPPED under remote-cargo ({what}) — \
             recognition-parity evidence must come from a local run \
             (SCRYBOX_LOCAL_CARGO=1). Set SCRYBOX_ALLOW_EVAL_SKIP=1 for a \
             deliberate remote run that does not need this evidence."
        );
        eprintln!("SKIP node_truth_parity_on_eval_corpus: {what}");
    }

    fn lane_artifacts() -> Option<(PathBuf, PathBuf, PathBuf)> {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
        // ORT_DYLIB_PATH is the only source: the old dev fallback into the
        // retired Node backend's onnxruntime-node node_modules is gone.
        let dylib = std::env::var_os("ORT_DYLIB_PATH")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)?;
        let models = std::env::var_os("CV_MODEL_DIR")
            .filter(|s| !s.is_empty())
            .map_or_else(|| root.join("data/models"), PathBuf::from);
        let corpus = std::env::var_os("CORPUS_DIR")
            .filter(|s| !s.is_empty())
            .map_or_else(|| root.join("data/scan-eval-corpus"), PathBuf::from);
        if dylib.exists()
            && models.join("cornelius.onnx").exists()
            && models.join("milo.onnx").exists()
            && models.join("milo-mtg.npz").exists()
            && corpus.exists()
        {
            Some((dylib, models, corpus))
        } else {
            None
        }
    }

    /// Point the ORT / model / jpeg-shim env at the detected lane artifacts.
    fn configure_lane_env(dylib: &Path, models: &Path) {
        if std::env::var("ORT_DYLIB_PATH")
            .unwrap_or_default()
            .is_empty()
        {
            // SAFETY: test-only environment mutation, done before this test
            // starts any worker; no other test in this binary reads these
            // variables concurrently.
            unsafe { std::env::set_var("ORT_DYLIB_PATH", dylib) };
        }
        if std::env::var("CV_MODEL_DIR").unwrap_or_default().is_empty() {
            // SAFETY: same single-test setup window as ORT_DYLIB_PATH above.
            unsafe { std::env::set_var("CV_MODEL_DIR", models) };
        }
        if std::env::var("SCRYBOX_JPEG_LIB")
            .unwrap_or_default()
            .is_empty()
        {
            let shim = models.parent().map(|p| p.join("lib/libscryjpeg.so"));
            if shim.as_ref().is_some_and(|p| p.exists()) {
                // INFALLIBLE: the is_some_and guard above guarantees Some.
                // SAFETY: same single-test setup window as above.
                unsafe { std::env::set_var("SCRYBOX_JPEG_LIB", shim.expect("shim checked above")) };
            }
        }
    }

    /// Open the scratch COPY of the lane DB the truth capture ran against
    /// (agents must never open the live lane DB directly); None when absent.
    fn eval_pool() -> Option<crate::db::DbPool> {
        let lane_db = std::env::var_os("SCRYBOX_EVAL_DB")
            .filter(|s| !s.is_empty())
            .map_or_else(
                || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../../data/bindarr.db"),
                PathBuf::from,
            );
        if !lane_db.exists() {
            return None;
        }
        Some(crate::db::DbPool::open(lane_db, 2).unwrap())
    }

    #[test]
    fn node_truth_parity_on_eval_corpus() {
        let Some((dylib, models, corpus)) = lane_artifacts() else {
            eval_skip("lane artifacts absent");
            return;
        };
        configure_lane_env(&dylib, &models);
        let truth: Value =
            serde_json::from_str(include_str!("../../../../bench/scan-eval/node-truth.json"))
                .expect("node-truth.json");
        // rowSets() reads card_cache (set_id per catalog row), so the truth
        // capture's candidate set is DB-dependent: run against the same lane
        // DB node-truth.json was captured from, not an empty temp file.
        let Some(pool) = eval_pool() else {
            eval_skip("lane DB absent");
            return;
        };

        let cases = truth.as_object().unwrap();
        assert!(!cases.is_empty());
        for (file, exp) in cases {
            check_parity_case(file, exp, &corpus, &pool);
        }
    }

    /// One corpus image against its frozen Node reply: key order, strict
    /// flags/ids, tolerant numbers (≤1 decoder LSB on Float32 sims).
    fn check_parity_case(file: &str, exp: &Value, corpus: &Path, pool: &crate::db::DbPool) {
        let ej = &exp["json"];
        let bytes = std::fs::read(corpus.join(file)).expect("corpus image");
        // CropMode::Detect mirrors the route: Node's route always hands
        // cvScan languages.toName(undefined) = 'English', never undefined
        // (undefined would sweep every built language's catalog), and the
        // parity corpus ships full frames.
        let job = ScanJob {
            buf: &bytes,
            game: "mtg",
            top_k: TOP_K,
            sets: &[],
            lang: Some("English"),
            crop: CropMode::Detect,
            pool,
        };
        let out = run_scan_job(&job).unwrap_or_else(|e| panic!("{file}: match_scan: {}", e.0));
        let o = out.as_object().unwrap();
        if std::env::var("SCAN_DEBUG").is_ok() {
            dump_scan_debug(file, o, ej);
        }
        assert_parity_shape(file, o, ej);
        assert_parity_numbers(file, o, ej);
    }

    /// `SCAN_DEBUG`: write the Rust crop and print both replies' margins,
    /// gaps and candidates.
    fn dump_scan_debug(file: &str, o: &Map<String, Value>, ej: &Value) {
        let crop_dbg = o["crop"].as_str().unwrap();
        let cb_dbg = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            &crop_dbg["data:image/jpeg;base64,".len()..],
        )
        .unwrap();
        std::fs::write(format!("/tmp/rust-crop-{file}.jpg"), &cb_dbg).unwrap();
        eprintln!(
            "{file} RUST margin={:?} gap={:?} cands={:?}",
            o["margin"],
            o["gap"],
            o["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| (
                    c["cardId"].as_str().unwrap().to_string(),
                    c["score"].as_f64().unwrap()
                ))
                .collect::<Vec<_>>()
        );
        eprintln!(
            "{file} NODE margin={:?} gap={:?} cands={:?}",
            ej["margin"],
            ej["gap"],
            ej["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| (
                    c["cardId"].as_str().unwrap().to_string(),
                    c["score"].as_f64().unwrap()
                ))
                .collect::<Vec<_>>()
        );
    }

    /// Key order, strict flags, catalogs and a valid jpeg crop.
    fn assert_parity_shape(file: &str, o: &Map<String, Value>, ej: &Value) {
        // Key order shipped to the client, exactly as Node's res.json.
        let ka: Vec<&str> = o.keys().map(String::as_str).collect();
        let kb: Vec<&str> = ej.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(ka, kb, "{file}: key order");
        for k in [
            "game",
            "verified",
            "lang",
            "engine",
            "detected",
            "notInCatalog",
        ] {
            assert_eq!(o[k], ej[k], "{file}: {k}");
        }
        assert_eq!(
            o["catalogs"]
                .as_array()
                .unwrap()
                .iter()
                .map(Value::as_str)
                .collect::<Vec<_>>(),
            ej["catalogs"]
                .as_array()
                .unwrap()
                .iter()
                .map(Value::as_str)
                .collect::<Vec<_>>(),
            "{file}: catalogs"
        );
        // crop: valid jpeg data-url (encoder bytes diverge by design).
        let crop = o["crop"].as_str().unwrap();
        assert!(
            crop.starts_with("data:image/jpeg;base64,"),
            "{file}: crop prefix"
        );
        let cb = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            &crop["data:image/jpeg;base64,".len()..],
        )
        .unwrap();
        assert_eq!((&cb[0], &cb[1]), (&0xFFu8, &0xD8u8), "{file}: crop SOI");
    }

    /// Numbers: Float32 sims tolerate ≤1 decoder LSB; gates must agree.
    fn near(file: &str, a: f64, b: f64, eps: f64, what: &str) {
        assert!(
            (a - b).abs() <= eps,
            "{file}: {what} {a} vs {b} (d={})",
            a - b
        );
    }

    /// Sharpness, margin, gap and the pre-hydration candidates.
    fn assert_parity_numbers(file: &str, o: &Map<String, Value>, ej: &Value) {
        let near = |a: f64, b: f64, eps: f64, what: &str| near(file, a, b, eps, what);
        near(
            o["sharpness"].as_f64().unwrap(),
            ej["sharpness"].as_f64().unwrap(),
            ABS_SHARP,
            "sharpness",
        );
        near(
            o["margin"].as_f64().unwrap(),
            ej["margin"].as_f64().unwrap(),
            ABS_SCORE,
            "margin",
        );
        match (o["gap"].as_f64(), ej["gap"].as_f64()) {
            (None, None) => {}
            (Some(a), Some(b)) => near(a, b, ABS_SCORE, "gap"),
            (a, b) => panic!("{file}: gap null mismatch {a:?} vs {b:?}"),
        }
        let ca = o["candidates"].as_array().unwrap();
        let cb_ = ej["candidates"].as_array().unwrap();
        // match_scan ships PRE-hydration candidates (3 keys); the route
        // adds {name,set,number,card} from card_cache.
        assert_eq!(ca.len(), cb_.len().min(TOP_K), "{file}: cand count");
        for (i, got) in ca.iter().enumerate() {
            let g = got.as_object().unwrap();
            let t = &cb_[i];
            assert_eq!(g["cardId"], t["cardId"], "{file}: cand[{i}].cardId");
            assert_eq!(
                g["catalogLang"], t["catalogLang"],
                "{file}: cand[{i}].catalogLang"
            );
            near(
                g["score"].as_f64().unwrap(),
                t["score"].as_f64().unwrap(),
                ABS_SCORE,
                &format!("cand[{i}].score"),
            );
        }
    }
}
