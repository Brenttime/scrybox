//! Scene-batch card scanning: the `scan_image` scene-batch subset, the
//! prepared-batch driver and the `scan_scene_batch` entry point.

use super::{
    batch_scene_printings, crop, decode, detect, env, ev_resolved, identify_exact_printing, json,
    ms, ms_between, ms_of, norm_name, py_round, scan_ocr, truthy, AcceptedCard, Ctx, Duration,
    Evidence, Gray, History, Instant, LockExt, Map, Rgb, Value, OCR_BACKEND, SCAN_DEADLINE_S,
};

/// An accepted card's history write, staged until the batch commit point
/// (#178: an abandoned scan must not record history). Owned twin of
/// `AcceptedCard`.
struct StagedRecord {
    /// `first_seen`/`last_seen` stamp, taken when the card was accepted
    /// (where the old per-card write sampled it), not at the commit.
    ts: String,
    name: String,
    image: Value,
    set_name: Value,
    rarity: Value,
    scryfall_id: Value,
    set_code: Value,
    collector_number: Value,
}

impl StagedRecord {
    fn accepted(&self) -> AcceptedCard<'_> {
        AcceptedCard {
            name: &self.name,
            image: &self.image,
            set_name: &self.set_name,
            rarity: &self.rarity,
            scryfall_id: &self.scryfall_id,
            set_code: &self.set_code,
            collector_number: &self.collector_number,
        }
    }
}

/// The batch commit point: every OCR call is done. A requester that went
/// away meanwhile gets no history writes (#178); otherwise the staged
/// records are written in card order (the order the old per-card writes
/// used, so `entry`/`new` are unchanged) and fill each card's `history`.
///
/// # Errors
///
/// `CANCELLED` when the requester is gone; the record-refused message when
/// a staged card lacks its printing fields (pre-validated, so unreachable).
fn commit_history(
    ctx: &Ctx<'_>,
    results: &mut [Value],
    staged: Vec<(usize, StagedRecord)>,
) -> Result<(), String> {
    ctx.cancel.check()?;
    if staged.is_empty() {
        return Ok(());
    }
    // Recovery is intentional: history is in-memory only and never read
    // back, so a stale guard is safe to use after a recording panic.
    let mut history = ctx.history.guard();
    for (at, rec) in staged {
        let Some((entry, is_new)) = history.record_at(&rec.accepted(), &rec.ts) else {
            return Err("history accepts exact physical printings only".into());
        };
        if let Some(Value::Object(r)) = results.get_mut(at) {
            r.insert(
                "history".into(),
                json!({"entry": entry, "new": is_new, "recorded": true}),
            );
        }
    }
    Ok(())
}

/// Whether the scene-batch footer pass already resolved this card's printing
/// before `scan_image_scene` ran (enum over the former `checked: bool`,
/// SB011 / clippy `fn_params_excessive_bools`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrintingChecked {
    /// `batch_scene_printings` produced the hint/evidence: take them as-is.
    ByBatch,
    /// Nothing resolved upstream: identify via unique title or exact footer.
    Pending,
}

/// One scene-batch card as prepared for `scan_image_scene`: the warped crop,
/// the OCR title triple, and any printing the footer pass already resolved
/// (params struct for the former eight positional scanner arguments, SB010).
struct SceneCardScan<'a> {
    /// Warped card crop.
    image: &'a Rgb,
    /// Oracle name the title matched ("" = no confident title).
    name: &'a str,
    /// Raw OCR text of the title strip.
    raw_title: Option<&'a str>,
    /// Oracle match score of the title.
    score: f64,
    /// Printing hint from the batch footer pass (checked path).
    hint: Option<Map<String, Value>>,
    /// Footer evidence from the batch footer pass (checked path).
    evidence: Evidence,
    /// Whether the footer pass already resolved the printing.
    checked: PrintingChecked,
}

/// `t0`-anchored stage marks of `scan_image_scene` (the Python
/// `perf_counter()` marks, reported as truncated-ms stage timings), plus the
/// geometry measurements both payloads report.
#[derive(Clone, Copy)]
struct StageMarks {
    ready: Duration,
    detect: Duration,
    crop: Duration,
    ocr_start: Duration,
    ocr: Duration,
    /// Laplacian sharpness of the candidate crop.
    sharpness: f64,
}

