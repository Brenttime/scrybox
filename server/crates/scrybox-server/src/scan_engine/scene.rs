//! cardscan scene pipeline: `detect_uploaded_scene`, `scan_frame` (with the
//! per-session identity cache), `scan_scene_batch`, `_scan_prepared_scene`,
//! `_batch_scene_printings` + `_retro_footer_pass`, the scene-batch subset of
//! `scan_image`, and the `identify_exact_printing` fallback.

use super::detect::{self, Cand, Gray};
use super::num::{py_round, Hist};
use super::printings::{
    footer_numbers_padded, normalize_collector, retro_line_number, retro_total, Printings,
};
use crate::poison::LockExt;
use crate::scan_ocr::names::{norm_name, Oracle};
use crate::scan_ocr::pil::Rgb;
use crate::scan_ocr::{self, Title};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub const AUTO_SHARP_FLOOR: f64 = 30.0;
pub const SCAN_DEADLINE_S: f64 = 0.90;
pub const MAX_IMAGE_PIXELS: usize = 50_000_000;
pub const OCR_BACKEND: &str = "rapidocr-ppocrv6";

pub type Recognize<'a> = &'a dyn Fn(&[Rgb]) -> Result<Vec<(String, f64)>, String>;
/// One-image OCR call: `_OCR_ENGINE(img, use_det=False, ...)` (no channel conversion).
pub type RecCall<'a> = &'a dyn Fn(&Rgb) -> Result<(String, f64), String>;

pub struct Ctx<'a> {
    pub oracle: &'a Oracle,
    pub printings: &'a Printings,
    /// `_recognize_scene_strips` minus the BGR swap (RGB strips in).
    pub rec: Recognize<'a>,
    pub rec_call: RecCall<'a>,
    pub history: &'a std::sync::Mutex<History>,
}

fn env(k: &str, d: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| d.to_string())
}

fn ms(since: Instant) -> i64 {
    ms_of(since.elapsed())
}

/// Truncated int milliseconds of an elapsed `Duration` (the scene pipeline
/// reports stage timings the way Python did).
fn ms_of(d: Duration) -> i64 {
    (d.as_secs_f64() * 1000.0) as i64
}

/// `later - earlier` in truncated int ms via `checked_sub`
/// (`clippy::unchecked_time_subtraction`); a backwards monotonic clock
/// (impossible for `Instant` pairings) would report 0.
fn ms_between(later: Duration, earlier: Duration) -> i64 {
    ms_of(later.checked_sub(earlier).unwrap_or_default())
}

fn recognize_rgb(ctx: &Ctx<'_>, strips: &[Rgb]) -> Result<Vec<(String, f64)>, String> {
    if strips.is_empty() {
        return Ok(vec![]);
    }
    let bgr: Vec<Rgb> = strips.iter().map(Rgb::swap_rb).collect();
    (ctx.rec)(&bgr)
}

/// Decode bytes (JPEG/WebP/PNG) to RGB, PIL error wording preserved.
///
/// # Errors
///
/// The truncated-file and unknown-format messages clients see, and the
/// over-50-megapixel rejection.
pub fn decode(raw: &[u8]) -> Result<Rgb, String> {
    // PIL's wording for the two decoder failures clients actually see
    let r = crate::cvscan::decode_rgb(raw).map_err(|e| {
        if e.contains("Not enough bytes") || e.contains("Premature end") || e.contains("truncated")
        {
            "Truncated File Read".to_string()
        } else if e.contains("could not be determined") {
            "cannot identify image file".to_string()
        } else {
            e
        }
    })?;
    if r.w * r.h > MAX_IMAGE_PIXELS {
        return Err("image exceeds 50 megapixels".into());
    }
    Ok(Rgb {
        w: r.w,
        h: r.h,
        px: r.px,
    })
}

fn crop(img: &Rgb, x: i64, y: i64, w: i64, h: i64) -> Rgb {
    img.crop(x, y, x + w, y + h)
}

// ------------------------------------------------------------ detection

/// `_scene_signature(image)` — 12x8 LANCZOS art grid, float32 math.
pub fn scene_signature(card: &Rgb) -> Vec<i64> {
    let (w, h) = (card.w as f64, card.h as f64);
    let art = card.crop(
        (0.08 * w) as i64,
        (0.14 * h) as i64,
        (0.92 * w) as i64,
        (0.58 * h) as i64,
    );
    let grid = art.resize_lanczos(12, 8);
    let mut vals: Vec<f32> = grid.px.iter().map(|&p| f32::from(p)).collect();
    let mean = super::num::pairwise_sum_f32(&vals) / vals.len() as f32;
    for d in &mut vals {
        *d -= mean;
    }
    // np.linalg.norm(float32) → sdot; accumulated in f64 then cast (≤1 ulp)
    let sq: f64 = vals.iter().map(|&d| f64::from(d) * f64::from(d)).sum();
    let norm = (sq as f32).sqrt();
    if f64::from(norm) <= 1e-9 {
        return vec![];
    }
    let scale = (1000.0f64 / f64::from(norm)) as f32;
    vals.iter()
        .map(|&d| (d * scale).round_ties_even() as i64)
        .collect()
}

pub struct Detection {
    pub frame: (usize, usize),
    pub candidates: Vec<Map<String, Value>>,
    pub images: Vec<Rgb>,
    pub prepare_ms: i64,
    pub detect_ms: i64,
    pub total_ms: i64,
}

/// Whether detection also keeps the warped candidate crops alongside the
/// assessed metadata (enum over the former `keep_images: bool`, SB011).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepImages {
    /// Keep the crops (`scan_frame` batches them for identity OCR).
    Yes,
    /// Metadata only (`/api/detect-cards` discards the crops).
    No,
}

/// FOLLOW-UP: temporary `From<bool>` bridge so the out-of-lane callers
/// (`scan_engine/mod.rs`'s detect route and the two golden-test callers) keep
/// compiling; move them to `KeepImages::{Yes, No}` and delete this impl
/// (docs/RUST-STANDARDS.md enum-over-bool, same pattern as `scry_jobs::Force`).
impl From<bool> for KeepImages {
    fn from(v: bool) -> Self {
        if v {
            KeepImages::Yes
        } else {
            KeepImages::No
        }
    }
}

