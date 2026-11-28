//! The `match()` twins from cvScan.js: `scoreCards` and `matchScan` — the
//! set-scoped cosine sweep, candidate dedup/gating, and crop-jpeg assembly.

use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use super::catalog::{CatBuf, Catalog, IdStore, is_built, load_all, load_models, row_sets, touch_scan_use};
use super::engine::{detect_and_dewarp, run_session, search_top_k, to_tensor, use_client_crop, Det};
use super::image_twin::{RawRgb, decode_rgb, encode_jpeg, resize_width_allow_up};
use super::{CROP_SIDE, EMBED_SIZE, GAP_K, MAX_SIDE, TOP_K, gap_floor};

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

/// JS String(x) for set tokens / truthiness gate inside parseSetList.
pub(super) fn parse_set_list(set: Option<&Value>) -> Result<Vec<String>, ()> {
    // (setQuery || '').split(',').map(trim).filter(Boolean) — a non-string,
    // non-nullish set reaches (x).split → TypeError → route 500s (Err).
    let s = match set {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::String(s)) => s.clone(),
        // Numbers/objects/arrays: (x || '') keeps the value, .split throws.
        _ => return Err(()),
    };
    Ok(s.split(',').map(|t| t.trim()).filter(|t| !t.is_empty()).map(String::from).collect())
}

/// cvScan.scoreCards twin (the image-ranked search leg of searchCards):
/// embed the captured image once, then rankCardsByEmbedding — per card the
/// max dot product over every catalog row whose id (with `_back` stripped)
/// is the card's id / `mtg-`-less id / scryfall_id / tcgplayer ids, f32
/// operands accumulated in f64 exactly like the JS loop. Scored cards gain
/// `score` and `__match: {score}` (inserted BEFORE `owned_qty`, which Node
/// attaches only after ranking); the list is then stably sorted by score
/// desc (unscored = -Infinity), ties by image_url presence. Any failure
/// returns the cards untouched (Node's catch → `return cards`).
pub fn score_cards(buf: &[u8], game: &str, cards: Vec<Value>, lang: &str, cropped: bool) -> Vec<Value> {
    if cards.len() <= 1 || buf.is_empty() || !is_built(game, lang) {
        return cards;
    }
    let lang_opt = if lang.is_empty() { None } else { Some(lang) };
    let run = || -> Result<Vec<f32>, String> {
        touch_scan_use();
        let cats = load_all(game, lang_opt)?;
        if cats.is_empty() {
            return Err("no catalogs".into());
        }
        let models = load_models()?;
        let decoded = decode_rgb(buf)?;
        let det = if cropped { use_client_crop(&decoded) } else { detect_and_dewarp(&models.corn, &decoded)? };
        let mut outs = run_session(&models.milo, to_tensor(&det.rgb, EMBED_SIZE), EMBED_SIZE, &["embedding"])?;
        if outs.is_empty() {
            return Err("no embedding".into());
        }
        Ok(outs.remove(0))
    };
    let emb = match run() {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!("cvScan.scoreCards failed: {e}");
            return cards;
        }
    };
    let cats = match load_all(game, lang_opt) {
        Ok(c) => c,
        Err(_) => return cards,
    };
    // idMap per catalog: raw id (\_back stripped) → row indices.
    let maps: Vec<HashMap<String, Vec<usize>>> = cats
        .iter()
        .map(|c| {
            let mut m: HashMap<String, Vec<usize>> = HashMap::new();
            for (i, id) in c.ids.iter().enumerate().take(c.n) {
                let raw = id.strip_suffix("_back").unwrap_or(id).to_string();
                m.entry(raw).or_default().push(i);
            }
            m
        })
        .collect();
    let js_str = |v: &Value| -> String {
        match v {
            Value::String(s) => s.clone(),
            other => crate::precons::js_string(other),
        }
    };
    let truthy = |v: Option<&Value>| crate::collection::truthy(v.unwrap_or(&Value::Null));
    let mut scored: Vec<(Option<f64>, Value)> = Vec::with_capacity(cards.len());
    for card in cards {
        let mut ids: Vec<String> = Vec::new();
        let mut add = |s: String| {
            if !ids.contains(&s) {
                ids.push(s);
            }
        };
        if truthy(card.get("id")) {
            // INFALLIBLE: truthy(card.get("id")) above implies Some.
            let id = js_str(card.get("id").expect("id present"));
            add(id.clone());
            add(id.strip_prefix("mtg-").unwrap_or(&id).to_string());
        }
        for k in ["scryfall_id", "tcgplayer_id", "tcgplayer_product_id"] {
            if truthy(card.get(k)) {
                // INFALLIBLE: truthy(card.get(k)) above implies Some.
                add(js_str(card.get(k).expect("key present")));
            }
        }
        let mut max: Option<f64> = None;
        for (c, m) in cats.iter().zip(maps.iter()) {
            for pid in &ids {
                if let Some(idx) = m.get(pid) {
                    for &i in idx {
                        let off = i * c.dim;
                        let mut dot = 0f64;
                        for d in 0..c.dim {
                            dot += (emb.get(d).copied().unwrap_or(f32::NAN) as f64) * (c.cat[off + d] as f64);
                        }
                        if max.map_or(true, |m| dot > m) {
                            max = Some(dot);
                        }
                    }
                }
            }
        }
        let card = match (max, card) {
            (Some(sc), Value::Object(obj)) => {
                let mut out = serde_json::Map::with_capacity(obj.len() + 2);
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
                let num = serde_json::Number::from_f64(sc).map(Value::Number).unwrap_or(Value::Null);
                out.insert("score".into(), num.clone());
                let mut mm = serde_json::Map::new();
                mm.insert("score".into(), num);
                out.insert("__match".into(), Value::Object(mm));
                if had_owned {
                    out.insert("owned_qty".into(), owned.unwrap_or(Value::Null));
                }
                Value::Object(out)
            }
            (_, c) => c,
        };
        scored.push((max, card));
    }
    scored.sort_by(|(a, ca), (b, cb)| {
        let a = a.unwrap_or(f64::NEG_INFINITY);
        let b = b.unwrap_or(f64::NEG_INFINITY);
        if a != b {
            return b.partial_cmp(&a).unwrap_or(std::cmp::Ordering::Equal);
        }
        let img = |c: &Value| if truthy(c.get("image_url")) { 1 } else { 0 };
        img(cb).cmp(&img(ca))
    });
    scored.into_iter().map(|(_, c)| c).collect()
}