/// Inputs of the exact-printing resolution step of `scan_image_scene`
/// (params struct for `resolve_scene_printing`, SB010).
struct ScenePrintingResolution<'a> {
    checked: PrintingChecked,
    oracle_card: bool,
    name: &'a str,
    raw_title: Option<&'a str>,
    /// Warped card crop; deskewed only if the footer is read here (#222).
    image: &'a Rgb,
    /// Grey plane of `image` (shared with the sharpness measurement).
    gray: &'a Gray,
    hint: Option<Map<String, Value>>,
    evidence: Evidence,
}

/// The resolved printing, its footer evidence and, when a footer was read
/// here, the card's skew.
struct ScenePrinting {
    exact: Option<Map<String, Value>>,
    footer: Evidence,
    skew: Option<SceneSkew>,
}

/// Resolve the card's exact printing: the batch-provided hint/evidence when
/// the footer pass already checked it, otherwise the unique-title /
/// unique-OCR / exact-footer path (the `checked` branch of the Python
/// `scan_image` scene-batch body).
///
/// Skew is estimated (and the crop rectified) only on the exact-footer path,
/// the one consumer of the deskewed crop (#222); the returned `SceneSkew` is
/// `None` when no footer was read here.
fn resolve_scene_printing(
    ctx: &Ctx<'_>,
    req: ScenePrintingResolution<'_>,
) -> Result<ScenePrinting, String> {
    if req.checked == PrintingChecked::ByBatch {
        return Ok(ScenePrinting {
            exact: req.hint,
            footer: req.evidence,
            skew: None,
        });
    }
    let p = ctx.printings;
    let mut ex = None;
    let mut by = "unique physical printing";
    if req.oracle_card {
        ex = p
            .unique_title(req.name)
            .map(|id| p.printing_face(id, req.name));
        if ex.is_none() {
            ex = p
                .unique_ocr(req.raw_title, req.name)
                .map(|id| p.printing_face(id, req.name));
            by = "unique printed title";
        }
    }
    let (exact, footer, skew) = match ex {
        Some(card) => {
            let e = ev_resolved(
                card.get("set").cloned().unwrap_or(Value::Null),
                &card.get("num").cloned().unwrap_or(Value::Null),
                by,
            );
            (Some(card), e, None)
        }
        None if req.oracle_card => {
            let (rect_img, skew) = scene_card_deskew(req.image, req.gray)?;
            let ocr_crop = rect_img.as_ref().unwrap_or(req.image);
            let (c, mut e) = identify_exact_printing(ctx, ocr_crop, req.name)?;
            // visual matching runs only for source == "scene-card"
            if c.is_none() {
                e.insert("visual".into(), Value::Null);
            }
            // `footer_ocr["visual"] = visual_details` happens only when
            // visual_budget; for scene-batch it never runs → drop it again.
            e.remove("visual");
            (c, e, Some(skew))
        }
        None => (None, Map::new(), None),
    };
    Ok(ScenePrinting {
        exact,
        footer,
        skew,
    })
}

/// Why a card failed to match, feeding the retry error ladder.
#[derive(Debug, Clone, Copy)]
struct RetryCause {
    /// The scan ran past the client-visible deadline.
    deadline: bool,
    /// An oracle card whose exact printing never resolved.
    unresolved: bool,
}

/// The retry payload's error string for a card that failed to match (the
/// error ladder of the Python `scan_image` early return).
fn scene_retry_error(cause: RetryCause, footer: &Evidence) -> &'static str {
    let RetryCause {
        deadline,
        unresolved,
    } = cause;
    if deadline {
        "scan exceeded 900 ms deadline"
    } else if unresolved && footer.get("choices").is_some_and(truthy) {
        "printing needs a choice"
    } else if unresolved {
        "exact printing not resolved"
    } else {
        "no confident card match"
    }
}