/// `detect_uploaded_scene(raw, keep_images)`.
pub fn detect_uploaded_scene(
    raw: &[u8],
    keep_images: impl Into<KeepImages>,
) -> Result<Detection, String> {
    let started = Instant::now();
    let image = decode(raw)?;
    let prepared = started.elapsed();
    let gray = Gray::pil_of(&image);
    let cands: Vec<Cand> = detect::scene_candidates(&image, &gray);
    let detected = started.elapsed();
    let (iw, ih) = (image.w as i64, image.h as i64);
    let keep = keep_images.into();
    let mut assessed = vec![];
    let mut kept = vec![];
    for (i, c) in cands.into_iter().enumerate() {
        let (m, card) = assess_candidate(&image, i + 1, &c, iw, ih)?;
        assessed.push(m);
        if keep == KeepImages::Yes {
            kept.push(card);
        }
    }
    Ok(Detection {
        frame: (image.w, image.h),
        candidates: assessed,
        images: kept,
        prepare_ms: ms_of(prepared),
        detect_ms: ms_between(detected, prepared),
        total_ms: ms(started),
    })
}

/// Assess one detector candidate: the client-facing metadata map plus the
/// warped card crop (`detect_uploaded_scene`'s per-candidate body).
fn assess_candidate(
    image: &Rgb,
    number: usize,
    cand: &Cand,
    iw: i64,
    ih: i64,
) -> Result<(Map<String, Value>, Rgb), String> {
    let [x0, y0, w0, h0] = cand.bx;
    let card = match &cand.quad {
        Some(qp) => detect::warp_card_quad(image, qp)?,
        None => crop(image, x0, y0, w0, h0),
    };
    let signals = card_signals(&card);
    let clipping = candidate_clipping(cand.quad.as_ref(), [x0, y0, w0, h0], iw, ih);
    let eligible = clipping == Clipping::Clear && signals.sharpness >= AUTO_SHARP_FLOOR;
    let warnings = candidate_warnings(clipping, &signals);
    let mut meta = cand.json.clone();
    meta.insert("number".into(), json!(number));
    meta.insert("eligible".into(), json!(eligible));
    meta.insert(
        "status".into(),
        json!(if eligible { "ready" } else { warnings[0] }),
    );
    meta.insert("warnings".into(), json!(warnings));
    meta.insert("sharpness".into(), json!(py_round(signals.sharpness, 2)));
    meta.insert(
        "title_contrast".into(),
        json!(py_round(signals.title_contrast, 1)),
    );
    meta.insert(
        "footer_contrast".into(),
        json!(py_round(signals.footer_contrast, 1)),
    );
    meta.insert(
        "title_glare".into(),
        json!(py_round(signals.title_glare, 3)),
    );
    meta.insert(
        "footer_glare".into(),
        json!(py_round(signals.footer_glare, 3)),
    );
    meta.insert("signature".into(), json!(scene_signature(&card)));
    Ok((meta, card))
}

/// Quality measurements of one warped candidate card (the title/footer
/// contrast, glare and sharpness block of `detect_uploaded_scene`).
struct CardSignals {
    sharpness: f64,
    title_contrast: f64,
    footer_contrast: f64,
    title_glare: f64,
    footer_glare: f64,
}

fn card_signals(card: &Rgb) -> CardSignals {
    let g = Gray::pil_of(card);
    let (cw, ch) = (card.w as f64, card.h as f64);
    let ty0 = (0.03 * ch) as i64;
    let tx0 = (0.03 * cw) as i64;
    let title = g.hist(
        ty0,
        (ty0 + 1).max((0.16 * ch) as i64),
        tx0,
        (tx0 + 1).max((0.90 * cw) as i64),
    );
    let fy0 = (0.85 * ch) as i64;
    let footer = g.hist(
        fy0,
        (fy0 + 1).max((0.99 * ch) as i64),
        0,
        1.max((0.60 * cw) as i64),
    );
    let sharpness = detect::box_sharpness(&g);
    let pc = |hist: &Hist| hist.pct(90.0) - hist.pct(10.0);
    let (title_contrast, footer_contrast) = (pc(&title), pc(&footer));
    let (title_glare, footer_glare) = (
        title.frac_where(|v| v > 250),
        footer.frac_where(|v| v > 250),
    );
    CardSignals {
        sharpness,
        title_contrast,
        footer_contrast,
        title_glare,
        footer_glare,
    }
}

/// Whether a candidate's geometry runs into the frame-edge band (enum over
/// the former `clipped: bool` threaded through assessment, SB011).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Clipping {
    /// Touches the edge band: the card border may be cut off.
    TouchesEdge,
    /// Fully inside the frame.
    Clear,
}

/// Whether the candidate touches the frame-edge band: quad corners when the
/// detector returned one, the axis box otherwise.
fn candidate_clipping(
    quad: Option<&[[f64; 2]; 4]>,
    [x0, y0, w0, h0]: [i64; 4],
    iw: i64,
    ih: i64,
) -> Clipping {
    let ex = detect::EDGE_BAND_MIN_PX.max((detect::EDGE_BAND_FRACTION * iw as f64) as i64);
    let ey = detect::EDGE_BAND_MIN_PX.max((detect::EDGE_BAND_FRACTION * ih as f64) as i64);
    let touches = match quad {
        Some(qp) => {
            let xs = qp.iter().map(|pt| pt[0]);
            let ys = qp.iter().map(|pt| pt[1]);
            xs.clone().fold(f64::INFINITY, f64::min) <= ex as f64
                || ys.clone().fold(f64::INFINITY, f64::min) <= ey as f64
                || xs.fold(f64::NEG_INFINITY, f64::max) >= (iw - ex) as f64
                || ys.fold(f64::NEG_INFINITY, f64::max) >= (ih - ey) as f64
        }
        None => x0 <= ex || y0 <= ey || x0 + w0 >= iw - ex || y0 + h0 >= ih - ey,
    };
    if touches {
        Clipping::TouchesEdge
    } else {
        Clipping::Clear
    }
}

