//! `scan_frame` and its per-session identity cache.

use super::{
    detect_uploaded_scene, env, json, ms, ms_of, scan_prepared_scene, truthy, Ctx, HashMap,
    Instant, Map, Rgb, Value,
};

#[derive(Clone)]
pub struct IdentityEntry {
    signature: Vec<i64>,
    bx: Value,
    seen: f64,
    result: Map<String, Value>,
}

#[derive(Clone, Default)]
pub struct IdentityCache {
    entries: std::collections::VecDeque<IdentityEntry>,
    session: Option<String>,
}

fn sig_sim(a: &[i64], b: &[i64]) -> f64 {
    if a.is_empty() || b.is_empty() || a.len() != b.len() {
        return -1.0;
    }
    let na = a.iter().map(|&x| (x * x) as f64).sum::<f64>().sqrt();
    let nb = b.iter().map(|&x| (x * x) as f64).sum::<f64>().sqrt();
    if na <= 0.0 || nb <= 0.0 {
        return -1.0;
    }
    a.iter().zip(b).map(|(&x, &y)| (x * y) as f64).sum::<f64>() / (na * nb)
}

fn sig_of(c: &Map<String, Value>) -> Vec<i64> {
    c.get("signature")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default()
}

fn centre(b: &Value) -> (f64, f64) {
    let v: Vec<f64> = b
        .as_array()
        .map(|a| a.iter().map(|x| x.as_f64().unwrap_or(0.0)).collect())
        .unwrap_or_default();
    if v.len() < 4 {
        return (0.0, 0.0);
    }
    (v[0] + v[2] / 2.0, v[1] + v[3] / 2.0)
}

impl IdentityCache {
    fn set_session(&mut self, s: Option<String>) {
        if s != self.session || s.is_none() {
            self.entries.clear();
        }
        self.session = s;
    }

    fn refresh(&mut self, cards: &[Map<String, Value>], window: &RefreshWindow) {
        if self.entries.is_empty() {
            return;
        }
        let RefreshWindow {
            frame_w: fw,
            frame_h: fh,
            now,
            gap_s: gap,
        } = *window;
        let diag = (fw * fw + fh * fh).sqrt();
        let mut near: indexmap::IndexMap<usize, Vec<usize>> = indexmap::IndexMap::new();
        for (ei, e) in self.entries.iter().enumerate() {
            if now - e.seen > gap {
                continue;
            }
            let (ex, ey) = centre(&e.bx);
            let mut v = vec![];
            for (ci, c) in cards.iter().enumerate() {
                if c.get("box").is_none_or(|b| !truthy(b))
                    || sig_sim(&sig_of(c), &e.signature) < 0.97
                {
                    continue;
                }
                let (cx, cy) = centre(&c["box"]);
                if ((cx - ex).powi(2) + (cy - ey).powi(2)).sqrt() <= 0.15 * diag {
                    v.push(ci);
                }
            }
            near.insert(ei, v);
        }
        let mut claims: HashMap<usize, usize> = HashMap::new();
        for cis in near.values() {
            for &ci in cis {
                *claims.entry(ci).or_default() += 1;
            }
        }
        let mut old: Vec<Option<IdentityEntry>> = self.entries.drain(..).map(Some).collect();
        for (ei, cis) in near {
            if cis.len() != 1 || claims[&cis[0]] != 1 {
                continue;
            }
            let c = &cards[cis[0]];
            if !c.get("eligible").is_some_and(truthy) {
                continue;
            }
            // INFALLIBLE: `old` holds Some for every entry index and each ei key in `near` is unique, so it is taken once.
            let mut e = old[ei].take().expect("entry taken once");
            e.bx = c["box"].clone();
            e.seen = now;
            self.entries.push_back(e);
        }
    }

    fn lookup(&self, sig: &[i64], bx: &Value) -> Option<Map<String, Value>> {
        for e in self.entries.iter().rev() {
            if sig_sim(sig, &e.signature) < 0.97 {
                continue;
            }
            if e.bx != *bx {
                continue;
            }
            return Some(e.result.clone());
        }
        None
    }