/// Model/catalog contract check for [`match_scan`]: `search_top_k` reads
/// `dim` values out of `emb` and its `.get()` fallback turns a truncated
/// embedding into NaN similarities, which the finite-retain in the sweep
/// loop drops — an ordinary catalog miss masking a broken model/catalog
/// pair. Reject the mismatch up front instead (HTTP 500, like every other
/// broken contract here).
fn check_embedding_dims<'a>(emb: &[f32], catalogs: impl Iterator<Item = &'a Catalog>) -> Result<(), MatchError> {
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

/// Full pipeline; returns the res.json body (pre-hydration) in Node's key order.
///
/// # Errors
/// `MatchError` where Node's `match()` try/catch would have thrown: an
/// undecodable image, an ONNX run failure (including a model missing a
/// named output), or a broken catalog. Every variant maps to the route's
/// single 500 `{error:'Scan match failed'}`.
pub fn match_scan(
    buf: &[u8],
    game: &str,
    top_k: usize,
    sets: &[String],
    lang: Option<&str>,
    cropped: bool,
    pool: &crate::db::DbPool,
) -> Result<Value, MatchError> {
    // Activity stamp for the idle-unload janitor (iter-42, see CATALOGS).
    touch_scan_use();
    let cats = load_all(game, lang).map_err(MatchError)?;

    // Set scoping is a per-catalog FILTER (drop catalogs with no rows in scope;
    // all-empty falls back to an unscoped sweep of every catalog).
    let wanted: Vec<String> = sets.iter().map(|x| x.to_lowercase()).filter(|x| !x.is_empty()).collect();
    let want: std::collections::HashSet<&str> = wanted.iter().map(String::as_str).collect();
    let mut search: Vec<(Arc<Catalog>, Option<Arc<Vec<Option<String>>>>)> = Vec::new();
    let mut scoped: Option<(usize, usize)> = None;
    if wanted.is_empty() {
        search = cats.iter().map(|c| (c.clone(), None)).collect();
    } else {
        for c in &cats {
            let set_of = row_sets(c, game, pool).map_err(MatchError)?;
            let rows = set_of.iter().filter(|v| v.as_deref().is_some_and(|v| want.contains(v))).count();
            if rows == 0 {
                continue;
            }
            search.push((c.clone(), Some(set_of)));
            let prev = scoped.map(|(_, r)| r).unwrap_or(0);
            scoped = Some((0, prev + rows));
        }
        if search.is_empty() {
            search = cats.iter().map(|c| (c.clone(), None)).collect();
        }
    }

    let models = load_models().map_err(MatchError)?;
    let decoded = decode_rgb(buf).map_err(MatchError)?;
    let det = if cropped {
        use_client_crop(&decoded)
    } else {
        detect_and_dewarp(&models.corn, &decoded).map_err(MatchError)?
    };

    let emb = run_session(&models.milo, to_tensor(&det.rgb, EMBED_SIZE), EMBED_SIZE, &["embedding"])
        .map_err(MatchError)?
        // run_session yields one tensor per requested name; pop() keeps a
        // broken model contract an error instead of a panic.
        .pop()
        .ok_or_else(|| MatchError("milo: no embedding output".into()))?;
    check_embedding_dims(&emb, search.iter().map(|(c, _)| c.as_ref()))?;

    // Per-catalog sweeps; gap is measured INSIDE the producing catalog.
    let mut hits: Vec<(usize, f32, usize)> = Vec::new(); // (row, sim, catalog idx)
    let mut winner: Option<(f32, Option<f64>)> = None;
    for (ci, (c, allow)) in search.iter().enumerate() {
        let allow_fn: Option<Box<dyn Fn(usize) -> bool>> = allow.as_ref().map(|so| {
            let so = so.clone();
            let want = want.clone();
            Box::new(move |i: usize| -> bool {
                so.get(i).and_then(|v| v.as_deref()).is_some_and(|v| want.contains(v))
            }) as Box<dyn Fn(usize) -> bool>
        });
        let k = top_k.max(GAP_K);
        let mut own = search_top_k(&emb, &c.cat, c.n, c.dim, k, allow_fn.as_deref());
        own.retain(|(_, s)| s.is_finite());
        if own.is_empty() {
            continue;
        }
        let tail = &own[1.min(own.len())..own.len().min(GAP_K)];
        let gap = if tail.len() >= 2 {
            let sum: f64 = tail.iter().map(|(_, s)| *s as f64).sum();
            Some(own[0].1 as f64 - sum / tail.len() as f64)
        } else {
            None
        };
        if winner.as_ref().is_none_or(|(w, _)| (own[0].1 as f64) > *w as f64) {
            winner = Some((own[0].1, gap));
        }
        for (i, sim) in own {
            hits.push((i, sim, ci));
        }
    }
    // Stable sort, descending (JS Array#sort is stable).
    hits.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

    // Dedupe by the `_back`-stripped id — per LANGUAGE, both faces of a DFC are
    // one printing, the same card in two catalogs is not.
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut candidates: Vec<Map<String, Value>> = Vec::new();
    for (i, sim, ci) in &hits {
        let c = &search[*ci].0;
        let raw = c.ids.get(*i).unwrap_or_default().to_string();
        let id = raw.strip_suffix("_back").unwrap_or(&raw).to_string();
        if !seen.insert(id.clone()) {
            continue;
        }
        let card_id = if c.local { id.clone() } else { format!("{game}-{id}") };
        let mut m = Map::new();
        m.insert("cardId".into(), Value::String(card_id));
        m.insert("score".into(), serde_json::Number::from_f64(*sim as f64).map(Value::Number).unwrap_or(Value::Null));
        m.insert("catalogLang".into(), Value::String(c.lang.clone()));
        candidates.push(m);
        if candidates.len() >= top_k {
            break;
        }
    }

    let crop_jpeg = {
        let img = RawRgb { w: EMBED_SIZE, h: EMBED_SIZE, px: det.rgb.clone() };
        let small = resize_width_allow_up(&img, CROP_SIDE);
        base64_encode(&encode_jpeg(&small).map_err(MatchError)?)
    };

    let mut out = Map::new();
    out.insert("game".into(), Value::String(game.into()));
    out.insert("verified".into(), Value::Bool(false));
    out.insert("candidates".into(), Value::Array(candidates.iter().cloned().map(Value::Object).collect()));
    out.insert("crop".into(), Value::String(format!("data:image/jpeg;base64,{crop_jpeg}")));
    if let Some((_, rows)) = scoped {
        out.insert("scoped".into(), Value::String(wanted.join(",")));
        out.insert("scopedRows".into(), Value::from(rows as u64));
    }
    out.insert("lang".into(), Value::String("en".into()));
    out.insert("catalogs".into(), Value::Array(search.iter().map(|(c, _)| Value::String(c.lang.clone())).collect()));
    out.insert("detected".into(), Value::Bool(det.detected));
    out.insert("sharpness".into(), serde_json::Number::from_f64(det.sharpness as f64).map(Value::Number).unwrap_or(Value::Null));
    let score_of = |m: &Map<String, Value>| m.get("score").and_then(Value::as_f64).unwrap_or(0.0);
    let top = candidates.first();
    // `top` is `candidates.first()`, so it is Some whenever the list is
    // non-empty; the match reproduces the original branches exactly.
    let margin: f64 = match (top, candidates.get(1)) {
        (Some(t), Some(second)) => score_of(t) - score_of(second),
        (Some(t), None) => score_of(t),
        (None, _) => 0.0,
    };
    out.insert("margin".into(), serde_json::Number::from_f64(margin).map(Value::Number).unwrap_or(Value::from(0.0)));
    let gap = winner.map(|(_, g)| g).unwrap_or(None);
    out.insert("gap".into(), gap.and_then(serde_json::Number::from_f64).map(Value::Number).unwrap_or(Value::Null));
    let not_in_catalog = top.is_none() || gap.is_some_and(|g| g < gap_floor());
    out.insert("notInCatalog".into(), Value::Bool(not_in_catalog));
    out.insert("engine".into(), Value::String("collectorvision".into()));
    Ok(Value::Object(out))
}

fn base64_encode(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn check_embedding_dims_rejects_truncated_embedding() {
        let catalog = |dim: usize| Arc::new(Catalog {
            lang: "English".into(),
            local: false,
            n: 1,
            dim,
            cat: CatBuf::Owned(vec![0.0; dim]),
            ids: IdStore::from_vec(&["id-0".to_string()]),
            set_of: Mutex::new(None),
        });
        let check = |emb: &[f32], cats: &[Arc<Catalog>]| check_embedding_dims(emb, cats.iter().map(Arc::as_ref));
        let full = vec![0.0f32; 4];
        assert!(check(&full, &[catalog(4)]).is_ok(), "exact fit must pass");
        assert!(check(&full, &[catalog(2), catalog(4)]).is_ok(), "longer-than-dim emb is fine for every catalog");
        // Truncated embedding => MatchError naming both lengths (HTTP 500,
        // not the ordinary catalog miss the NaN-similarity retain produced).
        let err = check(&[0.0f32; 3], &[catalog(4)]).unwrap_err();
        assert!(err.0.contains("3") && err.0.contains("4"), "message names lengths: {}", err.0);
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
        assert_eq!(parse_set_list(Some(&Value::Null)).unwrap(), Vec::<String>::new());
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
        let remote = manifest.ancestors().any(|a| a.file_name() == Some(std::ffi::OsStr::new("rustbuild")))
            || manifest.join("../..").join(".rc-stamp").exists();
        let opt_out = std::env::var("SCRYBOX_ALLOW_EVAL_SKIP").map(|v| v == "1").unwrap_or(false);
        if remote && !opt_out {
            panic!(
                "node_truth_parity_on_eval_corpus SKIPPED under remote-cargo ({what}) — \
                 recognition-parity evidence must come from a local run \
                 (SCRYBOX_LOCAL_CARGO=1). Set SCRYBOX_ALLOW_EVAL_SKIP=1 for a \
                 deliberate remote run that does not need this evidence."
            );
        }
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
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("data/models"));
        let corpus = std::env::var_os("CORPUS_DIR")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("data/scan-eval-corpus"));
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

    #[test]
    fn node_truth_parity_on_eval_corpus() {
        let Some((dylib, models, corpus)) = lane_artifacts() else {
            eval_skip("lane artifacts absent");
            return;
        };
        if std::env::var("ORT_DYLIB_PATH").unwrap_or_default().is_empty() {
            unsafe { std::env::set_var("ORT_DYLIB_PATH", &dylib) };
        }
        if std::env::var("CV_MODEL_DIR").unwrap_or_default().is_empty() {
            unsafe { std::env::set_var("CV_MODEL_DIR", &models) };
        }
        if std::env::var("SCRYBOX_JPEG_LIB").unwrap_or_default().is_empty() {
            let shim = models.parent().map(|p| p.join("lib/libscryjpeg.so"));
            if shim.as_ref().is_some_and(|p| p.exists()) {
                unsafe { std::env::set_var("SCRYBOX_JPEG_LIB", shim.unwrap()) };
            }
        }
        let truth: Value =
            serde_json::from_str(include_str!("../../../../bench/scan-eval/node-truth.json"))
                .expect("node-truth.json");
        // rowSets() reads card_cache (set_id per catalog row), so the truth
        // capture's candidate set is DB-dependent: run against the same lane
        // DB node-truth.json was captured from, not an empty temp file.
        // SCRYBOX_EVAL_DB points the test at a scratch COPY of the lane DB
        // (agents must never open the live lane DB directly).
        let lane_db = std::env::var_os("SCRYBOX_EVAL_DB")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../../../data/bindarr.db"));
        if !lane_db.exists() {
            eval_skip("lane DB absent");
            return;
        }
        let pool = crate::db::DbPool::open(lane_db, 2).unwrap();

        let cases = truth.as_object().unwrap();
        assert!(!cases.is_empty());
        for (file, exp) in cases {
            let ej = &exp["json"];
            let bytes = std::fs::read(corpus.join(file)).expect("corpus image");
            // Some("English") mirrors the route: Node's route always hands
            // cvScan languages.toName(undefined) = 'English', never undefined
            // (undefined would sweep every built language's catalog).
            let out = match_scan(&bytes, "mtg", TOP_K, &[], Some("English"), false, &pool)
                .unwrap_or_else(|e| panic!("{file}: match_scan: {}", e.0));
            let o = out.as_object().unwrap();
            if std::env::var("SCAN_DEBUG").is_ok() {
                let crop_dbg = o["crop"].as_str().unwrap();
                let cb_dbg = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &crop_dbg["data:image/jpeg;base64,".len()..]).unwrap();
                std::fs::write(format!("/tmp/rust-crop-{file}.jpg"), &cb_dbg).unwrap();
                eprintln!("{file} RUST margin={:?} gap={:?} cands={:?}",
                    o["margin"], o["gap"],
                    o["candidates"].as_array().unwrap().iter().map(|c| (c["cardId"].as_str().unwrap().to_string(), c["score"].as_f64().unwrap())).collect::<Vec<_>>());
                eprintln!("{file} NODE margin={:?} gap={:?} cands={:?}",
                    ej["margin"], ej["gap"],
                    ej["candidates"].as_array().unwrap().iter().map(|c| (c["cardId"].as_str().unwrap().to_string(), c["score"].as_f64().unwrap())).collect::<Vec<_>>());
            }
            // Key order shipped to the client, exactly as Node's res.json.
            let ka: Vec<&str> = o.keys().map(String::as_str).collect();
            let kb: Vec<&str> = ej.as_object().unwrap().keys().map(String::as_str).collect();
            assert_eq!(ka, kb, "{file}: key order");
            for k in ["game", "verified", "lang", "engine", "detected", "notInCatalog"] {
                assert_eq!(o[k], ej[k], "{file}: {k}");
            }
            assert_eq!(
                o["catalogs"].as_array().unwrap().iter().map(Value::as_str).collect::<Vec<_>>(),
                ej["catalogs"].as_array().unwrap().iter().map(Value::as_str).collect::<Vec<_>>(),
                "{file}: catalogs"
            );
            // crop: valid jpeg data-url (encoder bytes diverge by design).
            let crop = o["crop"].as_str().unwrap();
            assert!(crop.starts_with("data:image/jpeg;base64,"), "{file}: crop prefix");
            let cb = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &crop["data:image/jpeg;base64,".len()..]).unwrap();
            assert_eq!((&cb[0], &cb[1]), (&0xFFu8, &0xD8u8), "{file}: crop SOI");
            // Numbers: Float32 sims tolerate ≤1 decoder LSB; gates must agree.
            let near = |a: f64, b: f64, eps: f64, what: &str| {
                assert!((a - b).abs() <= eps, "{file}: {what} {a} vs {b} (d={})", a - b);
            };
            near(o["sharpness"].as_f64().unwrap(), ej["sharpness"].as_f64().unwrap(), ABS_SHARP, "sharpness");
            near(o["margin"].as_f64().unwrap(), ej["margin"].as_f64().unwrap(), ABS_SCORE, "margin");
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
                assert_eq!(g["catalogLang"], t["catalogLang"], "{file}: cand[{i}].catalogLang");
                near(g["score"].as_f64().unwrap(), t["score"].as_f64().unwrap(), ABS_SCORE, &format!("cand[{i}].score"));
            }
        }
    }
}