/// The candidate's warning strings, in the client-visible order.
fn candidate_warnings(clipping: Clipping, s: &CardSignals) -> Vec<&'static str> {
    let mut warnings: Vec<&'static str> = vec![];
    if clipping == Clipping::TouchesEdge {
        warnings.push("touches frame edge");
    }
    if s.sharpness < AUTO_SHARP_FLOOR {
        warnings.push("too blurry");
    }
    if s.title_contrast < 35.0 {
        warnings.push("title has low contrast");
    }
    if s.footer_contrast < 35.0 {
        warnings.push("footer has low contrast");
    }
    if s.title_glare > 0.55 {
        warnings.push("title glare");
    }
    if s.footer_glare > 0.55 {
        warnings.push("footer glare");
    }
    warnings
}

pub fn detection_json(d: &Detection) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("ok".into(), json!(true));
    m.insert(
        "frame".into(),
        json!({"width": d.frame.0, "height": d.frame.1}),
    );
    m.insert(
        "candidates".into(),
        Value::Array(d.candidates.iter().cloned().map(Value::Object).collect()),
    );
    m.insert(
        "timings".into(),
        json!({"prepare_ms": d.prepare_ms, "detect_ms": d.detect_ms, "total_ms": d.total_ms}),
    );
    m
}

// ------------------------------------------------------------ printings

type Evidence = Map<String, Value>;
/// Per-card printing hint from `_batch_scene_printings` (`None` = unresolved).
type HintList = Vec<Option<Map<String, Value>>>;
/// A footer-strip crop region: `(x0, x1, y0, y1, resize_height)`.
type FooterVariant = (f64, f64, f64, f64, usize);

fn ev_resolved(set: Value, num: &Value, by: &str) -> Evidence {
    let mut e = Map::new();
    e.insert("collector".into(), json!([]));
    e.insert("set".into(), json!([]));
    e.insert("set_code".into(), set);
    e.insert(
        "collector_number".into(),
        json!(normalize_collector(&py_str(num))),
    );
    e.insert("resolved_by".into(), json!(by));
    e
}

fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(), // `str(value or "")`
        o => o.to_string(),
    }
}

fn strip(img: &Rgb, v: FooterVariant) -> Option<Rgb> {
    scan_ocr::title_strip_in(
        img,
        &scan_ocr::TitleStrip {
            x0: v.0,
            x1: v.1,
            y0: v.2,
            y1: v.3,
            target_h: v.4,
        },
    )
}

fn rows(k: &str, d: &str) -> Vec<f64> {
    env(k, d)
        .split(',')
        .filter(|v| !v.is_empty())
        .filter_map(|v| v.trim().parse().ok())
        .collect()
}

/// `_batch_scene_printings(images, titles)` → (hints, evidence).
///
/// # Errors
///
/// Any OCR-backend failure from the footer-strip recognition calls.
pub fn batch_scene_printings(
    ctx: &Ctx<'_>,
    images: &[Rgb],
    titles: &[Title],
) -> Result<(HintList, Vec<Evidence>), String> {
    let p = ctx.printings;
    let (mut hints, mut evidence, unresolved) = resolve_unique_printings(p, titles, images.len());
    if unresolved.is_empty() {
        return Ok((hints, evidence));
    }
    let cfg = FooterSweepConfig::from_env(p, images, titles);
    let mut sweep = FooterSweep::new(images.len(), unresolved);
    sweep_footer_stages(ctx, &cfg, &mut hints, &mut evidence, &mut sweep)?;
    sweep
        .pending
        .retain(|&o| !evidence[o].contains_key("choices"));
    if !sweep.pending.is_empty() && cfg.stages.len() < 2 {
        retro_footer_pass(
            ctx,
            images,
            titles,
            &sweep.pending,
            &mut RetroPass {
                raws: &mut sweep.raws,
                hints: &mut hints,
                evidence: &mut evidence,
                held: &mut sweep.held,
            },
        )?;
    }
    note_set_only_pending(&cfg, &sweep, &hints, &mut evidence);
    Ok((hints, evidence))
}

/// First pass: titles with a unique physical/printed printing get their hint
/// and resolved evidence up front; the rest stay unresolved for the sweep.
fn resolve_unique_printings(
    p: &Printings,
    titles: &[Title],
    n: usize,
) -> (HintList, Vec<Evidence>, Vec<usize>) {
    let mut hints: HintList = vec![None; n];
    let mut evidence: Vec<Evidence> = vec![Map::new(); n];
    let mut unresolved = vec![];
    for (i, t) in titles.iter().enumerate() {
        let Some(name) = &t.name else { continue };
        let (id, by) = match p.unique_title(name) {
            Some(id) => (Some(id), "unique physical printing"),
            None => (p.unique_ocr(t.raw.as_deref(), name), "unique printed title"),
        };
        match id {
            Some(id) => {
                let card = p.printing_face(id, name);
                evidence[i] = ev_resolved(
                    card.get("set").cloned().unwrap_or(Value::Null),
                    &card.get("num").cloned().unwrap_or(Value::Null),
                    by,
                );
                hints[i] = Some(card);
            }
            None => unresolved.push(i),
        }
    }
    (hints, evidence, unresolved)
}

/// One footer-OCR stage: the rows to scan plus whether it uses the wide x1.
struct FooterStagePlan {
    rows: Vec<f64>,
    wide: bool,
}

/// Read-only inputs of the footer-OCR stage sweep: the env-configured crop
/// geometry plus the batch's shared data.
struct FooterSweepConfig<'a> {
    printings: &'a Printings,
    images: &'a [Rgb],
    titles: &'a [Title],
    x1_sweep: f64,
    wide_x1: f64,
    stages: Vec<FooterStagePlan>,
}