/// Inputs of the retry payload of `scan_image_scene` (params struct for
/// `scene_retry_payload`, SB010). The card's owned scan fields have already
/// been moved into printing resolution by this point, so the retry step only
/// needs the small raw fields.
struct SceneRetry<'a> {
    image: &'a Rgb,
    name: &'a str,
    raw_title: Option<&'a str>,
    score: f64,
    marks: StageMarks,
    footer: &'a mut Evidence,
    err: &'static str,
}

/// The retry payload for a card that failed to match: error wording, keys
/// and key order identical to the Python `scan_image` early return.
fn scene_retry_payload(req: SceneRetry<'_>, out: &mut Map<String, Value>) {
    let SceneRetry {
        image,
        name,
        raw_title,
        score,
        marks,
        footer,
        err,
    } = req;
    out.insert("ok".into(), json!(false));
    out.insert("retry".into(), json!(true));
    out.insert("error".into(), json!(err));
    out.insert("printing_exact".into(), json!(false));
    out.insert("footer_ocr".into(), Value::Object(std::mem::take(footer)));
    out.insert("ocr".into(), json!(raw_title));
    out.insert("title".into(), json!(name));
    out.insert("title_score".into(), json!(py_round(score, 3)));
    out.insert("ocr_backend".into(), json!(OCR_BACKEND));
    out.insert("ocr_profile".into(), Value::Null);
    out.insert("box".into(), json!([0, 0, image.w as i64, image.h as i64]));
    out.insert("sharpness".into(), json!(py_round(marks.sharpness, 2)));
}

/// Inputs of the matched-card payload of `scan_image_scene` (params struct
/// for `scene_matched_payload`, SB010).
struct SceneMatched<'a> {
    /// The resolved exact printing (guaranteed present by the caller).
    exact: Map<String, Value>,
    footer: Evidence,
    name: &'a str,
    raw_title: Option<&'a str>,
    score: f64,
    matched_via: Value,
    bx: [i64; 4],
    /// `None` when the footer was not read here (batch-resolved / unique).
    skew: Option<SceneSkew>,
    marks: StageMarks,
    t0: Instant,
}

/// The name shown for an accepted card (`printed (canonical)` when a
/// flavor/printed name differs) and the raw printed name.
fn visible_card_name(card: &Map<String, Value>, name: &str) -> (String, Value) {
    let canonical = card
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(name)
        .to_string();
    let printed = [card.get("flavor_name"), card.get("printed_name")]
        .into_iter()
        .flatten()
        .find(|v| truthy(v))
        .cloned()
        .unwrap_or(Value::Null);
    let visible = match printed.as_str() {
        Some(pn) if norm_name(pn) != norm_name(&canonical) => format!("{pn} ({canonical})"),
        _ => canonical,
    };
    (visible, printed)
}

