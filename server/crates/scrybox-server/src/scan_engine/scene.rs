//! cardscan scene pipeline: `detect_uploaded_scene`, `scan_frame` (with the
//! per-session identity cache), `scan_scene_batch`, `_scan_prepared_scene`,
//! `_batch_scene_printings` + `_retro_footer_pass`, the scene-batch subset of
//! `scan_image`, and the `identify_exact_printing` fallback.

use super::detect::{self, Cand, Gray};
use super::num::{py_round, Hist};
use super::printings::{
    footer_numbers_padded, normalize_collector, retro_line_number, retro_total, Printings,
    EXACT_FOOTER_LABEL,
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
    /// #178: raised when the requester is gone. OCR checkpoints poll it via
    /// the recognizers; the batch commit point (`scan_prepared_scene`)
    /// checks it before any history write.
    pub cancel: &'a super::cancel::CancelFlag,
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
    normalized_grid(&art, 12, 8)
}

/// Title/footer fingerprint of a warped card (#214): the title band and the
/// footer band as two 32x4 LANCZOS grids, each normalised like
/// `scene_signature`. A band with zero variance across its RGB samples
/// yields an empty half, which never proves a match. A visual fingerprint,
/// not proof that text was readable.
pub fn strip_signature(card: &Rgb) -> [Vec<i64>; 2] {
    let (w, h) = (card.w as f64, card.h as f64);
    let band = |x0: f64, y0: f64, x1: f64, y1: f64| {
        let strip = card.crop(
            (x0 * w) as i64,
            (y0 * h) as i64,
            (x1 * w) as i64,
            (y1 * h) as i64,
        );
        normalized_grid(&strip, 32, 4)
    };
    [band(0.03, 0.03, 0.90, 0.11), band(0.03, 0.89, 0.60, 0.97)]
}

/// LANCZOS-resize `region` to `gw`x`gh`, mean-centre and scale to norm 1000
/// (float32 math); empty when the region is flat.
fn normalized_grid(region: &Rgb, gw: usize, gh: usize) -> Vec<i64> {
    let grid = region.resize_lanczos(gw, gh);
    let mut vals: Vec<f32> = grid.px.iter().map(|&p| f32::from(p)).collect();
    if vals.is_empty() {
        return vec![];
    }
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
    let cands: Vec<Cand> = detect::scene_candidates(&image, &gray)?;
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
            pending.retain(|&o| {
                hints[o].is_none()
                    && !evidence[o].contains_key("choices")
                    && !evidence[o].contains_key("code_digits")
            });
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
        // #230: an answer only set-code digits prove stops unresolved.
        if group
            .as_ref()
            .is_some_and(|g| !printings.footer_proved_without_code_digits(&tn, &raws[o], g))
        {
            evidence[o].insert("code_digits".into(), json!(true));
            return true;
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
                evidence[o].insert(
                    "resolved_by".into(),
                    json!(printings.footer_label(g[0], &codes)),
                );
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
            r.lines.push(raw.clone());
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
    /// The reads that yielded a number (#230 proof check).
    lines: Vec<String>,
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
        // The first footer stage's credible set read still vetoes (#213).
        if p.strong_conflict(&tn, g[0], &pass.raws[o], &kept)
            || p.read_set_contradicts(&tn, g[0], &p.footer_codes(&pass.raws[o]))
        {
            group = None;
        }
    }
    // #230: copyright-line numbers inside a set code still veto, never prove.
    if group
        .as_ref()
        .is_some_and(|g| !p.retro_proved_without_code_digits(&tn, &reads[&o].lines, g))
    {
        pass.evidence[o].insert("code_digits".into(), json!(true));
        return;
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
            set.extend(r);
        } else {
            col.extend(r);
        }
        let all: Vec<String> = col.iter().chain(set.iter()).cloned().collect();
        let codes = p.footer_codes(&all);
        let group = p.resolve_footer_group(&tn, &codes, &footer_numbers_padded(&all));
        if let Some(g) = group {
            // #230: an answer only set-code digits prove stops unresolved.
            if !p.footer_proved_without_code_digits(&tn, &all, &g) {
                let mut e = ev(&col, &set);
                e.insert("code_digits".into(), json!(true));
                return Ok((None, e));
            }
            if g.len() > 1 {
                let mut e = ev(&col, &set);
                e.insert("choices".into(), p.choice_evidence(&g));
                return Ok((None, e));
            }
            let card = p.printing_face(g[0], title);
            let mut e = ev(&col, &set);
            // Only a number-only match differs from `matched_via_of`'s
            // title+set+collector default (#213).
            let label = p.footer_label(g[0], &codes);
            if label != EXACT_FOOTER_LABEL {
                e.insert("resolved_by".into(), json!(label));
            }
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
    /// Whether [`History::record`] would accept `card` (exact physical
    /// printing fields present). Pure, so callers can validate before the
    /// write is committed.
    #[must_use]
    pub fn accepts(card: &AcceptedCard<'_>) -> bool {
        !card.name.is_empty()
            && truthy(card.scryfall_id)
            && truthy(card.set_code)
            && truthy(card.collector_number)
            && truthy(card.image)
    }

    /// `ScanHistory.record(...)` (in memory; Scrybox never reads it back).
    pub fn record(&mut self, card: &AcceptedCard<'_>) -> Option<(Map<String, Value>, bool)> {
        self.record_at(card, &Self::now_ts())
    }

    /// The `first_seen`/`last_seen` stamp format `record` uses.
    #[must_use]
    pub fn now_ts() -> String {
        chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string()
    }

    /// [`History::record`] with a caller-sampled timestamp (the batch
    /// commit stages writes but keeps each card's acceptance time).
    pub fn record_at(
        &mut self,
        card: &AcceptedCard<'_>,
        ts: &str,
    ) -> Option<(Map<String, Value>, bool)> {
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
        if !Self::accepts(card) {
            return None;
        }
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

mod card;
mod frame;

pub use card::{scan_prepared_scene, scan_scene_batch};
pub use frame::{scan_frame, IdentityCache, IdentityEntry};