impl<'a> FooterSweepConfig<'a> {
    /// Read the `CARDSCAN_FOOTER_*` / `CARDSCAN_WIDE_*` knobs (Python defaults).
    fn from_env(
        printings: &'a Printings,
        images: &'a [Rgb],
        titles: &'a [Title],
    ) -> FooterSweepConfig<'a> {
        let x1_sweep: f64 = env("CARDSCAN_FOOTER_X1", "0.22").parse().unwrap_or(0.22);
        let wide_rows = rows("CARDSCAN_WIDE_ROWS", "0.85,0.865,0.82,0.835");
        let wide_x1: f64 = env("CARDSCAN_WIDE_X1", "0.30").parse().unwrap_or(0.30);
        let mut stages: Vec<FooterStagePlan> = env(
            "CARDSCAN_FOOTER_STAGES",
            "0.90,0.92;0.88,0.94,0.86;0.76,0.78,0.80,0.82,0.84",
        )
        .split(';')
        .map(|s| FooterStagePlan {
            rows: s.split(',').filter_map(|v| v.trim().parse().ok()).collect(),
            wide: false,
        })
        .collect();
        if !wide_rows.is_empty() {
            stages.insert(
                1.min(stages.len()),
                FooterStagePlan {
                    rows: wide_rows,
                    wide: true,
                },
            );
        }
        FooterSweepConfig {
            printings,
            images,
            titles,
            x1_sweep,
            wide_x1,
            stages,
        }
    }
}

/// Mutable per-owner state threaded through the footer-OCR stage sweep.
struct FooterSweep {
    raws: Vec<Vec<String>>,
    held: HashMap<usize, Vec<String>>,
    pending: Vec<usize>,
}

impl FooterSweep {
    fn new(n: usize, pending: Vec<usize>) -> FooterSweep {
        FooterSweep {
            raws: vec![vec![]; n],
            held: HashMap::new(),
            pending,
        }
    }
}

/// The mutable per-owner accumulators `retro_footer_pass` updates.
struct RetroPass<'a> {
    raws: &'a mut [Vec<String>],
    hints: &'a mut HintList,
    evidence: &'a mut [Evidence],
    held: &'a mut HashMap<usize, Vec<String>>,
}

/// Sweep the footer stages until every owner resolves or the stages run out
/// (the `_batch_scene_printings` stage loop, stage two pre-empted by retro).
fn sweep_footer_stages(
    ctx: &Ctx<'_>,
    cfg: &FooterSweepConfig<'_>,
    hints: &mut HintList,
    evidence: &mut [Evidence],
    sweep: &mut FooterSweep,
) -> Result<(), String> {
    let FooterSweep {
        raws,
        held,
        pending,
    } = sweep;
    for (si, plan) in cfg.stages.iter().enumerate() {
        if pending.is_empty() {
            break;
        }
        let x1 = if plan.wide { cfg.wide_x1 } else { cfg.x1_sweep };
        pending.retain(|&o| !evidence[o].contains_key("choices"));
        if pending.is_empty() {
            break;
        }
        if si == 1 {
            retro_footer_pass(
                ctx,
                cfg.images,
                cfg.titles,
                pending,
                &mut RetroPass {
                    raws,
                    hints,
                    evidence,
                    held,
                },
            )?;
            pending.retain(|&o| hints[o].is_none() && !evidence[o].contains_key("choices"));
            if pending.is_empty() {
                break;
            }
        }
        let (mut strips, mut owners) = (vec![], vec![]);
        for &o in &*pending {
            for &y0 in &plan.rows {
                if let Some(s) = strip(&cfg.images[o], (0.0, x1, y0, (y0 + 0.025).min(0.99), 160)) {
                    strips.push(s);
                    owners.push(o);
                }
            }
        }
        let out = recognize_rgb(ctx, &strips)?;
        for (&o, (raw, conf)) in owners.iter().zip(out) {
            if !raw.is_empty() && conf >= 0.45 {
                raws[o].push(raw);
            }
        }
        let stage = FooterStage {
            printings: cfg.printings,
            titles: cfg.titles,
            raws,
            held,
        };
        let mut still = vec![];
        for &o in &*pending {
            if !stage.resolve_owner(o, evidence, hints) {
                still.push(o);
            }
        }
        *pending = still;
    }
    Ok(())
}

/// The still-pending owners that resolved to nothing get the set-only note.
fn note_set_only_pending(
    cfg: &FooterSweepConfig<'_>,
    sweep: &FooterSweep,
    hints: &HintList,
    evidence: &mut [Evidence],
) {
    for &o in &sweep.pending {
        if hints[o].is_none() && !evidence[o].contains_key("choices") {
            note_set_only(
                cfg.printings,
                &cfg.titles[o].name.clone().unwrap_or_default(),
                &sweep.raws[o],
                &mut evidence[o],
            );
        }
    }
}

fn tentative_json(p: &Printings, id: super::printings::Pid) -> Value {
    let raw = p.dict(id);
    json!({"tentative": true, "set_code": raw.get("set").cloned().unwrap_or(Value::Null),
           "collector_number": normalize_collector(&py_str(raw.get("num").unwrap_or(&Value::Null)))})
}

/// A set code read with no collector digits is NOT printing proof: record
/// the single in-set printing as a tentative, unresolved hint (no
/// `resolved_by`, no `hints` entry), never as `title+set+collector`.
fn note_set_only(p: &Printings, name: &str, raws: &[String], e: &mut Evidence) {
    let tn = norm_name(name);
    if let Some(g) = p.set_only_group(&tn, &p.footer_codes(raws)) {
        e.insert("set_only".into(), tentative_json(p, g[0]));
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Array(a) => !a.is_empty(),
        Value::String(s) => !s.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
    }
}

/// Read-only inputs of one footer-OCR stage, shared by every pending owner.
#[derive(Clone, Copy)]
struct FooterStage<'a> {
    printings: &'a Printings,
    titles: &'a [Title],
    raws: &'a [Vec<String>],
    held: &'a HashMap<usize, Vec<String>>,
}