/// Assemble the success payload of a matched scene-batch card: identify the
/// visible name, stage the accepted card's history record (written by
/// `commit_history`, which also fills the `history` placeholder) and build
/// the response (Python key order preserved).
///
/// # Errors
/// The accepted card lacks the fields a physical printing must carry.
fn scene_matched_payload(
    mut out: Map<String, Value>,
    req: SceneMatched<'_>,
) -> Result<(Map<String, Value>, StagedRecord), String> {
    let SceneMatched {
        exact: card,
        footer,
        name,
        raw_title,
        score,
        matched_via,
        bx,
        skew,
        marks,
        t0,
    } = req;
    let (visible, printed) = visible_card_name(&card, name);
    let t_background = t0.elapsed();
    let g0 = |k: &str| card.get(k).cloned().unwrap_or(Value::Null);
    let staged = StagedRecord {
        ts: History::now_ts(),
        name: visible.clone(),
        image: g0("image"),
        set_name: g0("set_name"),
        rarity: g0("rarity"),
        scryfall_id: g0("id"),
        set_code: g0("set"),
        collector_number: g0("num"),
    };
    if !History::accepts(&staged.accepted()) {
        return Err("history accepts exact physical printings only".into());
    }
    let t_record = t0.elapsed();
    let now = chrono::Local::now();
    out.insert("ok".into(), json!(true));
    out.insert("source".into(), json!("scene-batch"));
    out.insert(
        "file".into(),
        json!(format!(
            "/media/out/scan_{}_{:03}.jpg",
            now.format("%Y%m%d_%H%M%S"),
            now.timestamp_subsec_millis()
        )),
    );
    out.insert(
        "ts".into(),
        json!(now.format("%Y-%m-%dT%H:%M:%S").to_string()),
    );
    out.insert("ocr".into(), json!(raw_title));
    out.insert("ocr_backend".into(), json!(OCR_BACKEND));
    out.insert("ocr_profile".into(), Value::Null);
    out.insert("identified".into(), json!({"name": visible, "face": name, "printed_name": printed, "score": py_round(score, 3), "via": matched_via}));
    out.insert("printing_exact".into(), json!(true));
    out.insert("footer_ocr".into(), Value::Object(footer));
    out.insert("card".into(), Value::Object(card));
    // Placeholder keeps the key order; `commit_history` fills it.
    out.insert("history".into(), Value::Null);
    out.insert("box".into(), json!(bx));
    out.insert("orientation".into(), json!(0));
    // null = not measured: the crop was never deskewed for a footer read.
    out.insert("skew".into(), json!(skew.map(|s| py_round(s.angle, 2))));
    out.insert("rectified".into(), json!(skew.is_some_and(|s| s.rectified)));
    out.insert("sharpness".into(), json!(py_round(marks.sharpness, 2)));
    out.insert(
        "timings".into(),
        json!({"pick_ms": 0, "prepare_ms": ms_of(marks.ready), "detect_ms": ms_between(marks.detect, marks.ready), "crop_ms": ms_between(marks.crop, marks.detect),
               "ocr_ms": ms_between(marks.ocr, marks.ocr_start), "background_ms": ms_between(t_background, marks.crop), "record_ms": ms_between(t_record, t_background),
               "total_ms": ms_of(t_record)}),
    );
    Ok((out, staged))
}

/// Geometry and the first stage marks of `scan_image_scene` (box,
/// sharpness), measured against the caller's `t0`.
struct SceneCardGeometry {
    bx: [i64; 4],
    t_ready: Duration,
    t_detect: Duration,
    sharpness: f64,
    t_crop: Duration,
    gray: Gray,
}

/// Skew of a card whose footer was read on the per-card path.
#[derive(Clone, Copy)]
struct SceneSkew {
    /// Estimated skew in degrees.
    angle: f64,
    /// Whether the footer was read from a rotated (rectified) crop.
    rectified: bool,
}

/// Estimate the card's skew and rectify it when tilted: the crop the
/// per-card footer reader uses (`None` = read the crop as-is).
fn scene_card_deskew(image: &Rgb, gray: &Gray) -> Result<(Option<Rgb>, SceneSkew), String> {
    let angle = detect::estimate_card_skew(gray)?;
    let (rect_img, rectified) = detect::rectify_rotated_card(image, angle)?;
    Ok((rect_img, SceneSkew { angle, rectified }))
}

fn scene_card_geometry(image: &Rgb, t0: Instant) -> Result<SceneCardGeometry, String> {
    let bx = [0, 0, image.w as i64, image.h as i64];
    let t_ready = t0.elapsed();
    let t_detect = t0.elapsed();
    detect::check_rgb(image)?;
    let gray = Gray::pil_of(image);
    let sharpness = detect::box_sharpness(&gray);
    let t_crop = t0.elapsed();
    Ok(SceneCardGeometry {
        bx,
        t_ready,
        t_detect,
        sharpness,
        t_crop,
        gray,
    })
}

/// `matched_via` of the payload: the footer's `resolved_by`, defaulting to
/// the title+set+collector path; null when no exact printing resolved.
fn matched_via_of(exact: Option<&Map<String, Value>>, footer: &Evidence) -> Value {
    if exact.is_some() {
        match footer.get("resolved_by").filter(|v| truthy(v)) {
            Some(v) => v.clone(),
            None => json!("title+set+collector"),
        }
    } else {
        Value::Null
    }
}

/// The retry payload followed by its stage timings (total measured now).
fn scene_retry_with_timings(
    req: SceneRetry<'_>,
    mut out: Map<String, Value>,
    t0: Instant,
) -> Map<String, Value> {
    let marks = req.marks;
    scene_retry_payload(req, &mut out);
    out.insert("timings".into(), json!({"pick_ms": 0, "prepare_ms": ms_of(marks.ready), "detect_ms": ms_between(marks.detect, marks.ready), "crop_ms": ms_between(marks.crop, marks.detect),
               "ocr_ms": ms_between(marks.ocr, marks.ocr_start), "total_ms": ms(t0)}));
    out
}