    fn push(&mut self, e: IdentityEntry) {
        self.entries.push_back(e);
        while self.entries.len() > 64 {
            self.entries.pop_front();
        }
    }
}

fn now_s() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Frame geometry + freshness window for `IdentityCache::refresh` (params
/// struct for clippy's `too_many_arguments`).
struct RefreshWindow {
    frame_w: f64,
    frame_h: f64,
    now: f64,
    gap_s: f64,
}

/// `scan_frame`'s answer for an empty upload (no frame, no candidates).
fn empty_frame_payload() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("ok".into(), json!(true));
    m.insert("frame".into(), Value::Null);
    m.insert("candidates".into(), json!([]));
    m.insert("results".into(), json!([]));
    m.insert(
        "timings".into(),
        json!({"detect_ms": 0, "read_ms": 0, "total_ms": 0, "read_cards": 0, "cached_cards": 0}),
    );
    m
}

/// The batch results keyed by their `scene_number` (batch order kept).
fn results_by_number(batch: &Map<String, Value>) -> indexmap::IndexMap<Value, Value> {
    let mut by_number: indexmap::IndexMap<Value, Value> = indexmap::IndexMap::new();
    for r in batch
        .get("results")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        by_number.insert(r.get("scene_number").cloned().unwrap_or(Value::Null), r);
    }
    by_number
}

/// `scan_frame`'s `timings` object (stage marks + the batch's own timings
/// as `batch_*`). `marks` = (started, detected).
fn frame_timings(
    marks: (Instant, Instant),
    read_cards: usize,
    cached_cards: usize,
    batch: &Map<String, Value>,
) -> Map<String, Value> {
    let (started, detected_i) = marks;
    let mut timings = Map::new();
    timings.insert(
        "detect_ms".into(),
        json!(ms_of(detected_i.saturating_duration_since(started))),
    );
    timings.insert("read_ms".into(), json!(ms(detected_i)));
    timings.insert("total_ms".into(), json!(ms(started)));
    timings.insert("read_cards".into(), json!(read_cards));
    timings.insert("cached_cards".into(), json!(cached_cards));
    if let Some(Value::Object(t)) = batch.get("timings") {
        for (k, v) in t {
            timings.insert(format!("batch_{k}"), v.clone());
        }
    }
    timings
}

/// Read the cards the identity cache could not answer (an empty batch when
/// every eligible card was a cache hit).
fn read_batch(
    ctx: &Ctx<'_>,
    todo: Vec<Rgb>,
    numbers: &[i64],
    detected_i: Instant,
) -> Result<Map<String, Value>, String> {
    if todo.is_empty() {
        // No OCR, so no `commit_history`: this is the no-OCR commit point
        // (#178: a frame abandoned during detection publishes no cache).
        ctx.cancel.check()?;
        let mut m = Map::new();
        m.insert("ok".into(), json!(true));
        m.insert("results".into(), json!([]));
        m.insert("timings".into(), json!({}));
        return Ok(m);
    }
    scan_prepared_scene(ctx, todo, numbers, detected_i)
}