impl FooterStage<'_> {
    /// One owner's footer resolution for this stage: rebuild `evidence[o]`
    /// from the raw OCR lines, record `choices` for an ambiguous group, or pin
    /// the unique printing into `hints[o]`. Returns false when the owner stays
    /// pending for the next stage.
    fn resolve_owner(&self, o: usize, evidence: &mut [Evidence], hints: &mut HintList) -> bool {
        let FooterStage {
            printings,
            titles,
            raws,
            held,
        } = *self;
        let name = titles[o].name.clone().unwrap_or_default();
        let tn = norm_name(&name);
        let numbers = footer_numbers_padded(&raws[o]);
        let codes = printings.footer_codes(&raws[o]);
        let mut group = printings.resolve_footer_group(&tn, &codes, &numbers);
        let mut fresh = Map::new();
        fresh.insert("collector".into(), json!(raws[o]));
        fresh.insert("set".into(), json!([]));
        for k in ["retro_extra", "retro_held"] {
            if let Some(v) = evidence[o].get(k).filter(|v| truthy(v)) {
                fresh.insert(k.into(), v.clone());
            }
        }
        evidence[o] = fresh;
        let held_nums = held.get(&o).cloned().unwrap_or_default();
        if let Some(g) = &group {
            if !held_nums.is_empty() && printings.strong_conflict(&tn, g[0], &raws[o], &held_nums) {
                group = None;
            }
        }
        if let Some(g) = &group {
            if g.len() > 1 {
                evidence[o].insert("choices".into(), printings.choice_evidence(g));
                return true;
            }
        }
        match group {
            Some(g) => {
                let card = printings.printing_face(g[0], &name);
                evidence[o].insert(
                    "set_code".into(),
                    card.get("set").cloned().unwrap_or(Value::Null),
                );
                evidence[o].insert(
                    "collector_number".into(),
                    json!(normalize_collector(&py_str(
                        card.get("num").unwrap_or(&Value::Null)
                    ))),
                );
                evidence[o].insert("resolved_by".into(), json!("title+set+collector"));
                hints[o] = Some(card);
                true
            }
            None => false,
        }
    }
}

fn retro_footer_pass(
    ctx: &Ctx<'_>,
    images: &[Rgb],
    titles: &[Title],
    pending: &[usize],
    pass: &mut RetroPass<'_>,
) -> Result<(), String> {
    let p = ctx.printings;
    let retro_rows = rows("CARDSCAN_RETRO_ROWS", "0.855,0.845,0.865,0.875");
    let x0: f64 = env("CARDSCAN_RETRO_X0", "0.35").parse().unwrap_or(0.35);
    let rh: usize = env("CARDSCAN_RETRO_H", "160").parse().unwrap_or(160);
    let (strips, owners, rws) = retro_strips(images, pending, &retro_rows, x0, rh);
    let out = recognize_rgb(ctx, &strips)?;
    let mut reads: HashMap<usize, RetroReads> = pending
        .iter()
        .map(|&o| (o, RetroReads::default()))
        .collect();
    for ((&o, &row), (raw, conf)) in owners.iter().zip(&rws).zip(out) {
        if raw.is_empty() || conf < 0.6 {
            continue;
        }
        if let Some(num) = retro_line_number(&raw) {
            let num = normalize_collector(&num);
            // INFALLIBLE: `reads` is seeded with every owner in `pending`, and owners come from retro_strips(pending).
            let r = reads.get_mut(&o).expect("owner seeded");
            let cur = *r.totals.get(&num).unwrap_or(&0);
            r.totals.insert(num.clone(), cur.max(retro_total(&raw)));
            let kept = pass.held.entry(o).or_default();
            if !kept.contains(&num) {
                kept.push(num);
            }
        }
        if row < 2 {
            pass.raws[o].push(raw);
        } else {
            // INFALLIBLE: seeded for every pending owner above.
            reads.get_mut(&o).expect("owner seeded").extra.push(raw);
        }
    }
    for &o in pending {
        finalize_retro_owner(p, titles, o, &reads, pass);
    }
    Ok(())
}

/// Per-owner retro readings: collector-number line totals and the extra lines
/// from the low (row >= 2) strips.
#[derive(Default)]
struct RetroReads {
    totals: indexmap::IndexMap<String, i64>,
    extra: Vec<String>,
}

/// Evidence rebuild + group resolution for one pending owner after the retro
/// strips were read (the `_retro_footer_pass` finalize loop).
fn finalize_retro_owner(
    p: &Printings,
    titles: &[Title],
    o: usize,
    reads: &HashMap<usize, RetroReads>,
    pass: &mut RetroPass<'_>,
) {
    let name = titles[o].name.clone().unwrap_or_default();
    let tn = norm_name(&name);
    let mut ev = Map::new();
    ev.insert("collector".into(), json!(pass.raws[o]));
    ev.insert("set".into(), json!([]));
    if !reads[&o].extra.is_empty() {
        ev.insert("retro_extra".into(), json!(reads[&o].extra));
    }
    let kept = pass.held.get(&o).cloned().unwrap_or_default();
    if !kept.is_empty() {
        ev.insert("retro_held".into(), json!(kept));
    }
    pass.evidence[o] = ev;
    let numbers: Vec<String> = reads[&o].totals.keys().cloned().collect();
    if numbers.is_empty() {
        return;
    }
    let mut group = p.resolve_footer_group(&tn, &[], &numbers);
    if let Some(g) = &group {
        let (_set, smax, pnum) = p.retro_set_max(g[0]);
        let total = *reads[&o].totals.get(&pnum).unwrap_or(&0);
        if total != 0 && smax < total {
            group = None;
        }
    }
    if let Some(g) = &group {
        if p.strong_conflict(&tn, g[0], &pass.raws[o], &kept) {
            group = None;
        }
    }
    if let Some(g) = &group {
        if g.len() > 1 {
            pass.evidence[o].insert("choices".into(), p.choice_evidence(g));
            return;
        }
    }
    let Some(g) = group else { return };
    let card = p.printing_face(g[0], &name);
    pass.evidence[o].insert(
        "set_code".into(),
        card.get("set").cloned().unwrap_or(Value::Null),
    );
    pass.evidence[o].insert(
        "collector_number".into(),
        json!(normalize_collector(&py_str(
            card.get("num").unwrap_or(&Value::Null)
        ))),
    );
    pass.evidence[o].insert("resolved_by".into(), json!("title+collector (retro frame)"));
    pass.hints[o] = Some(card);
}