/// `scan_image(image, source="scene-batch", box_hint=(0,0,w,h), title_hint=..)`.
///
/// Takes the prepared card by value: the batch caller builds a temporary per
/// card, and printing resolution consumes `hint`/`evidence`, so the fields are
/// moved out up front rather than cloned for the retry step.
fn scan_image_scene(
    ctx: &Ctx<'_>,
    card: SceneCardScan<'_>,
) -> Result<(Map<String, Value>, Option<StagedRecord>), String> {
    let SceneCardScan {
        image,
        name,
        raw_title,
        score,
        hint,
        evidence,
        checked,
    } = card;
    let t0 = Instant::now();
    let geo = scene_card_geometry(image, t0)?;
    let bx = geo.bx;
    let t_ocr_start = t0.elapsed();
    let oracle_card = !name.is_empty() && ctx.oracle.names.contains(name);
    let resolved = resolve_scene_printing(
        ctx,
        ScenePrintingResolution {
            checked,
            oracle_card,
            name,
            raw_title,
            image,
            gray: &geo.gray,
            hint,
            evidence,
        },
    )?;
    let (exact, mut footer, skew) = (resolved.exact, resolved.footer, resolved.skew);
    let unresolved = oracle_card && exact.is_none();
    let t_ocr = t0.elapsed();
    let marks = StageMarks {
        ready: geo.t_ready,
        detect: geo.t_detect,
        crop: geo.t_crop,
        ocr_start: t_ocr_start,
        ocr: t_ocr,
        sharpness: geo.sharpness,
    };
    let matched_via = matched_via_of(exact.as_ref(), &footer);
    let deadline = t0.elapsed().as_secs_f64() > SCAN_DEADLINE_S;
    let out = Map::new();
    let matched = exact.filter(|_| !name.is_empty() && !deadline);
    let Some(exact) = matched else {
        let err = scene_retry_error(
            RetryCause {
                deadline,
                unresolved,
            },
            &footer,
        );
        let retry = SceneRetry {
            image,
            name,
            raw_title,
            score,
            marks,
            footer: &mut footer,
            err,
        };
        return Ok((scene_retry_with_timings(retry, out, t0), None));
    };
    let (out, staged) = scene_matched_payload(
        out,
        SceneMatched {
            exact,
            footer,
            name,
            raw_title,
            score,
            matched_via,
            bx,
            skew,
            marks,
            t0,
        },
    )?;
    Ok((out, Some(staged)))
}

