//! `scan_frame` and its per-session identity cache.

use super::{
    detect_uploaded_scene, env, json, ms, ms_of, scan_prepared_scene, strip_signature, truthy, Ctx,
    Detection, HashMap, Instant, Map, Rgb, Value,
};

/// Minimum title AND footer strip similarity for a cached identity to be
/// reused (#214): the art grid alone cannot tell two printings/cards with
/// near-identical art apart after a same-position swap.
const STRIP_MIN_SIM: f64 = 0.90;

#[derive(Clone)]
pub struct IdentityEntry {
    signature: Vec<i64>,
    strips: [Vec<i64>; 2],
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

fn strips_match(a: &[Vec<i64>; 2], b: &[Vec<i64>; 2]) -> bool {
    a.iter().zip(b).all(|(x, y)| sig_sim(x, y) >= STRIP_MIN_SIM)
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

    fn lookup(&self, sig: &[i64], card: &Rgb, bx: &Value) -> Option<Map<String, Value>> {
        // Strips are only needed once art + box match an entry.
        let mut strips: Option<[Vec<i64>; 2]> = None;
        for e in self.entries.iter().rev() {
            if sig_sim(sig, &e.signature) < 0.97 {
                continue;
            }
            if e.bx != *bx {
                continue;
            }
            // #214: same art, same box but a different title/footer is a
            // swapped card; read it instead of returning the old identity.
            if !strips_match(
                strips.get_or_insert_with(|| strip_signature(card)),
                &e.strips,
            ) {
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
    cache_proven_results(&mut next, &det, &by_number, session.as_deref(), detected);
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
        if let Some(mut hit) = cache.lookup(&sig_of(c), img, c.get("box").unwrap_or(&Value::Null)) {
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
    det: &Detection,
    by_number: &indexmap::IndexMap<Value, Value>,
    session: Option<&str>,
    seen: f64,
) {
    for (c, img) in det.candidates.iter().zip(&det.images) {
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
                strips: strip_signature(img),
                bx: c.get("box").cloned().unwrap_or(Value::Null),
                seen,
                result: res,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::detect_uploaded_scene;
    use super::*;

    fn card(name: &str) -> (Map<String, Value>, Rgb) {
        let raw = std::fs::read(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/scan_engine")
                .join(name),
        )
        .unwrap();
        let d = detect_uploaded_scene(&raw, true).unwrap();
        let i = d
            .candidates
            .iter()
            .position(|c| c.get("eligible").is_some_and(truthy))
            .unwrap();
        (d.candidates[i].clone(), d.images[i].clone())
    }

    /// `dst` with the title (top 13%) and footer (bottom 13%) rows of `src`
    /// (resized to `dst`), i.e. the same art under another card's text.
    fn swap_text(dst: &Rgb, src: &Rgb) -> Rgb {
        let src = src.resize_lanczos(dst.w, dst.h);
        let mut out = dst.clone();
        let row = dst.w * 3;
        for y in (0..dst.h * 13 / 100).chain(dst.h * 87 / 100..dst.h) {
            out.px[y * row..(y + 1) * row].copy_from_slice(&src.px[y * row..(y + 1) * row]);
        }
        out
    }

    fn cache_with(c: &Map<String, Value>, img: &Rgb) -> IdentityCache {
        let mut cache = IdentityCache::default();
        cache.push(IdentityEntry {
            signature: sig_of(c),
            strips: strip_signature(img),
            bx: c["box"].clone(),
            seen: 0.0,
            result: Map::from_iter([("card".to_string(), json!("first"))]),
        });
        cache
    }

    #[test]
    fn same_position_swap_with_same_art_is_not_served_from_cache() {
        let (cand, first) = card("zeta_oboro.jpg");
        let (_, other) = card("zeta_thought_scour.jpg");
        let swapped = swap_text(&first, &other);
        let swapped_sig = super::super::scene_signature(&swapped);
        // The pre-#214 key (art grid + box) cannot tell A and B apart ...
        assert!(sig_sim(&swapped_sig, &sig_of(&cand)) >= 0.97);
        // ... so only the strip check keeps B from inheriting A's identity.
        let cache = cache_with(&cand, &first);
        assert!(cache.lookup(&swapped_sig, &swapped, &cand["box"]).is_none());
    }

    #[test]
    fn footer_only_change_is_not_served_from_cache() {
        let (cand, first) = card("zeta_cathartic_black.jpg");
        let (_, other) = card("zeta_cathartic_cmyk.jpg");
        // Same title rows, only the footer rows (bottom 13%) of the other
        // printing: each strip must match on its own.
        let other = other.resize_lanczos(first.w, first.h);
        let mut swapped = first.clone();
        let row = first.w * 3;
        let y0 = first.h * 87 / 100;
        swapped.px[y0 * row..].copy_from_slice(&other.px[y0 * row..]);
        let cache = cache_with(&cand, &first);
        let hit = cache.lookup(
            &super::super::scene_signature(&swapped),
            &swapped,
            &cand["box"],
        );
        assert!(hit.is_none());
    }

    #[test]
    fn stationary_card_with_exposure_jitter_stays_cached() {
        let (cand, first) = card("zeta_oboro.jpg");
        let cache = cache_with(&cand, &first);
        for delta in [-12i16, -6, 6, 12] {
            let mut jit = first.clone();
            for p in &mut jit.px {
                *p = (i16::from(*p) + delta).clamp(0, 255) as u8;
            }
            let hit = cache.lookup(&super::super::scene_signature(&jit), &jit, &cand["box"]);
            assert_eq!(
                hit.and_then(|m| m.get("card").cloned()),
                Some(json!("first")),
                "delta {delta}"
            );
        }
    }

    #[test]
    fn stationary_card_with_framing_jitter_stays_cached() {
        let (cand, first) = card("zeta_oboro.jpg");
        let cache = cache_with(&cand, &first);
        let (w, h) = (first.w as i64, first.h as i64);
        for (dx, dy) in [(-3i64, 0i64), (3, 0), (0, -3), (0, 3), (2, 2)] {
            let jit = first.crop(dx, dy, w + dx, h + dy);
            let hit = cache.lookup(&super::super::scene_signature(&jit), &jit, &cand["box"]);
            assert_eq!(
                hit.and_then(|m| m.get("card").cloned()),
                Some(json!("first")),
                "shift {dx},{dy}"
            );
        }
    }

    #[test]
    fn strips_of_different_cards_and_printings_never_match() {
        // Seven distinct frames: six cards, two of them (Cathartic Reunion
        // black / CMYK) different printings of one card.
        let names = [
            "zeta_animate_dead_light_left.jpg",
            "zeta_cathartic_black.jpg",
            "zeta_cathartic_cmyk.jpg",
            "zeta_oboro.jpg",
            "zeta_raffine_light_close.jpg",
            "zeta_signet_wood_right.jpg",
            "zeta_thought_scour.jpg",
        ];
        let strips: Vec<_> = names.iter().map(|n| strip_signature(&card(n).1)).collect();
        for i in 0..names.len() {
            for j in i + 1..names.len() {
                assert!(
                    !strips_match(&strips[i], &strips[j]),
                    "{} vs {}",
                    names[i],
                    names[j]
                );
            }
        }
    }
}