/// Retro footer strips for each pending owner, with the strip's row index.
fn retro_strips(
    images: &[Rgb],
    pending: &[usize],
    retro_rows: &[f64],
    x0: f64,
    rh: usize,
) -> (Vec<Rgb>, Vec<usize>, Vec<usize>) {
    let (mut strips, mut owners, mut rws) = (vec![], vec![], vec![]);
    for &o in pending {
        for (row, &y0) in retro_rows.iter().enumerate() {
            if let Some(s) = strip(&images[o], (x0, 0.95, y0, (y0 + 0.025).min(0.99), rh)) {
                strips.push(s);
                owners.push(o);
                rws.push(row);
            }
        }
    }
    (strips, owners, rws)
}

const FOOTER_COLLECTOR_VARIANTS: [FooterVariant; 7] = [
    (0.00, 0.38, 0.85, 0.88, 96),
    (0.08, 0.48, 0.865, 0.895, 96),
    (0.00, 0.30, 0.88, 0.92, 96),
    (0.00, 0.45, 0.90, 0.94, 96),
    (0.00, 0.45, 0.92, 0.96, 96),
    (0.00, 0.45, 0.96, 1.00, 96),
    (0.00, 0.32, 0.86, 0.91, 96),
];
const FOOTER_SET_VARIANTS: [FooterVariant; 4] = [
    (0.00, 0.45, 0.90, 0.94, 96),
    (0.00, 0.48, 0.92, 0.97, 96),
    (0.08, 0.48, 0.88, 0.91, 96),
    (0.00, 0.48, 0.95, 0.985, 96),
];

/// `_recognize_footer_strips(crop, (variant,), skew)`. The PIL BICUBIC
/// `strip.rotate(skew)` for |skew| >= 0.75 is NOT ported (documented gap;
/// only reachable with `CARDSCAN_SCENE_FALLBACK=1`, off in production).
fn footer_strip_raws(ctx: &Ctx<'_>, img: &Rgb, v: FooterVariant) -> Result<Vec<String>, String> {
    let Some(s) = strip(img, v) else {
        return Ok(vec![]);
    };
    let (raw, conf) = (ctx.rec_call)(&s)?;
    Ok(if !raw.is_empty() && conf >= 0.55 {
        vec![raw]
    } else {
        vec![]
    })
}

/// `identify_exact_printing(crop, skew, title)` → `(card, footer_ocr)`.
fn identify_exact_printing(
    ctx: &Ctx<'_>,
    img: &Rgb,
    title: &str,
) -> Result<(Option<Map<String, Value>>, Evidence), String> {
    let p = ctx.printings;
    let tn = norm_name(title);
    let (mut col, mut set): (Vec<String>, Vec<String>) = (vec![], vec![]);
    let ev = |col: &Vec<String>, set: &Vec<String>| {
        let mut e = Map::new();
        e.insert("collector".into(), json!(col));
        e.insert("set".into(), json!(set));
        e
    };
    let variants: Vec<(bool, FooterVariant)> = FOOTER_COLLECTOR_VARIANTS
        .iter()
        .map(|v| (false, *v))
        .chain(FOOTER_SET_VARIANTS.iter().map(|v| (true, *v)))
        .collect();
    for (is_set, v) in variants {
        let r = footer_strip_raws(ctx, img, v)?;
        if is_set {
            set.extend(r)
        } else {
            col.extend(r)
        }
        let all: Vec<String> = col.iter().chain(set.iter()).cloned().collect();
        let codes = p.footer_codes(&all);
        let group = p.resolve_footer_group(&tn, &codes, &footer_numbers_padded(&all));
        if let Some(g) = group {
            if g.len() > 1 {
                let mut e = ev(&col, &set);
                e.insert("choices".into(), p.choice_evidence(&g));
                return Ok((None, e));
            }
            let card = p.printing_face(g[0], title);
            let mut e = ev(&col, &set);
            let raw = p.dict(g[0]);
            e.insert(
                "set_code".into(),
                raw.get("set").cloned().unwrap_or(Value::Null),
            );
            e.insert(
                "collector_number".into(),
                json!(normalize_collector(&py_str(
                    raw.get("num").unwrap_or(&Value::Null)
                ))),
            );
            return Ok((Some(card), e));
        }
    }
    let mut e = ev(&col, &set);
    let all: Vec<String> = col.iter().chain(set.iter()).cloned().collect();
    note_set_only(p, title, &all, &mut e);
    Ok((None, e))
}

// ------------------------------------------------------------ history

#[derive(Default)]
pub struct History {
    entries: Vec<Map<String, Value>>,
}

/// The printing fields one accepted card contributes to its `History` entry:
/// the match card's `image`, `set_name`, `rarity`, `id`, `set` and `num` JSON
/// values plus the visible name (params struct for `History::record`, SB010;
/// the former seven positional scanner arguments).
pub struct AcceptedCard<'a> {
    /// Identified display name (slug source for the entry id).
    pub name: &'a str,
    /// Card image URL/JSON.
    pub image: &'a Value,
    /// Printed set name.
    pub set_name: &'a Value,
    /// Card rarity.
    pub rarity: &'a Value,
    /// Scryfall printing id.
    pub scryfall_id: &'a Value,
    /// Set code.
    pub set_code: &'a Value,
    /// Collector number.
    pub collector_number: &'a Value,
}