/// `_scan_prepared_scene(prepared, numbers, started)`.
pub fn scan_prepared_scene(
    ctx: &Ctx<'_>,
    mut prepared: Vec<Rgb>,
    numbers: &[i64],
    started: Instant,
) -> Result<Map<String, Value>, String> {
    let decoded = started.elapsed();
    let titles = scan_ocr::batch_scene_titles(&prepared, ctx.oracle, ctx.rec)?;
    for (i, t) in titles.iter().enumerate() {
        if t.angle != 0 {
            prepared[i] = prepared[i].rotate_right_angle(t.angle);
        }
    }
    let titled = started.elapsed();
    let (hints, evidence) = batch_scene_printings(ctx, &prepared, &titles)?;
    let printed = started.elapsed();
    let fallback_off = env("CARDSCAN_SCENE_FALLBACK", "1") == "0";
    let mut results = vec![];
    let mut staged: Vec<(usize, StagedRecord)> = vec![];
    for (((&number, image), t), (hint, ev)) in numbers
        .iter()
        .zip(&prepared)
        .zip(&titles)
        .zip(hints.into_iter().zip(evidence))
    {
        let Some(name) = &t.name else {
            results.push(json!({"ok": false, "retry": true, "error": "no confident card title", "scene_number": number, "timings": {"total_ms": 0}}));
            continue;
        };
        let checked = if hint.is_some()
            || ev.get("choices").is_some_and(truthy)
            || ev.get("retro_held").is_some_and(truthy)
            || fallback_off
        {
            PrintingChecked::ByBatch
        } else {
            PrintingChecked::Pending
        };
        let (mut r, rec) = scan_image_scene(
            ctx,
            SceneCardScan {
                image,
                name,
                raw_title: t.raw.as_deref(),
                score: t.score,
                hint,
                evidence: ev,
                checked,
            },
        )?;
        r.insert("scene_number".into(), json!(number));
        if let Some(rec) = rec {
            staged.push((results.len(), rec));
        }
        results.push(Value::Object(r));
    }
    commit_history(ctx, &mut results, staged)?;
    let matched = results
        .iter()
        .filter(|r| r.get("ok").is_some_and(truthy))
        .count();
    let mut m = Map::new();
    m.insert("ok".into(), json!(true));
    m.insert("attempted".into(), json!(results.len()));
    m.insert("results".into(), Value::Array(results));
    m.insert("matched".into(), json!(matched));
    // key order as the Python literal: ok, results, matched, attempted
    let mut o = Map::new();
    for k in ["ok", "results", "matched", "attempted"] {
        // INFALLIBLE: all four keys were inserted into m just above.
        o.insert(k.into(), m.remove(k).expect("key inserted above"));
    }
    o.insert(
        "timings".into(),
        json!({"decode_ms": ms_of(decoded), "title_batch_ms": ms_between(titled, decoded), "footer_batch_ms": ms_between(printed, titled),
               "publish_ms": ms_between(started.elapsed(), printed), "total_ms": ms(started)}),
    );
    Ok(o)
}

/// `scan_scene_batch(payload)`.
pub fn scan_scene_batch(ctx: &Ctx<'_>, payload: &Value) -> Result<Map<String, Value>, String> {
    let started = Instant::now();
    let cards = match payload.get("cards") {
        Some(Value::Array(a)) => a.clone(),
        Some(v) if truthy(v) => return Err("scene batch requires a card list".into()),
        _ => vec![],
    };
    if !(1..=8).contains(&cards.len()) {
        let mut m = Map::new();
        m.insert("ok".into(), json!(false));
        m.insert("error".into(), json!("scene batch requires 1-8 cards"));
        return Ok(m);
    }
    let (mut prepared, mut numbers) = (vec![], vec![]);
    for item in &cards {
        prepared.push(prepare_scene_card(item)?);
        let n = item
            .get("number")
            .filter(|v| truthy(v))
            .and_then(Value::as_f64)
            .map_or(numbers.len() as i64 + 1, |f| f as i64);
        numbers.push(n);
    }
    scan_prepared_scene(ctx, prepared, &numbers, started)
}

/// Perspective-warp the card out of `image` by its 4-point `quad`.
fn warp_by_quad(image: &Rgb, q: &Value) -> Result<Rgb, String> {
    let flat: Vec<f64> = q
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|p| match p {
            Value::Array(xy) => xy
                .iter()
                .map(|v| v.as_f64().unwrap_or(f64::NAN))
                .collect::<Vec<_>>(),
            v => vec![v.as_f64().unwrap_or(f64::NAN)],
        })
        .collect();
    if flat.len() != 8 {
        return Err(format!(
            "cannot reshape array of size {} into shape (4,2)",
            flat.len()
        ));
    }
    let pts: [[f64; 2]; 4] = std::array::from_fn(|i| {
        [
            f64::from(flat[2 * i] as f32),
            f64::from(flat[2 * i + 1] as f32),
        ]
    });
    if pts
        .iter()
        .any(|p| p[0] < 0.0 || p[1] < 0.0 || p[0] >= image.w as f64 || p[1] >= image.h as f64)
    {
        return Err("invalid scene card quadrilateral".into());
    }
    detect::warp_card_quad(image, &pts)
}