/// `scan_frame(raw, max_cards=8, session)`.
pub fn scan_frame(
    ctx: &Ctx<'_>,
    cache: &mut IdentityCache,
    raw: &[u8],
    session: Option<String>,
) -> Result<Map<String, Value>, String> {
    let started = Instant::now();
    if raw.is_empty() {
        // detect_uploaded_scene's {"ok": False, ...} has no candidates.
        // #178: an abandoned upload must not switch the session either.
        ctx.cancel.check()?;
        cache.set_session(session);
        return Ok(empty_frame_payload());
    }
    let det = detect_uploaded_scene(raw, true)?;
    let detected_i = Instant::now();
    let detected = now_s();
    let gap: f64 = env("CARDSCAN_IDENTITY_GAP_S", "2.5").parse().unwrap_or(2.5);
    // #178: update a copy (<= 64 entries) and commit it only once the batch
    // passed its commit point, so an abandoned frame leaves the cache as if
    // it never arrived. Non-cancelled errors still commit, as before.
    let mut next: IdentityCache = cache.clone();
    next.set_session(session.clone());
    next.refresh(
        &det.candidates,
        &RefreshWindow {
            frame_w: det.frame.0 as f64,
            frame_h: det.frame.1 as f64,
            now: detected,
            gap_s: gap,
        },
    );
    let (todo, numbers, cached) = split_candidate_cache(&next, &det.candidates, &det.images);
    let read_cards = todo.len();
    let batch = match read_batch(ctx, todo, &numbers, detected_i) {
        Ok(b) => b,
        // Decide once: the route maps exactly `CANCELLED` to 499, so a
        // cancelled frame (nothing published) and an ordinary error
        // (published, as before #178) can never be confused later.
        Err(_) if ctx.cancel.is_cancelled() => {
            return Err(super::super::cancel::CANCELLED.to_string());
        }
        Err(e) => {
            *cache = next;
            return Err(e);
        }
    };
    let by_number = results_by_number(&batch);
    cache_proven_results(
        &mut next,
        &det.candidates,
        &by_number,
        session.as_deref(),
        detected,
    );
    *cache = next;
    let mut results: Vec<Value> = by_number.into_values().collect();
    results.extend(cached.values().cloned());
    let timings = frame_timings((started, detected_i), read_cards, cached.len(), &batch);
    let mut m = Map::new();
    m.insert("ok".into(), json!(true));
    m.insert(
        "frame".into(),
        json!({"width": det.frame.0, "height": det.frame.1}),
    );
    m.insert(
        "candidates".into(),
        Value::Array(det.candidates.into_iter().map(Value::Object).collect()),
    );
    m.insert("results".into(), Value::Array(results));
    m.insert("timings".into(), Value::Object(timings));
    Ok(m)
}

/// Split the frame's eligible candidates into cache hits and the cards still
/// to read (the `scan_frame` candidate walk; at most 8 cards go to the reader).
fn split_candidate_cache(
    cache: &IdentityCache,
    candidates: &[Map<String, Value>],
    images: &[Rgb],
) -> (Vec<Rgb>, Vec<i64>, indexmap::IndexMap<i64, Value>) {
    let (mut todo, mut numbers) = (vec![], vec![]);
    let mut cached: indexmap::IndexMap<i64, Value> = indexmap::IndexMap::new();
    for (c, img) in candidates.iter().zip(images) {
        if !c.get("eligible").is_some_and(truthy) {
            continue;
        }
        let num = c.get("number").and_then(Value::as_i64).unwrap_or(0);
        if let Some(mut hit) = cache.lookup(&sig_of(c), c.get("box").unwrap_or(&Value::Null)) {
            hit.insert("scene_number".into(), json!(num));
            hit.insert("cached".into(), json!(true));
            cached.insert(num, Value::Object(hit));
            continue;
        }
        if todo.len() < 8 {
            todo.push(img.clone());
            numbers.push(num);
        }
    }
    (todo, numbers, cached)
}

/// Cache every batch result that resolved by a unique path while a session is
/// active (the `scan_frame` result walk; the cached key list mirrors Python).
fn cache_proven_results(
    cache: &mut IdentityCache,
    candidates: &[Map<String, Value>],
    by_number: &indexmap::IndexMap<Value, Value>,
    session: Option<&str>,
    seen: f64,
) {
    for c in candidates {
        let Some(r) = by_number.get(&c["number"]) else {
            continue;
        };
        let proven = r
            .get("footer_ocr")
            .and_then(|f| f.get("resolved_by"))
            .and_then(Value::as_str);
        if r.get("ok").is_some_and(truthy)
            && session.is_some_and(|s| !s.is_empty())
            && matches!(
                proven,
                Some("unique physical printing" | "unique printed title")
            )
        {
            let mut res = Map::new();
            for k in [
                "ok",
                "card",
                "identified",
                "title",
                "footer_ocr",
                "printing_exact",
            ] {
                res.insert(k.into(), r.get(k).cloned().unwrap_or(Value::Null));
            }
            cache.push(IdentityEntry {
                signature: sig_of(c),
                bx: c.get("box").cloned().unwrap_or(Value::Null),
                seen,
                result: res,
            });
        }
    }
}