impl History {
    /// `ScanHistory.record(...)` (in memory; Scrybox never reads it back).
    pub fn record(&mut self, card: &AcceptedCard<'_>) -> Option<(Map<String, Value>, bool)> {
        let AcceptedCard {
            name,
            image,
            set_name,
            rarity,
            scryfall_id,
            set_code,
            collector_number,
        } = *card;
        let (id, num) = (scryfall_id, collector_number);
        if name.is_empty() || !truthy(id) || !truthy(set_code) || !truthy(num) || !truthy(image) {
            return None;
        }
        let ts = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();
        let slug = {
            let lowered = name.to_lowercase();
            let mut slug = String::new();
            let mut dash = false;
            for c in lowered.chars() {
                if c.is_ascii_lowercase() || c.is_ascii_digit() {
                    slug.push(c);
                    dash = false;
                } else if !dash {
                    slug.push('-');
                    dash = true;
                }
            }
            slug.trim_matches('-').chars().take(50).collect::<String>()
        };
        let eid = format!("{slug}-{}-{}", py_str(set_code), py_str(num));
        if let Some(i) = self
            .entries
            .iter()
            .position(|c| c.get("scryfall_id") == Some(id))
        {
            let mut c = self.entries.remove(i);
            let count = c.get("count").and_then(Value::as_i64).unwrap_or(1) + 1;
            c.insert("count".into(), json!(count));
            c.insert("last_seen".into(), json!(ts));
            for (k, v) in [
                ("image", image),
                ("set", set_name),
                ("rarity", rarity),
                ("scryfall_id", id),
                ("set_code", set_code),
                ("collector_number", num),
            ] {
                if !v.is_null() {
                    c.insert(k.into(), v.clone());
                }
            }
            c.insert("id".into(), json!(eid));
            self.entries.insert(0, c.clone());
            return Some((c, false));
        }
        let mut c = Map::new();
        for (k, v) in [
            ("id", json!(eid)),
            ("name", json!(name)),
            ("image", image.clone()),
            ("set", set_name.clone()),
            ("set_code", set_code.clone()),
            ("collector_number", num.clone()),
            ("scryfall_id", id.clone()),
            ("rarity", rarity.clone()),
            ("count", json!(1)),
            ("first_seen", json!(ts)),
            ("last_seen", json!(ts)),
        ] {
            c.insert(k.into(), v);
        }
        self.entries.insert(0, c.clone());
        self.entries.truncate(5000);
        Some((c, true))
    }
}

// ------------------------------------------------------------ scan_image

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
    /// Skew-rectified card the footer strips are read from.
    ocr_crop: &'a Rgb,
    hint: Option<Map<String, Value>>,
    evidence: Evidence,
}

/// Resolve the card's exact printing: the batch-provided hint/evidence when
/// the footer pass already checked it, otherwise the unique-title /
/// unique-OCR / exact-footer path (the `checked` branch of the Python
/// `scan_image` scene-batch body).
fn resolve_scene_printing(
    ctx: &Ctx<'_>,
    req: ScenePrintingResolution<'_>,
) -> Result<(Option<Map<String, Value>>, Evidence), String> {
    if req.checked == PrintingChecked::ByBatch {
        return Ok((req.hint, req.evidence));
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
    let resolved = match ex {
        Some(card) => {
            let e = ev_resolved(
                card.get("set").cloned().unwrap_or(Value::Null),
                &card.get("num").cloned().unwrap_or(Value::Null),
                by,
            );
            (Some(card), e)
        }
        None if req.oracle_card => {
            let (c, mut e) = identify_exact_printing(ctx, req.ocr_crop, req.name)?;
            // visual matching runs only for source == "scene-card"
            if c.is_none() {
                e.insert("visual".into(), Value::Null);
            }
            // `footer_ocr["visual"] = visual_details` happens only when
            // visual_budget; for scene-batch it never runs → drop it again.
            e.remove("visual");
            (c, e)
        }
        None => (None, Map::new()),
    };
    Ok(resolved)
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
    skew: f64,
    rectified: bool,
    marks: StageMarks,
    t0: Instant,
}

/// Assemble the success payload of a matched scene-batch card: identify the
/// visible name, record the accepted card in the session history and build
/// the response (Python key order preserved).
///
/// # Errors
/// The accepted card lacks the fields a physical printing must carry.
fn scene_matched_payload(
    ctx: &Ctx<'_>,
    mut out: Map<String, Value>,
    req: SceneMatched<'_>,
) -> Result<Map<String, Value>, String> {
    let SceneMatched {
        exact: card,
        footer,
        name,
        raw_title,
        score,
        matched_via,
        bx,
        skew,
        rectified,
        marks,
        t0,
    } = req;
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
    let t_background = t0.elapsed();
    let g0 = |k: &str| card.get(k).cloned().unwrap_or(Value::Null);
    let accepted = AcceptedCard {
        name: &visible,
        image: &g0("image"),
        set_name: &g0("set_name"),
        rarity: &g0("rarity"),
        scryfall_id: &g0("id"),
        set_code: &g0("set"),
        collector_number: &g0("num"),
    };
    let rec = {
        // Recovery is intentional: history is in-memory only and never read
        // back, so a stale guard is safe to use after a recording panic.
        let mut history = ctx.history.guard();
        history.record(&accepted)
    };
    let Some((entry, is_new)) = rec else {
        return Err("history accepts exact physical printings only".into());
    };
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
    out.insert(
        "history".into(),
        json!({"entry": entry, "new": is_new, "recorded": true}),
    );
    out.insert("box".into(), json!(bx));
    out.insert("orientation".into(), json!(0));
    out.insert("skew".into(), json!(py_round(skew, 2)));
    out.insert("rectified".into(), json!(rectified));
    out.insert("sharpness".into(), json!(py_round(marks.sharpness, 2)));
    out.insert(
        "timings".into(),
        json!({"pick_ms": 0, "prepare_ms": ms_of(marks.ready), "detect_ms": ms_between(marks.detect, marks.ready), "crop_ms": ms_between(marks.crop, marks.detect),
               "ocr_ms": ms_between(marks.ocr, marks.ocr_start), "background_ms": ms_between(t_background, marks.crop), "record_ms": ms_between(t_record, t_background),
               "total_ms": ms_of(t_record)}),
    );
    Ok(out)
}

/// `scan_image(image, source="scene-batch", box_hint=(0,0,w,h), title_hint=..)`.
///
/// Takes the prepared card by value: the batch caller builds a temporary per
/// card, and printing resolution consumes `hint`/`evidence`, so the fields are
/// moved out up front rather than cloned for the retry step.
fn scan_image_scene(ctx: &Ctx<'_>, card: SceneCardScan<'_>) -> Result<Map<String, Value>, String> {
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
    let bx = [0, 0, image.w as i64, image.h as i64];
    let t_ready = t0.elapsed();
    let t_detect = t0.elapsed();
    let gray = Gray::pil_of(image);
    let sharpness = detect::box_sharpness(&gray);
    let skew = detect::estimate_card_skew(&gray);
    let t_crop = t0.elapsed();
    let (rect_img, rectified) = detect::rectify_rotated_card(image, skew);
    let ocr_crop = rect_img.as_ref().unwrap_or(image);
    let t_ocr_start = t0.elapsed();
    let oracle_card = !name.is_empty() && ctx.oracle.names.contains(name);
    let (exact, mut footer) = resolve_scene_printing(
        ctx,
        ScenePrintingResolution {
            checked,
            oracle_card,
            name,
            raw_title,
            ocr_crop,
            hint,
            evidence,
        },
    )?;
    let printing_exact = exact.is_some();
    let unresolved = oracle_card && exact.is_none();
    let t_ocr = t0.elapsed();
    let marks = StageMarks {
        ready: t_ready,
        detect: t_detect,
        crop: t_crop,
        ocr_start: t_ocr_start,
        ocr: t_ocr,
        sharpness,
    };
    let matched_via: Value = if printing_exact {
        match footer.get("resolved_by").filter(|v| truthy(v)) {
            Some(v) => v.clone(),
            None => json!("title+set+collector"),
        }
    } else {
        Value::Null
    };
    let deadline = t0.elapsed().as_secs_f64() > SCAN_DEADLINE_S;
    let mut out = Map::new();
    let matched = if name.is_empty() || deadline {
        None
    } else {
        exact
    };
    let Some(exact) = matched else {
        let err = scene_retry_error(
            RetryCause {
                deadline,
                unresolved,
            },
            &footer,
        );
        scene_retry_payload(
            SceneRetry {
                image,
                name,
                raw_title,
                score,
                marks,
                footer: &mut footer,
                err,
            },
            &mut out,
        );
        out.insert("timings".into(), json!({"pick_ms": 0, "prepare_ms": ms_of(marks.ready), "detect_ms": ms_between(marks.detect, marks.ready), "crop_ms": ms_between(marks.crop, marks.detect),
               "ocr_ms": ms_between(marks.ocr, marks.ocr_start), "total_ms": ms(t0)}));
        return Ok(out);
    };
    scene_matched_payload(
        ctx,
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
            rectified,
            marks,
            t0,
        },
    )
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
        let mut r = scan_image_scene(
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
        results.push(Value::Object(r));
    }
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
    use base64::Engine;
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
            if pts.iter().any(|p| {
                p[0] < 0.0 || p[1] < 0.0 || p[0] >= image.w as f64 || p[1] >= image.h as f64
            }) {
                return Err("invalid scene card quadrilateral".into());
            }
            detect::warp_card_quad(&image, &pts)?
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
            if x < 0
                || y < 0
                || w < 40
                || h < 60
                || x + w > image.w as i64
                || y + h > image.h as i64
            {
                return Err("invalid scene card box".into());
            }
            crop(&image, x, y, w, h)
        };
        prepared.push(img);
        let n = item
            .get("number")
            .filter(|v| truthy(v))
            .and_then(Value::as_f64)
            .map_or(numbers.len() as i64 + 1, |f| f as i64);
        numbers.push(n);
    }
    scan_prepared_scene(ctx, prepared, &numbers, started)
}