/// Decode one scene-batch card and cut it out of its photo: perspective
/// warp by `quad` when given, otherwise the axis-aligned `box` crop.
fn prepare_scene_card(item: &Value) -> Result<Rgb, String> {
    use base64::Engine;
    let enc = match item.get("image") {
        Some(Value::String(s)) => s.clone(),
        Some(v) if truthy(v) => v.to_string(),
        _ => String::new(),
    };
    if enc.len() > 35 * 1024 * 1024 {
        return Err("scene card image is too large".into());
    }
    let raw = base64::engine::general_purpose::STANDARD
        .decode(enc.as_bytes())
        .map_err(|e| e.to_string())?;
    let image = decode(&raw).map_err(|e| e.replace("image exceeds", "scene card exceeds"))?;
    let quad = item.get("quad").filter(|q| truthy(q));
    let img = if let Some(q) = quad {
        warp_by_quad(&image, q)?
    } else {
        let bx: Vec<i64> = item
            .get("box")
            .and_then(|b| b.as_array())
            .map(|a| a.iter().map(|v| v.as_f64().unwrap_or(0.0) as i64).collect())
            .unwrap_or_default();
        if bx.len() != 4 {
            return Err("scene card box missing".into());
        }
        let (x, y, w, h) = (bx[0], bx[1], bx[2], bx[3]);
        if x < 0 || y < 0 || w < 40 || h < 60 || x + w > image.w as i64 || y + h > image.h as i64 {
            return Err("invalid scene card box".into());
        }
        crop(&image, x, y, w, h)
    };
    Ok(img)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan_engine::cancel::CancelFlag;
    use crate::scan_engine::printings::Printings;
    use crate::scan_ocr::names::Oracle;

    /// A printings index with one unique and one two-printing title.
    fn index(dir: &std::path::Path) -> (Oracle, Printings) {
        std::fs::write(
            dir.join("oracle_titles.json"),
            r#"["Lightning Bolt","Shock"]"#,
        )
        .unwrap();
        let card = |id: &str, name: &str, set: &str, num: &str| {
            format!(
                r#""{set}:{num}":{{"id":"{id}","name":"{name}","set":"{set}","num":"{num}","image":"https://img/{id}","set_name":"{set}","rarity":"common"}}"#
            )
        };
        let idx = format!(
            "{{{},{},{}}}",
            card("a1", "Lightning Bolt", "lea", "161"),
            card("b1", "Shock", "m19", "156"),
            card("b2", "Shock", "m20", "160")
        );
        std::fs::write(dir.join("printing_index.json"), idx).unwrap();
        let mut oracle = Oracle::load(dir).unwrap();
        let printings = Printings::load(dir, &mut oracle).unwrap();
        (oracle, printings)
    }

    /// #222: a card whose printing is already known (batch-resolved, or a
    /// unique title) never reads a per-card footer, so its crop is never
    /// deskewed and the payload reports skew as not measured.
    #[test]
    fn known_printing_skips_deskew() {
        let d = tempfile::tempdir().unwrap();
        let (oracle, printings) = index(d.path());
        let no_ocr = |_: &[Rgb]| -> Result<Vec<(String, f64)>, String> {
            panic!("no footer OCR for a known printing")
        };
        let no_call = |_: &Rgb| -> Result<(String, f64), String> {
            panic!("no footer OCR for a known printing")
        };
        let history = std::sync::Mutex::new(History::default());
        let cancel = CancelFlag::new();
        let ctx = Ctx {
            oracle: &oracle,
            printings: &printings,
            rec: &no_ocr,
            rec_call: &no_call,
            history: &history,
            cancel: &cancel,
        };
        let mut image = Rgb::new(250, 350);
        image.px.fill(255);
        let shock = printings.printing_face(printings.by_title["shock"][1], "Shock");
        let cases = [
            ("Shock", Some(shock), PrintingChecked::ByBatch),
            ("Lightning Bolt", None, PrintingChecked::Pending),
        ];
        for (name, hint, checked) in cases {
            let (out, staged) = scan_image_scene(
                &ctx,
                SceneCardScan {
                    image: &image,
                    name,
                    raw_title: Some(name),
                    score: 1.0,
                    hint,
                    evidence: Map::new(),
                    checked,
                },
            )
            .unwrap();
            assert_eq!(out["ok"], json!(true), "{name}: {out:?}");
            assert!(staged.is_some(), "{name}");
            assert_eq!(out["skew"], Value::Null, "{name}");
            assert_eq!(out["rectified"], json!(false), "{name}");
        }
    }
}