// ------------------------------------------------------------ scan_frame

pub struct IdentityEntry {
    signature: Vec<i64>,
    bx: Value,
    seen: f64,
    result: Map<String, Value>,
}

#[derive(Default)]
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

/// `scan_frame(raw, max_cards=8, session)`.
pub fn scan_frame(
    ctx: &Ctx<'_>,
    cache: &mut IdentityCache,
    raw: &[u8],
    session: Option<String>,
) -> Result<Map<String, Value>, String> {
    let started = Instant::now();
    if raw.is_empty() {
        // detect_uploaded_scene's {"ok": False, ...} has no candidates
        cache.set_session(session);
        let mut m = Map::new();
        m.insert("ok".into(), json!(true));
        m.insert("frame".into(), Value::Null);
        m.insert("candidates".into(), json!([]));
        m.insert("results".into(), json!([]));
        m.insert("timings".into(), json!({"detect_ms": 0, "read_ms": 0, "total_ms": 0, "read_cards": 0, "cached_cards": 0}));
        return Ok(m);
    }
    let det = detect_uploaded_scene(raw, true)?;
    let detected_i = Instant::now();
    let detected = now_s();
    let gap: f64 = env("CARDSCAN_IDENTITY_GAP_S", "2.5").parse().unwrap_or(2.5);
    cache.set_session(session.clone());
    cache.refresh(
        &det.candidates,
        &RefreshWindow {
            frame_w: det.frame.0 as f64,
            frame_h: det.frame.1 as f64,
            now: detected,
            gap_s: gap,
        },
    );
    let (todo, numbers, cached) = split_candidate_cache(cache, &det.candidates, &det.images);
    let read_cards = todo.len();
    let batch = if todo.is_empty() {
        let mut m = Map::new();
        m.insert("ok".into(), json!(true));
        m.insert("results".into(), json!([]));
        m.insert("timings".into(), json!({}));
        m
    } else {
        scan_prepared_scene(ctx, todo, &numbers, detected_i)?
    };
    let mut by_number: indexmap::IndexMap<Value, Value> = indexmap::IndexMap::new();
    for r in batch
        .get("results")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        by_number.insert(r.get("scene_number").cloned().unwrap_or(Value::Null), r);
    }
    cache_proven_results(
        cache,
        &det.candidates,
        &by_number,
        session.as_deref(),
        detected,
    );
    let mut results: Vec<Value> = by_number.into_values().collect();
    results.extend(cached.values().cloned());
    let mut timings = Map::new();
    timings.insert(
        "detect_ms".into(),
        json!(ms_of(detected_i.saturating_duration_since(started))),
    );
    timings.insert("read_ms".into(), json!(ms(detected_i)));
    timings.insert("total_ms".into(), json!(ms(started)));
    timings.insert("read_cards".into(), json!(read_cards));
    timings.insert("cached_cards".into(), json!(cached.len()));
    if let Some(Value::Object(t)) = batch.get("timings") {
        for (k, v) in t {
            timings.insert(format!("batch_{k}"), v.clone());
        }
    }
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
