//! cardscan card detection (`detect_card_bbox(all_candidates=True)`, the
//! rotated / closed-face / border / chroma / edge scene candidates, the
//! merge), `_warp_card_quad`, `box_sharpness`, `estimate_card_skew` and
//! `rectify_rotated_card`, on the real `OpenCV` (opencv crate, static 4.10 +
//! `IPP-ICV`, same algorithms as the sidecar's cv2 5.0).
//!
//! `NumPy` float32 arithmetic is reproduced op-for-op (NEP 50: Python floats
//! are weak, so `0.015 * float32_array` stays float32).

use super::num::{np_round1_f32, py_round, py_round_int, Hist};
use crate::scan_ocr::pil::Rgb;
use opencv::core::{self as cvc, Mat, Point, Point2f, Scalar, Size, Vector};
// The members of the `opencv::prelude` glob this module uses (SB006): the
// Mat trait family behind `at_2d`, `data_bytes`, `reshape` and `try_clone`
// (the `new_rows_cols_*` constructors are inherent `Mat` methods).
use opencv::imgproc;
use opencv::prelude::{MatTraitConst, MatTraitConstManual};
use serde_json::{json, Map, Value};

pub const CARD_AR: f64 = 0.716;
const HOLE_BRIGHT: u8 = 140;
const DETECT_MAX_DIM: usize = 960;
/// Fraction of each frame dimension that forms the frame-edge band
/// `detect_uploaded_scene` rejects (`touches frame edge`).
pub const EDGE_BAND_FRACTION: f64 = 0.01;
/// Minimum width, in pixels, of the frame-edge band.
pub const EDGE_BAND_MIN_PX: i64 = 2;
/// Candidate cap of `_merge_scene_candidates` and the bbox dedup pass.
const MAX_SCENE_CANDIDATES: usize = 8;

/// Grayscale plane (row-major u8).
#[derive(Clone)]
pub struct Gray {
    /// Width in pixels.
    pub w: usize,
    /// Height in pixels.
    pub h: usize,
    /// Row-major luminance plane, `h * w` bytes.
    pub px: Vec<u8>,
}

impl Gray {
    /// `ImageOps.grayscale` (Pillow L24: 19595/38470/7471, +0x8000 >> 16).
    pub fn pil_of(img: &Rgb) -> Gray {
        let px = img
            .px
            .as_chunks::<3>()
            .0
            .iter()
            .map(|p| {
                ((u32::from(p[0]) * 19595
                    + u32::from(p[1]) * 38470
                    + u32::from(p[2]) * 7471
                    + 0x8000)
                    >> 16) as u8
            })
            .collect();
        Gray {
            w: img.w,
            h: img.h,
            px,
        }
    }
    /// Pixel at `(x, y)`; all callers derive coordinates from `w`/`h`.
    ///
    /// # Panics
    ///
    /// Panics if `(x, y)` is outside the image bounds.
    pub fn at(&self, x: usize, y: usize) -> u8 {
        self.px[y * self.w + x]
    }
    /// `g[::step, ::step]`.
    #[must_use]
    pub fn stride(&self, step: usize) -> Gray {
        let (w, h) = (self.w.div_ceil(step), self.h.div_ceil(step));
        let mut px = Vec::with_capacity(w * h);
        for y in (0..self.h).step_by(step) {
            for x in (0..self.w).step_by(step) {
                px.push(self.at(x, y));
            }
        }
        Gray { w, h, px }
    }
    /// numpy slice `g[y0:y1, x0:x1]` with Python clipping (non-negative ints).
    pub fn hist(&self, y0: i64, y1: i64, x0: i64, x1: i64) -> Hist {
        let c = |v: i64, m: usize| v.clamp(0, m as i64) as usize;
        let (y0, y1, x0, x1) = (c(y0, self.h), c(y1, self.h), c(x0, self.w), c(x1, self.w));
        let mut h = Hist::new();
        for y in y0..y1.max(y0) {
            for x in x0..x1.max(x0) {
                h.add(self.at(x, y));
            }
        }
        h
    }
    fn mat(&self) -> Mat {
        mat_from(&self.px, self.h, self.w, 1)
    }
}

/// Wrap a row-major `pixels` buffer as a `ch`-channel `Mat` (the `OpenCV`
/// stand-in for a numpy array view + copy).
///
/// # Panics
///
/// Panics if `OpenCV` cannot allocate or wrap the buffer (OOM, or a `pixels`
/// length inconsistent with `rows * cols * ch`).
#[must_use]
pub fn mat_from(pixels: &[u8], rows: usize, cols: usize, ch: usize) -> Mat {
    // INFALLIBLE: callers pass pixels of exactly rows*cols*ch bytes (see # Panics); OpenCV otherwise fails only on OOM.
    let m = Mat::new_rows_cols_with_data(rows as i32, (cols * ch) as i32, pixels).expect("mat");
    m.reshape(ch as i32, rows as i32)
        .expect("reshape")
        .try_clone()
        .expect("clone")
}

fn mat_bytes(m: &Mat) -> Vec<u8> {
    // INFALLIBLE: cloning a valid Mat and reading a continuous clone's bytes only fails on OOM.
    let m = m.try_clone().expect("mat clone");
    m.data_bytes().expect("bytes").to_vec()
}

fn mask_mat(g: &Gray, f: impl Fn(u8) -> bool, on: u8) -> Mat {
    let px: Vec<u8> = g.px.iter().map(|&v| if f(v) { on } else { 0 }).collect();
    mat_from(&px, g.h, g.w, 1)
}

fn ones(k: i32) -> Mat {
    // INFALLIBLE: small constant-type kernel allocation; fails only on OOM.
    Mat::new_rows_cols_with_default(k, k, cvc::CV_8UC1, Scalar::all(1.0)).expect("ones kernel")
}

fn morph(src: &Mat, op: i32, kernel: &Mat, iterations: i32) -> Mat {
    let mut dst = Mat::default();
    // INFALLIBLE: constant lookup; OpenCV only errors here on OOM.
    let border = imgproc::morphology_default_border_value().expect("default border value");
    // INFALLIBLE: OpenCV only errors on OOM or a malformed Mat; inputs are
    // internally built Mats of consistent shape/type.
    imgproc::morphology_ex(
        src,
        &mut dst,
        op,
        kernel,
        Point::new(-1, -1),
        iterations,
        cvc::BORDER_CONSTANT,
        border,
    )
    .expect("morphology_ex");
    dst
}

fn contours(mask: &Mat, mode: i32) -> Vector<Vector<Point>> {
    let mut cs: Vector<Vector<Point>> = Vector::new();
    // INFALLIBLE: OpenCV only errors here on OOM or a malformed Mat; inputs are internally built Mats of consistent shape/type.
    imgproc::find_contours(
        mask,
        &mut cs,
        mode,
        imgproc::CHAIN_APPROX_SIMPLE,
        Point::new(0, 0),
    )
    .expect("find_contours");
    cs
}

struct RRect {
    cx: f32,
    cy: f32,
    w: f32,
    h: f32,
    angle: f32,
    raw: cvc::RotatedRect,
}

/// `cv2.minAreaRect` with `OpenCV` 5.0's (w, h, angle) convention.
///
/// 4.x reports width = `|out[1]|`, height = `|out[2]|`, angle = `atan2(out1.y,`
/// `out1.x)` in (-180, 180]; 5.0 (`geometry/rotcalipers.cpp`) reports width =
/// `|out[2]|`, height = `|out[1]|`, angle = `-atan2(out1.x, out1.y)` in [-90, 0),
/// except out1 = (0, +y) → sizes unswapped, angle -90. Same calipers, same
/// rectangle (box points are identical), so the 5.0 triple is rebuilt from
/// the 4.10 one; `raw` stays 4.10 for `boxPoints`.
fn min_area_rect(c: &Vector<Point>) -> RRect {
    // INFALLIBLE: OpenCV only errors here on OOM or a malformed Mat; inputs are internally built Mats of consistent shape/type.
    let r = imgproc::min_area_rect(c).expect("min_area_rect");
    let (w4, h4, a4) = (r.size.width, r.size.height, r.angle);
    // The 90.0 is OpenCV's angle sentinel and the zeros are the exact
    // "empty rect" values; both must compare exactly (Python port).
    #[expect(
        clippy::float_cmp,
        reason = "exact OpenCV angle/empty-rect sentinels from the cv5 port"
    )]
    let (w, h, angle) = if a4 == 90.0 || (w4 == 0.0 && h4 == 0.0) {
        (w4, h4, -90.0f32)
    } else {
        let rad = f64::from(a4).to_radians();
        let (x, y) = (rad.cos(), rad.sin());
        (
            h4,
            w4,
            ((-(x.atan2(y))) * 180.0 / std::f64::consts::PI) as f32,
        )
    };
    RRect {
        cx: r.center.x,
        cy: r.center.y,
        w,
        h,
        angle,
        raw: r,
    }
}

fn box_points(r: &RRect) -> [[f32; 2]; 4] {
    let mut m = Mat::default();
    // INFALLIBLE: OpenCV only errors here on OOM or a malformed Mat; inputs are internally built Mats of consistent shape/type.
    imgproc::box_points(r.raw, &mut m).expect("box_points");
    let mut out = [[0f32; 2]; 4];
    for (i, o) in out.iter_mut().enumerate() {
        // INFALLIBLE: box_points yields a 4x2 CV_32F Mat; i < 4.
        o[0] = *m.at_2d::<f32>(i as i32, 0).expect("4x2 f32");
        o[1] = *m.at_2d::<f32>(i as i32, 1).expect("4x2 f32");
    }
    out
}

fn area(c: &Vector<Point>) -> f64 {
    // INFALLIBLE: OpenCV only errors here on OOM or a malformed Mat; inputs are internally built Mats of consistent shape/type.
    imgproc::contour_area(c, false).expect("contour_area")
}

pub type Quad = [[f32; 2]; 4];

fn sub(a: [f32; 2], b: [f32; 2]) -> [f32; 2] {
    [a[0] - b[0], a[1] - b[1]]
}

fn norm2(v: [f32; 2]) -> f32 {
    (v[0] * v[0] + v[1] * v[1]).sqrt()
}

fn argmin(v: &[f32; 4]) -> usize {
    let mut b = 0;
    for i in 1..4 {
        if v[i] < v[b] {
            b = i;
        }
    }
    b
}

fn argmax(v: &[f32; 4]) -> usize {
    let mut b = 0;
    for i in 1..4 {
        if v[i] > v[b] {
            b = i;
        }
    }
    b
}

/// `_order_card_quad(points)` (float32).
/// Rotate a quad to `tl, tr, br, bl` order, then to portrait orientation.
///
/// # Panics
///
/// The sort panics on NaN coordinates; quads come from finite contour math.
pub fn order_card_quad(p: &Quad) -> Quad {
    let sums: [f32; 4] = std::array::from_fn(|i| p[i][0] + p[i][1]);
    let diffs: [f32; 4] = std::array::from_fn(|i| p[i][1] - p[i][0]);
    let o = [
        p[argmin(&sums)],
        p[argmin(&diffs)],
        p[argmax(&sums)],
        p[argmax(&diffs)],
    ];
    let w = norm2(sub(o[1], o[0])).max(norm2(sub(o[2], o[3])));
    let h = norm2(sub(o[2], o[1])).max(norm2(sub(o[3], o[0])));
    if w > h {
        [o[3], o[0], o[1], o[2]]
    } else {
        o
    }
}

/// `_expand_card_quad(quad)` with the default side/top/bottom.
fn expand_card_quad(q: &Quad) -> Quad {
    expand_card_quad_by(q, 1.0)
}

/// `expand_card_quad` with its margins scaled by `k` (1.0 = the full
/// border-pass margins, 0.0 = the outline itself).
fn expand_card_quad_by(q: &Quad, k: f32) -> Quad {
    let (side, top, bottom) = (0.015f32 * k, 0.01f32 * k, 0.07f32 * k);
    let [tl, tr, br, bl] = order_card_quad(q);
    let te = sub(tr, tl);
    let be = sub(br, bl);
    let le = sub(bl, tl);
    let re = sub(br, tr);
    let f = |base: [f32; 2], s1: f32, e1: [f32; 2], s2: f32, e2: [f32; 2]| -> [f32; 2] {
        std::array::from_fn(|k| (base[k] + s1 * e1[k]) + s2 * e2[k])
    };
    [
        f(tl, -side, te, -top, le),
        f(tr, side, te, -top, re),
        f(br, side, be, bottom, re),
        f(bl, -side, be, bottom, le),
    ]
}

// NOTE: numpy evaluates `tl - side*e - top*l` as `(tl - (side*e)) - (top*l)`;
// `base + (-s)*e` is bit-identical to `base - s*e` in IEEE arithmetic.

fn scale(q: &Quad, step: usize) -> Quad {
    let s = step as f32;
    std::array::from_fn(|i| [q[i][0] * s, q[i][1] * s])
}

fn clip(q: &mut Quad, w: usize, h: usize) {
    for p in q.iter_mut() {
        p[0] = p[0].clamp(0.0, (w - 1) as f32);
        p[1] = p[1].clamp(0.0, (h - 1) as f32);
    }
}

fn quad_box(q: &Quad) -> [i64; 4] {
    let minx = q.iter().map(|p| p[0]).fold(f32::INFINITY, f32::min).floor() as i64;
    let miny = q.iter().map(|p| p[1]).fold(f32::INFINITY, f32::min).floor() as i64;
    let maxx = q
        .iter()
        .map(|p| p[0])
        .fold(f32::NEG_INFINITY, f32::max)
        .ceil() as i64;
    let maxy = q
        .iter()
        .map(|p| p[1])
        .fold(f32::NEG_INFINITY, f32::max)
        .ceil() as i64;
    [minx, miny, maxx - minx, maxy - miny]
}

fn out_of_frame(q: &Quad, w: usize, h: usize) -> bool {
    q.iter()
        .any(|p| p[0] < 0.0 || p[1] < 0.0 || p[0] >= w as f32 || p[1] >= h as f32)
}

/// One scene candidate: the JSON dict plus the numbers the merge reads.
#[derive(Clone, Debug)]
pub struct Cand {
    pub bx: [i64; 4],
    pub score: f64,
    /// The quad exactly as stored in the dict (what `_warp_card_quad` gets).
    pub quad: Option<[[f64; 2]; 4]>,
    pub json: Map<String, Value>,
}

impl Cand {
    fn area(&self) -> i64 {
        self.bx[2] * self.bx[3]
    }
}

fn quad_round_py(q: &Quad) -> [[f64; 2]; 4] {
    std::array::from_fn(|i| {
        [
            py_round(f64::from(q[i][0]), 1),
            py_round(f64::from(q[i][1]), 1),
        ]
    })
}

fn quad_round_np(q: &Quad) -> [[f64; 2]; 4] {
    std::array::from_fn(|i| [np_round1_f32(q[i][0]), np_round1_f32(q[i][1])])
}

/// Provenance of a scene candidate: the `"source"` + `"anchor"` string pair
/// stored on the candidate JSON (one struct because they always travel
/// together through [`cand`]).
#[derive(Clone, Copy)]
struct CandOrigin<'a> {
    source: &'a str,
    anchor: &'a str,
}

impl CandOrigin<'static> {
    const ROTATED: Self = Self {
        source: "rotated",
        anchor: "bright-face",
    };
    const CHROMA: Self = Self {
        source: "chroma",
        anchor: "saturated-face",
    };
    const CHROMA_ART: Self = Self {
        source: "chroma-art",
        anchor: "art-region",
    };
    const CLOSED_FACE: Self = Self {
        source: "closed-face",
        anchor: "complete-face",
    };
    // The border path builds its origin inline (dynamic source); this named
    // constant is only referenced from tests, hence not dead in cfg(test).
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "used only by the merge unit tests; production border path builds CandOrigin inline"
        )
    )]
    const ENCLOSING_BORDER: Self = Self {
        source: "border",
        anchor: "enclosing-border",
    };
}

fn cand(
    bx: [i64; 4],
    quad: Option<[[f64; 2]; 4]>,
    score: f64,
    origin: CandOrigin<'_>,
    rotation: Option<f64>,
) -> Cand {
    let mut m = Map::new();
    m.insert("box".into(), json!(bx));
    if let Some(q) = quad {
        m.insert(
            "quad".into(),
            json!(q.iter().map(|p| vec![p[0], p[1]]).collect::<Vec<_>>()),
        );
    }
    m.insert("score".into(), json!(score));
    m.insert("source".into(), json!(origin.source));
    m.insert("anchor".into(), json!(origin.anchor));
    if let Some(r) = rotation {
        m.insert("rotation".into(), json!(r));
    }
    Cand {
        bx,
        score,
        quad,
        json: m,
    }
}

fn step_of(w: usize, h: usize) -> usize {
    (w.max(h) as f64 / DETECT_MAX_DIM as f64).ceil().max(1.0) as usize
}

/// percentile-normalisation LUT (float64 math, astype(uint8) truncation).
fn norm_lut(low: f64, high: f64) -> [u8; 256] {
    std::array::from_fn(|i| ((i as f64 - low) * (255.0 / (high - low))).clamp(0.0, 255.0) as u8)
}

fn sort_desc(c: &mut [Cand]) {
    c.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.area().cmp(&a.area()))
    });
}

/// `(long_angle → correction)` used by rotated candidates and skew.
fn correction(rw: f32, rh: f32, angle: f32) -> f64 {
    let a = f64::from(angle);
    let long = if rw >= rh { a } else { a + 90.0 };
    if long < 0.0 {
        90.0 + long
    } else {
        long - 90.0
    }
}

fn rotated_scene_candidates(seg: &Gray, step: usize, fw: usize, fh: usize) -> Vec<Cand> {
    let frame_area = (seg.w * seg.h) as f64;
    let mask = morph(
        &mask_mat(seg, |v| v > HOLE_BRIGHT, 255),
        imgproc::MORPH_CLOSE,
        &ones(3),
        1,
    );
    let mut out = vec![];
    for c in contours(&mask, imgproc::RETR_LIST).iter() {
        let a = area(&c);
        let r = min_area_rect(&c);
        let (rw, rh) = (f64::from(r.w), f64::from(r.h));
        if rw.min(rh) <= 0.0 {
            continue;
        }
        let (short, long) = (rw.min(rh), rw.max(rh));
        let aspect = short / long;
        let rect_area = rw * rh;
        let fill = a / rect_area;
        let area_in_band = (0.03 * frame_area..=0.20 * frame_area).contains(&rect_area);
        if !(0.62..=0.82).contains(&aspect) || !area_in_band || fill < 0.70 {
            continue;
        }
        let corr = correction(r.w, r.h, r.angle);
        if corr.abs() < 15.0 || corr.abs() > 75.0 {
            continue;
        }
        let mut q = scale(&expand_card_quad(&box_points(&r)), step);
        clip(&mut q, fw, fh);
        out.push(cand(
            quad_box(&q),
            Some(quad_round_py(&q)),
            py_round(4.25 + 0.15 * fill.min(1.0), 3),
            CandOrigin::ROTATED,
            Some(py_round(corr, 1)),
        ));
    }
    out
}

fn chroma_scene_candidates(img: &Rgb) -> Vec<Cand> {
    let step = step_of(img.w, img.h);
    let (grid_w, grid_h) = (img.w.div_ceil(step), img.h.div_ceil(step));
    let mut px = Vec::with_capacity(grid_w * grid_h);
    for row_y in (0..img.h).step_by(step) {
        for col_x in (0..img.w).step_by(step) {
            let offset = (row_y * img.w + col_x) * 3;
            let (red, green, blue) = (
                i16::from(img.px[offset]),
                i16::from(img.px[offset + 1]),
                i16::from(img.px[offset + 2]),
            );
            px.push(if red > green + 15 && red > blue + 10 && red > 45 {
                255u8
            } else {
                0
            });
        }
    }
    let mask = morph(
        &mat_from(&px, grid_h, grid_w, 1),
        imgproc::MORPH_CLOSE,
        &ones(9),
        1,
    );
    let mask = morph(&mask, imgproc::MORPH_OPEN, &ones(3), 1);
    let frame_area = (grid_w * grid_h) as f64;
    let mut out = vec![];
    for c in contours(&mask, imgproc::RETR_EXTERNAL).iter() {
        let a = area(&c);
        let r = min_area_rect(&c);
        let (rw, rh) = (f64::from(r.w), f64::from(r.h));
        if rw.min(rh) <= 0.0 {
            continue;
        }
        let (short, long) = (rw.min(rh), rw.max(rh));
        let rect_area = rw * rh;
        let fill = a / rect_area;
        let rel = rect_area / frame_area;
        let aspect = short / long;
        let full_face =
            (0.62..=0.86).contains(&aspect) && (0.025..=0.10).contains(&rel) && fill >= 0.50;
        let art_anchor =
            (0.78..=0.92).contains(&aspect) && (0.018..0.028).contains(&rel) && fill >= 0.45;
        if !full_face && !art_anchor {
            continue;
        }
        let art = art_anchor && !full_face;
        let mut q: Quad = if art {
            let theta = (f64::from(r.angle) + 90.0).to_radians();
            let hz = [theta.cos() as f32, theta.sin() as f32];
            let vt = [(-theta.sin()) as f32, theta.cos() as f32];
            let card_w = long / 0.88;
            let card_h = card_w / CARD_AR;
            let k = (0.14 * card_h) as f32;
            let center = [r.cx + k * vt[0], r.cy + k * vt[1]];
            let (a5, b5) = ((0.5 * card_w) as f32, (0.5 * card_h) as f32);
            let pt = |sx: f32, sy: f32| -> [f32; 2] {
                std::array::from_fn(|i| (center[i] + sx * a5 * hz[i]) + sy * b5 * vt[i])
            };
            scale(
                &[pt(-1.0, -1.0), pt(1.0, -1.0), pt(1.0, 1.0), pt(-1.0, 1.0)],
                step,
            )
        } else {
            scale(&expand_card_quad(&box_points(&r)), step)
        };
        clip(&mut q, img.w, img.h);
        out.push(cand(
            quad_box(&q),
            Some(quad_round_py(&q)),
            py_round((if art { 4.36 } else { 4.28 }) + 0.12 * fill.min(1.0), 3),
            if art {
                CandOrigin::CHROMA_ART
            } else {
                CandOrigin::CHROMA
            },
            Some(py_round(f64::from(r.angle), 1)),
        ));
    }
    out
}

fn closed_face_scene_candidates(img: &Rgb, gray_full: &Gray) -> Vec<Cand> {
    let step = step_of(img.w, img.h);
    let gray = gray_full.stride(step);
    let hist = gray.hist(0, gray.h as i64, 0, gray.w as i64);
    let (low, high) = (hist.pct(2.0), hist.pct(98.0));
    if high - low < 20.0 {
        return vec![];
    }
    let lut = norm_lut(low, high);
    let normalized = Gray {
        w: gray.w,
        h: gray.h,
        px: gray.px.iter().map(|&v| lut[v as usize]).collect(),
    };
    let size = (gray.w * gray.h) as f64;
    let mut out = vec![];
    for t in [100u8, 125, 150] {
        let mask = morph(
            &mask_mat(&normalized, |v| v > t, 1),
            imgproc::MORPH_CLOSE,
            &ones(5),
            1,
        );
        for c in contours(&mask, imgproc::RETR_LIST).iter() {
            let r = min_area_rect(&c);
            let (w, h) = (f64::from(r.w), f64::from(r.h));
            if w.min(h) < 35.0 {
                continue;
            }
            let ar = w * h;
            let aspect = w.min(h) / w.max(h);
            let fill = area(&c) / ar;
            if !((0.66..=0.80).contains(&aspect)
                && fill >= 0.86
                && (0.012..=0.15).contains(&(ar / size)))
            {
                continue;
            }
            let q = scale(&expand_card_quad(&box_points(&r)), step);
            if out_of_frame(&q, img.w, img.h) {
                continue;
            }
            out.push(cand(
                quad_box(&q),
                Some(quad_round_np(&q)),
                py_round(4.5 + 0.1 * fill, 3),
                CandOrigin::CLOSED_FACE,
                None,
            ));
        }
    }
    out
}

fn border_scene_candidates(img: &Rgb, gray_full: &Gray) -> Vec<Cand> {
    let step = step_of(img.w, img.h);
    let gray = gray_full.stride(step);
    let size = (gray.w * gray.h) as f64;
    let mut out = vec![];
    let mut collect = |mask: &Mat, source: &str, min_fill: f64| {
        for contour in contours(mask, imgproc::RETR_LIST).iter() {
            let rotated = min_area_rect(&contour);
            let (w, h) = (f64::from(rotated.w), f64::from(rotated.h));
            if w.min(h) < 30.0 {
                continue;
            }
            let contour_area = area(&contour);
            let aspect = w.min(h) / w.max(h);
            let fill = contour_area / (w * h);
            if !((0.62..=0.82).contains(&aspect)
                && fill >= min_fill
                && (0.003..=0.25).contains(&(contour_area / size)))
            {
                continue;
            }
            let quad = scale(&expand_card_quad(&box_points(&rotated)), step);
            if out_of_frame(&quad, img.w, img.h) {
                continue;
            }
            out.push(cand(
                quad_box(&quad),
                Some(quad_round_np(&quad)),
                4.45,
                CandOrigin {
                    source,
                    anchor: "enclosing-border",
                },
                None,
            ));
        }
    };
    for t in [25u8, 50, 75, 100, 125] {
        let m = morph(
            &mask_mat(&gray, |v| v < t, 1),
            imgproc::MORPH_CLOSE,
            &ones(3),
            1,
        );
        collect(&m, "border", 0.88);
    }
    let mut blur = Mat::default();
    // INFALLIBLE: OpenCV only errors here on OOM or a malformed Mat; inputs are internally built Mats of consistent shape/type.
    imgproc::gaussian_blur_def(&gray.mat(), &mut blur, Size::new(3, 3), 0.0)
        .expect("gaussian_blur");
    let mut edges = Mat::default();
    // INFALLIBLE: 8-bit single-channel blur output from above.
    imgproc::canny(&blur, &mut edges, 50.0, 150.0, 3, false).expect("canny");
    collect(&edges, "edge-open", 0.88);
    // HSV of the strided RGB plane
    let (w, h) = (gray.w, gray.h);
    let mut rgb = Vec::with_capacity(w * h * 3);
    for y in (0..img.h).step_by(step) {
        for x in (0..img.w).step_by(step) {
            let o = (y * img.w + x) * 3;
            rgb.extend_from_slice(&img.px[o..o + 3]);
        }
    }
    let mut hsv = Mat::default();
    // INFALLIBLE: OpenCV only errors here on OOM or a malformed Mat; inputs are internally built Mats of consistent shape/type.
    imgproc::cvt_color_def(&mat_from(&rgb, h, w, 3), &mut hsv, imgproc::COLOR_RGB2HSV)
        .expect("cvt_color");
    let hb = mat_bytes(&hsv);
    let px: Vec<u8> = hb
        .as_chunks::<3>()
        .0
        .iter()
        .map(|p| u8::from((p[0] < 10 || p[0] > 170) && p[1] > 100 && p[2] > 30))
        .collect();
    let m = morph(&mat_from(&px, h, w, 1), imgproc::MORPH_CLOSE, &ones(5), 1);
    collect(&m, "saturated-hue", 0.55);
    out
}

/// Largest outer-boundary contour, as a fraction of the frame. Cards with
/// no dark border or frame (Secret Lair "The Zeta Set": cream paper edge to
/// edge) are found only by this edge pass, so it must also accept a card
/// held close: a 600 px tall card in a 1920x1080 frame is ~12% of it.
const EDGE_MAX_FRAME_FRAC: f64 = 0.40;

fn edge_scene_candidates(img: &Rgb, gray_full: &Gray) -> Vec<Cand> {
    let step = step_of(img.w, img.h);
    let gray = gray_full.stride(step);
    let hist = gray.hist(0, gray.h as i64, 0, gray.w as i64);
    let (low, high) = (hist.pct(2.0), hist.pct(98.0));
    if high - low < 20.0 {
        return vec![];
    }
    let lut = norm_lut(low, high);
    let normalized = Gray {
        w: gray.w,
        h: gray.h,
        px: gray.px.iter().map(|&v| lut[v as usize]).collect(),
    };
    let mut blur = Mat::default();
    // INFALLIBLE: OpenCV only errors here on OOM or a malformed Mat; inputs are internally built Mats of consistent shape/type.
    imgproc::gaussian_blur_def(&normalized.mat(), &mut blur, Size::new(5, 5), 0.0)
        .expect("gaussian_blur");
    let mut edges = Mat::default();
    // INFALLIBLE: 8-bit single-channel blur output from above.
    imgproc::canny(&blur, &mut edges, 12.0, 36.0, 3, false).expect("canny");
    let edges = morph(&edges, imgproc::MORPH_CLOSE, &ones(5), 1);
    let frame_area = (gray.w * gray.h) as f64;
    let mut out = vec![];
    for c in contours(&edges, imgproc::RETR_LIST).iter() {
        let a = area(&c);
        let r = min_area_rect(&c);
        let (rw, rh) = (f64::from(r.w), f64::from(r.h));
        if rw.min(rh) <= 0.0 {
            continue;
        }
        let (short, long) = (rw.min(rh), rw.max(rh));
        let ra = rw * rh;
        let fill = a / ra;
        let area_in_band = (0.025 * frame_area..=EDGE_MAX_FRAME_FRAC * frame_area).contains(&ra);
        if !(0.62..=0.90).contains(&(short / long)) || !area_in_band || fill < 0.55 {
            continue;
        }
        let mut q = scale(&expand_card_quad(&box_points(&r)), step);
        let mut anchor = "outer-boundary";
        if quad_in_edge_band(&q, img.w, img.h) {
            // The outer boundary IS the card edge (no inner border to grow
            // from), so the border-pass expansion is only margin. When that
            // margin alone reaches the frame edge band, use the tight outline
            // instead of a clipped quad that would be rejected (or read from
            // replicated border pixels) as "touches frame edge".
            // Keep as much of the margin as fits: the footer/title strip rows
            // are tuned on the expanded crop.
            for k in [0.75f32, 0.5, 0.25, 0.0] {
                let t = scale(&expand_card_quad_by(&box_points(&r), k), step);
                if !quad_in_edge_band(&t, img.w, img.h) {
                    q = t;
                    anchor = "outer-boundary-tight";
                    break;
                }
            }
        }
        clip(&mut q, img.w, img.h);
        out.push(cand(
            quad_box(&q),
            Some(quad_round_py(&q)),
            py_round(4.30 + 0.08 * fill.min(1.0), 3),
            CandOrigin {
                source: "edge",
                anchor,
            },
            Some(py_round(f64::from(r.angle), 1)),
        ));
    }
    out
}

/// Any corner inside the 1% frame-edge band `detect_uploaded_scene` rejects.
fn quad_in_edge_band(q: &Quad, w: usize, h: usize) -> bool {
    let ex = EDGE_BAND_MIN_PX.max((EDGE_BAND_FRACTION * w as f64) as i64) as f32;
    let ey = EDGE_BAND_MIN_PX.max((EDGE_BAND_FRACTION * h as f64) as i64) as f32;
    q.iter()
        .any(|p| p[0] <= ex || p[1] <= ey || p[0] >= w as f32 - ex || p[1] >= h as f32 - ey)
}

fn touches_edge(b: &[i64; 4], fw: i64, fh: i64) -> bool {
    let (ex, ey) = (
        EDGE_BAND_MIN_PX.max((EDGE_BAND_FRACTION * fw as f64) as i64),
        EDGE_BAND_MIN_PX.max((EDGE_BAND_FRACTION * fh as f64) as i64),
    );
    b[0] <= ex || b[1] <= ey || b[0] + b[2] >= fw - ex || b[1] + b[3] >= fh - ey
}

fn drop_art_windows(c: Vec<Cand>) -> Vec<Cand> {
    let keep: Vec<bool> = c
        .iter()
        .map(|cd| {
            let [bx, by, bw, bh] = cd.bx;
            if bw <= bh {
                return true;
            }
            for o in &c {
                let [ox, oy, ow, oh] = o.bx;
                if oh <= ow || ((ow * oh) as f64) < 1.8 * (bw * bh) as f64 {
                    continue;
                }
                let ix = 0.max((bx + bw).min(ox + ow) - bx.max(ox));
                let iy = 0.max((by + bh).min(oy + oh) - by.max(oy));
                if (ix * iy) as f64 >= 0.9 * (bw * bh) as f64 {
                    return false;
                }
            }
            true
        })
        .collect();
    c.into_iter()
        .zip(keep)
        .filter(|(_, k)| *k)
        .map(|(c, _)| c)
        .collect()
}

/// A quad-backed candidate whose box has card proportions (portrait or
/// landscape, a few degrees of tilt).
fn card_shaped(c: &Cand) -> bool {
    let [_, _, w, h] = c.bx;
    if c.quad.is_none() || w <= 0 || h <= 0 {
        return false;
    }
    let r = w.min(h) as f64 / w.max(h) as f64;
    (0.60..=0.86).contains(&r)
}

fn overlap(a: &[i64; 4], b: &[i64; 4]) -> (i64, i64, i64) {
    let [bx, by, bw, bh] = *a;
    let [ex, ey, ew, eh] = *b;
    let inter =
        0.max((bx + bw).min(ex + ew) - bx.max(ex)) * 0.max((by + bh).min(ey + eh) - by.max(ey));
    let union = bw * bh + ew * eh - inter;
    let smaller = (bw * bh).min(ew * eh);
    (inter, union, smaller)
}

/// `_merge_scene_candidates(candidates, limit=8, frame)`.
fn merge(c: Vec<Cand>, fw: i64, fh: i64) -> Vec<Cand> {
    let mut c = drop_art_windows(c);
    sort_desc(&mut c);
    let mut sel: Vec<Cand> = vec![];
    for cd in c {
        let [bx, _by, bw, bh] = cd.bx;
        let mut dup = false;
        for i in 0..sel.len() {
            let e = &sel[i];
            let [ex, _ey, ew, eh] = e.bx;
            let (inter, union, smaller) = overlap(&cd.bx, &e.bx);
            let (bwf, bhf) = (bw as f64, bh as f64);
            let similar = (0.70..=1.30).contains(&(bwf / ew.max(1) as f64))
                && (0.70..=1.30).contains(&(bhf / eh.max(1) as f64));
            let twin = similar
                && ((bx as f64 + bwf / 2.0) - (ex as f64 + ew as f64 / 2.0)).abs()
                    <= 0.20 * bw.max(ew) as f64
                && smaller != 0
                && inter as f64 / smaller as f64 >= 0.35;
            if (union != 0 && inter as f64 / union as f64 >= 0.45)
                || (smaller != 0 && inter as f64 / smaller as f64 >= 0.75)
                || twin
            {
                let edge_over_inner = touches_edge(&e.bx, fw, fh) && !touches_edge(&cd.bx, fw, fh);
                if edge_over_inner
                    && (bw * bh) as f64 >= 0.75 * (ew * eh) as f64
                    && cd.score >= e.score - 0.2
                {
                    dup = true;
                    // selected.index(existing): first equal dict — the same slot
                    let first = sel.iter().position(|s| s.json == e.json).unwrap_or(i);
                    sel[first] = cd.clone();
                    break;
                }
                if edge_over_inner && card_shaped(&cd) {
                    // Edge status is per candidate: an outline that grew into
                    // the frame edge (light card on a light table) must not
                    // swallow a smaller, in-frame, card-shaped outline of the
                    // same card. Keep evaluating it as its own candidate.
                    continue;
                }
                dup = true;
                break;
            }
        }
        if !dup {
            sel.push(cd);
            if sel.len() >= MAX_SCENE_CANDIDATES {
                break;
            }
        }
    }
    sel.sort_by(|a, b| (a.bx[0], a.bx[1]).cmp(&(b.bx[0], b.bx[1])));
    sel
}

fn card_candidates_from_hole(
    x0: f64,
    y0: f64,
    w: f64,
    h: f64,
) -> Vec<(f64, f64, f64, f64, &'static str)> {
    let mut c = vec![];
    let ar = w / h;
    if (0.68..=0.88).contains(&ar) {
        let cw = w / 0.96;
        let ch = cw / CARD_AR;
        c.push((x0 - 0.02 * cw, y0 - 0.04 * ch, cw, ch, "face"));
    }
    if ar > 2.2 {
        let cw = w / 0.90;
        let ch = cw / CARD_AR;
        c.push((x0 - 0.05 * cw, y0 - 0.055 * ch, cw, ch, "banner"));
        c.push((x0 - 0.05 * cw, y0 - 0.60 * ch, cw, ch, "type"));
    } else if ar > 1.25 {
        let cw = w / 0.86;
        let ch = cw / CARD_AR;
        c.push((x0 - 0.07 * cw, y0 - 0.14 * ch, cw, ch, "art"));
    } else {
        let cw = w / 0.92;
        let ch = cw / CARD_AR;
        c.push((x0 - 0.04 * cw, y0 - 0.17 * ch, cw, ch, "text"));
    }
    c
}

/// A float-coordinate region of a strided plane (scan candidates work at
/// reduced resolution, hence floats).
struct Region {
    x0: f64,
    y0: f64,
    w: f64,
    h: f64,
}

/// Which axis the vertical-structure bonus of [`card_likeness`] scores:
/// portrait cards get it, landscape faces never do (enum over bool).
#[derive(Clone, Copy)]
enum LikenessAxis {
    Vertical,
    Horizontal,
}

fn card_likeness(g: &Gray, region: &Region, axis: LikenessAxis) -> f64 {
    let Region { x0, y0, w, h } = *region;
    let (x0, y0, w, h) = (x0 as i64, y0 as i64, w as i64, h as i64);
    let z = g.hist(y0, y0 + h, x0, x0 + w);
    if z.n < 400 || w <= 0 || h <= 0 {
        return 0.0;
    }
    let bright = z.frac_where(|v| v > 180);
    let dark = z.frac_where(|v| v < 100);
    let contrast = z.pct(90.0) - z.pct(10.0);
    let t3 = 1.max(h / 3);
    let lower = g.hist(y0 + 2 * t3, y0 + h, x0, x0 + w);
    let upper = g.hist(y0, y0 + t3.min(h), x0, x0 + w);
    let structure = lower.mean() - upper.mean();
    let is_vertical = matches!(axis, LikenessAxis::Vertical);
    if bright > 0.82 || dark < 0.05 || contrast < 35.0 || (is_vertical && structure < 10.0) {
        return 0.0;
    }
    let aspect = (1.0 - ((w as f64 / h as f64) - CARD_AR).abs() / 0.30).max(0.0);
    let ss = if is_vertical {
        0.25 * (structure / 80.0).min(1.0)
    } else {
        0.0
    };
    3.0 + 0.20 * (contrast / 100.0).min(1.0) + 0.20 * (dark / 0.45).min(1.0) + ss + 0.25 * aspect
}

fn components(mask: &Mat) -> Vec<[i32; 5]> {
    let (mut labels, mut stats, mut cent) = (Mat::default(), Mat::default(), Mat::default());
    // INFALLIBLE: OpenCV only errors here on OOM or a malformed Mat; inputs are internally built Mats of consistent shape/type.
    let n = imgproc::connected_components_with_stats(
        mask,
        &mut labels,
        &mut stats,
        &mut cent,
        4,
        cvc::CV_32S,
    )
    .expect("connected_components");
    // INFALLIBLE: stats is an n x 5 CV_32S Mat; i < n, k < 5.
    (1..n)
        .map(|i| {
            std::array::from_fn(|k| *stats.at_2d::<i32>(i, k as i32).expect("n x 5 i32 stats"))
        })
        .collect()
}

/// Raw candidate box before ranking: `(x0, y0, w, h, source, anchor)` in
/// stride-scaled frame coordinates.
type BoxCand = (f64, f64, f64, f64, &'static str, &'static str);

/// Dark-silhouette components of the normalised frame (the `v < 105` mask).
fn dark_component_candidates(seg: &Gray, ww: f64, hh: f64, frame_area: f64) -> Vec<BoxCand> {
    let mut cands = vec![];
    let min_comp = 180f64.max(0.0005 * frame_area);
    for [x0, y0, w, h, size] in components(&mask_mat(seg, |v| v < 105, 1)) {
        let (x0, y0, w, h, size) = (
            f64::from(x0),
            f64::from(y0),
            f64::from(w),
            f64::from(h),
            f64::from(size),
        );
        if size < min_comp {
            continue;
        }
        let (x1, y1) = (x0 + w, y0 + h);
        if w < 35f64.max(0.07 * ww) || h < 50f64.max(0.10 * hh) || w > 0.90 * ww || h > 0.95 * hh {
            continue;
        }
        if !(0.48..=0.98).contains(&(w / h)) || size / (w * h) < 0.34 {
            continue;
        }
        if x0 < 0.008 * ww || x1 > 0.992 * ww || y0 < 0.008 * hh || y1 > 0.998 * hh {
            continue;
        }
        cands.push((x0, y0, w, h, "dark", "silhouette"));
    }
    cands
}

/// Card boxes grown from bright "hole" components (the `v > HOLE_BRIGHT`
/// mask); full-frame components whose centre row is a bright banner are
/// the print itself, not a card, and are dropped.
fn hole_component_candidates(seg: &Gray, ww: f64, hh: f64, frame_area: f64) -> Vec<BoxCand> {
    let mut cands = vec![];
    for [x0, y0, w, h, size] in components(&mask_mat(seg, |v| v > HOLE_BRIGHT, 1)) {
        let (x0, y0, w, h, size) = (
            f64::from(x0),
            f64::from(y0),
            f64::from(w),
            f64::from(h),
            f64::from(size),
        );
        let (x1, y1) = (x0 + w, y0 + h);
        if w < 8f64.max(0.012 * ww) || h < 6f64.max(0.008 * hh) {
            continue;
        }
        // Exact comparisons: the bounds are whole integers carried in floats
        // (float-carried integer equality is the ported edge-touch test).
        #[expect(
            clippy::float_cmp,
            reason = "float-carried integer bounds: exact edge test from the Python port"
        )]
        if y0 == 0.0 || x0 == 0.0 || y1 == hh || x1 == ww || size / (w * h) < 0.30 {
            continue;
        }
        for (cx0, cy0, cw, ch, anchor) in card_candidates_from_hole(x0, y0, w, h) {
            if cx0 < 2.0 || cy0 < 2.0 || cx0 + cw > ww - 2.0 || cy0 + ch > hh - 2.0 {
                continue;
            }
            if cw < 35f64.max(0.07 * ww)
                || ch < 50f64.max(0.10 * hh)
                || cw > 0.95 * ww
                || ch > 0.98 * hh
                || cw * ch < 0.006 * frame_area
            {
                continue;
            }
            if anchor == "banner" {
                let r0 = (cy0 + 0.010 * ch) as i64;
                let r1 = (r0 + 1).max((cy0 + 0.052 * ch) as i64);
                let top = seg.hist(r0, r1, (cx0 + 0.08 * cw) as i64, (cx0 + 0.92 * cw) as i64);
                if top.n > 0 && top.frac_where(|v| v < 110) < 0.08 && top.mean() > 125.0 {
                    continue;
                }
            }
            cands.push((cx0, cy0, cw, ch, "hole", anchor));
        }
    }
    cands
}

/// `detect_card_bbox(gray_full, all_candidates=True)`.
///
/// Dark silhouettes (`dark_component_candidates`), bright holes
/// (`hole_component_candidates`) and the full frame, ranked by
/// `card_likeness`, deduped, capped, and sorted top-left first.
pub fn detect_card_bbox_all(gray_full: &Gray) -> Vec<Cand> {
    if gray_full.w.min(gray_full.h) < 80 {
        return vec![];
    }
    let step = step_of(gray_full.w, gray_full.h);
    let g = gray_full.stride(step);
    let (hh, ww) = (g.h as f64, g.w as f64);
    let frame_area = hh * ww;
    let hist = g.hist(0, g.h as i64, 0, g.w as i64);
    let (low, high) = (hist.pct(2.0), hist.pct(98.0));
    if high - low < 20.0 {
        return vec![];
    }
    let lut = norm_lut(low, high);
    let seg = Gray {
        w: g.w,
        h: g.h,
        px: g.px.iter().map(|&v| lut[v as usize]).collect(),
    };
    let mut cands: Vec<BoxCand> = dark_component_candidates(&seg, ww, hh, frame_area);
    cands.extend(hole_component_candidates(&seg, ww, hh, frame_area));
    if (0.58..=0.85).contains(&(ww / hh)) {
        cands.push((0.0, 0.0, ww, hh, "frame", "full"));
    }
    let s = step as f64;
    let mut ranked: Vec<(f64, f64, Cand)> = vec![];
    for (x0, y0, w, h, source, anchor) in cands {
        let face = anchor == "face";
        let lk = card_likeness(
            &g,
            &Region { x0, y0, w, h },
            if face {
                LikenessAxis::Horizontal
            } else {
                LikenessAxis::Vertical
            },
        );
        if lk < 3.0 {
            continue;
        }
        let rel = if face {
            0.55
        } else if source == "dark" {
            0.38
        } else {
            0.0
        };
        let key = lk + rel;
        let x = 0.max(py_round_int(x0 * s));
        let y = 0.max(py_round_int(y0 * s));
        let x1 = (gray_full.w as i64).min(py_round_int((x0 + w) * s));
        let y1 = (gray_full.h as i64).min(py_round_int((y0 + h) * s));
        ranked.push((
            key,
            w * h,
            cand(
                [x, y, x1 - x, y1 - y],
                None,
                py_round(key, 3),
                CandOrigin { source, anchor },
                None,
            ),
        ));
    }
    ranked.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal))
    });
    let mut opts: Vec<Cand> = ranked
        .into_iter()
        .filter(|r| r.0 >= 3.88)
        .map(|r| r.2)
        .collect();
    opts.extend(rotated_scene_candidates(
        &seg,
        step,
        gray_full.w,
        gray_full.h,
    ));
    sort_desc(&mut opts);
    let mut sel: Vec<Cand> = vec![];
    for o in opts {
        let dup = sel.iter().any(|e| {
            let (i, u, sm) = overlap(&o.bx, &e.bx);
            (u != 0 && i as f64 / u as f64 >= 0.45) || (sm != 0 && i as f64 / sm as f64 >= 0.75)
        });
        if dup {
            continue;
        }
        sel.push(o);
        if sel.len() >= MAX_SCENE_CANDIDATES {
            break;
        }
    }
    sel.sort_by(|a, b| (a.bx[0], a.bx[1]).cmp(&(b.bx[0], b.bx[1])));
    sel
}

/// The candidate list `detect_uploaded_scene` assesses.
pub fn scene_candidates(img: &Rgb, gray: &Gray) -> Vec<Cand> {
    let mut all = detect_card_bbox_all(gray);
    all.extend(closed_face_scene_candidates(img, gray));
    all.extend(border_scene_candidates(img, gray));
    all.extend(chroma_scene_candidates(img));
    all.extend(edge_scene_candidates(img, gray));
    merge(all, img.w as i64, img.h as i64)
}

/// `_warp_card_quad(image, quad)`.
/// `_warp_card_quad`: order the quad, size it to the card, perspective-warp.
///
/// # Errors
///
/// `"card quadrilateral is too small"` under `40x60` pixels; otherwise the
/// `OpenCV` `transform/invert` failure message.
pub fn warp_card_quad(img: &Rgb, quad: &[[f64; 2]; 4]) -> Result<Rgb, String> {
    let q: Quad = std::array::from_fn(|i| [quad[i][0] as f32, quad[i][1] as f32]);
    let o = order_card_quad(&q);
    let ow = py_round_int(f64::from(
        norm2(sub(o[1], o[0])).max(norm2(sub(o[2], o[3]))),
    ));
    let oh = py_round_int(f64::from(
        norm2(sub(o[2], o[1])).max(norm2(sub(o[3], o[0]))),
    ));
    if ow < 40 || oh < 60 {
        return Err("card quadrilateral is too small".into());
    }
    warp(img, &o, ow, oh, WarpBorder::Replicate)
}

/// Perspective-warp `img` through quad `o` to `ow`x`oh` (`OpenCV` 5 cubic).
///
/// # Errors
///
/// The `OpenCV` message when the transform or its inverse cannot be computed.
/// Border handling for [`warp`] (`OpenCV` `borderMode` + `borderValue`).
#[derive(Clone, Copy)]
pub enum WarpBorder {
    /// `BORDER_REPLICATE` (the value is unused).
    Replicate,
    /// `BORDER_CONSTANT` with this RGB value.
    Constant([u8; 3]),
}

pub fn warp(img: &Rgb, o: &Quad, ow: i64, oh: i64, border: WarpBorder) -> Result<Rgb, String> {
    let src: Vector<Point2f> = o.iter().map(|p| Point2f::new(p[0], p[1])).collect();
    let (last_x, last_y) = ((ow - 1) as f32, (oh - 1) as f32);
    let dst: Vector<Point2f> = [(0.0, 0.0), (last_x, 0.0), (last_x, last_y), (0.0, last_y)]
        .iter()
        .map(|&(px, py)| Point2f::new(px, py))
        .collect();
    let m = imgproc::get_perspective_transform(&src, &dst, cvc::DECOMP_LU)
        .map_err(|e| e.to_string())?;
    let mut inv = Mat::default();
    cvc::invert(&m, &mut inv, cvc::DECOMP_LU).map_err(|e| e.to_string())?;
    let mut mi = [0f64; 9];
    for (k, v) in mi.iter_mut().enumerate() {
        *v = *inv
            .at_2d::<f64>((k / 3) as i32, (k % 3) as i32)
            .map_err(|e| e.to_string())?;
    }
    let bval = match border {
        WarpBorder::Constant(b) => Some(b),
        WarpBorder::Replicate => None,
    };
    Ok(warp_cubic_cv5(img, &mi, ow as usize, oh as usize, bval))
}

/// `OpenCV` 5.0 `warpPerspective(INTER_CUBIC)` for `8UC3`, i.e. the new
/// `genericWarp` + `bicubicVec` kernel (`warp_kernels.simd.hpp`) as dispatched
/// on AVX2 (8 float lanes, FMA, round-half-even). `OpenCV` 4.10 still uses the
/// old fixed-point table remap, which differs by ±1-2 levels per pixel and
/// flipped 2/152 recognised cards on the differential corpus, so this one
/// kernel is ported instead of linked. `minv` = inverted transform
/// (dst→src). `bval` = `Some(BORDER_CONSTANT` value) else `BORDER_REPLICATE`.
/// One `warp_cubic_cv5` output row's worth of kernel state: the float
/// inverse transform, the clamping bounds and the border policy. The SIMD
/// batch lane width (8 floats) is the ported AVX2 kernel's, not a
/// tunable — the 8-wide overlap at the row tail is what makes the output
/// byte-exact.
struct CubicWarp<'a> {
    img: &'a Rgb,
    m: [f32; 9],
    minx: f32,
    maxx: f32,
    miny: f32,
    maxy: f32,
    bval: Option<[u8; 3]>,
}

const WARP_BATCH: usize = 8;

impl CubicWarp<'_> {
    /// Bicubic weight for one fractional offset (`OpenCV`'s `a = -0.75`).
    fn weights(al: f32) -> [f32; 4] {
        const A: f32 = -0.75;
        let a2 = al * al;
        let b = 1.0 - al;
        let b2 = b * b;
        let w0 = A * (al * b2);
        let w3 = A * (a2 * b);
        let w1 = a2.mul_add((A + 2.0).mul_add(al, -(A + 3.0)), 1.0);
        let w2 = ((1.0 - w0) - w1) - w3;
        [w0, w1, w2, w3]
    }

    /// Source pixel `(x, y)` channel `c`: replicate clamp, or the constant
    /// border value outside the frame.
    fn px(&self, x: i32, y: i32, c: usize) -> f32 {
        let (frame_w, frame_h, img) = (self.img.w as i32, self.img.h as i32, self.img);
        match self.bval {
            None => {
                let (x, y) = (x.clamp(0, frame_w - 1), y.clamp(0, frame_h - 1));
                f32::from(img.px[(y as usize * img.w + x as usize) * 3 + c])
            }
            Some(bv) => {
                if x < 0 || y < 0 || x >= frame_w || y >= frame_h {
                    f32::from(bv[c])
                } else {
                    f32::from(img.px[(y as usize * img.w + x as usize) * 3 + c])
                }
            }
        }
    }

    /// Remap one output row into the caller-owned scratch buffers `xs`/`ys`
    /// (the dst→src float coordinates per column); resizes them to `ow`.
    /// The caller reuses the buffers across rows to keep the hot warp loop
    /// allocation-free.
    fn row_map(&self, y: usize, ow: usize, xs: &mut Vec<f32>, ys: &mut Vec<f32>) {
        let m = self.m;
        let yf = y as f32;
        let mx = yf * m[1] + m[2];
        let my = yf * m[4] + m[5];
        let mz = yf * m[7] + m[8];
        xs.resize(ow, 0.0);
        ys.resize(ow, 0.0);
        for (x, (xv, yv)) in xs.iter_mut().zip(ys.iter_mut()).enumerate() {
            let xf = f64::from(x as u32);
            let invz = 1.0 / (f64::from(mz) + f64::from(m[6]) * xf);
            *xv = ((f64::from(mx) + f64::from(m[0]) * xf) * invz) as f32;
            *yv = ((f64::from(my) + f64::from(m[3]) * xf) * invz) as f32;
        }
    }

    /// Lane `k` of the batch at `base`, zero-filled past `dlen`.
    fn lane(xs: &[f32], ys: &[f32], base: usize, k: usize, dlen: usize) -> (f32, f32) {
        if k < dlen {
            (xs[base + k], ys[base + k])
        } else {
            (0.0, 0.0)
        }
    }

    /// The SIMD kernel clamps the source coords and then skips the whole
    /// 8-pixel batch when every tap lands outside the padded frame
    /// (constant-border fast path).
    fn batch_all_outside(&self, xs: &[f32], ys: &[f32], base: usize, dlen: usize) -> bool {
        let (w, h) = (self.img.w as i32, self.img.h as i32);
        (0..WARP_BATCH).all(|k| {
            let (vx, vy) = Self::lane(xs, ys, base, k, dlen);
            let ix = vx.clamp(self.minx, self.maxx).floor() as i32 - 1;
            let iy = vy.clamp(self.miny, self.maxy).floor() as i32 - 1;
            ((ix + 4) as u32) >= (w + 4) as u32 || ((iy + 4) as u32) >= (h + 4) as u32
        })
    }

    /// Horizontal cubic tap sum for one source row (exact same `mul_add`
    /// chain as before the `sample` extraction — bit-identical).
    fn row_taps(&self, x0: i32, yy: i32, c: usize, wx: &[f32; 4]) -> f32 {
        let mut sw = self.px(x0, yy, c) * wx[0];
        sw = self.px(x0 + 1, yy, c).mul_add(wx[1], sw);
        sw = self.px(x0 + 2, yy, c).mul_add(wx[2], sw);
        self.px(x0 + 3, yy, c).mul_add(wx[3], sw)
    }

    /// One bicubic-sampled output pixel of the batch at `base`.
    fn sample(&self, lanes: (&[f32], &[f32], usize), base: usize, k: usize, row: &mut [u8]) {
        let (lane_x, lane_y, dlen) = lanes;
        let (vx, vy) = Self::lane(lane_x, lane_y, base, k, dlen);
        let (vx, vy) = (
            vx.clamp(self.minx, self.maxx),
            vy.clamp(self.miny, self.maxy),
        );
        let (fx, fy) = (vx.floor() as i32, vy.floor() as i32);
        // The i32→f32 sub-pixel conversion below is exact here: f32 loses
        // integers only past 2^24, and fx/fy are clamped pixel coords —
        // OpenCV's kernel made the same `int`→float conversion.
        let wx = Self::weights(vx - fx as f32);
        let wy = Self::weights(vy - fy as f32);
        let (x0, y0) = (fx - 1, fy - 1);
        for c in 0..3 {
            let mut acc = 0f32;
            for (r, &wyr) in (0i32..).zip(&wy) {
                acc = self.row_taps(x0, y0 + r, c, &wx).mul_add(wyr, acc);
            }
            row[(base + k) * 3 + c] = (acc.round_ties_even() as i32).clamp(0, 255) as u8;
        }
    }

    /// Constant-border fast path: if every tap of the batch at `i` lands
    /// outside the padded frame, fill it with the border value and report
    /// that the batch was handled.
    fn fill_constant_batch(
        &self,
        lanes: (&[f32], &[f32], usize),
        i: usize,
        row: &mut [u8],
    ) -> bool {
        let (xs, ys, dlen) = lanes;
        let Some(bv) = self.bval else {
            return false;
        };
        if !self.batch_all_outside(xs, ys, i, dlen) {
            return false;
        }
        for k in 0..dlen {
            row[(i + k) * 3..(i + k) * 3 + 3].copy_from_slice(&bv);
        }
        true
    }

    /// The 8-wide batch walk over one remapped row.
    fn run_row(&self, xs: &[f32], ys: &[f32], row: &mut [u8]) {
        let ow = row.len() / 3;
        let mut i = 0usize;
        while i < ow {
            if i + WARP_BATCH > ow && i > 0 {
                i = ow - WARP_BATCH;
            }
            let dlen = WARP_BATCH.min(ow - i);
            let lanes = (xs, ys, dlen);
            if self.fill_constant_batch(lanes, i, row) {
                i += WARP_BATCH;
                continue;
            }
            for k in 0..dlen {
                self.sample(lanes, i, k, row);
            }
            i += WARP_BATCH;
        }
    }
}

pub fn warp_cubic_cv5(
    img: &Rgb,
    minv: &[f64; 9],
    ow: usize,
    oh: usize,
    bval: Option<[u8; 3]>,
) -> Rgb {
    let (w, h) = (img.w.max(16) as i32, img.h.max(16) as i32);
    let warp = CubicWarp {
        img,
        m: std::array::from_fn(|k| minv[k] as f32),
        minx: -(w as f32),
        maxx: (w * 2) as f32,
        miny: -(h as f32),
        maxy: (h * 2) as f32,
        bval,
    };
    let mut out = vec![0u8; ow * oh * 3];
    let mut xs = Vec::new();
    let mut ys = Vec::new();
    for y in 0..oh {
        warp.row_map(y, ow, &mut xs, &mut ys);
        warp.run_row(&xs, &ys, &mut out[y * ow * 3..(y + 1) * ow * 3]);
    }
    Rgb {
        w: ow,
        h: oh,
        px: out,
    }
}

/// `box_sharpness(gray, (0, 0, w, h))` on a whole card plane.
pub fn box_sharpness(g: &Gray) -> f64 {
    if g.w < 4 || g.h < 4 {
        return 0.0;
    }
    let mut lap = Vec::with_capacity((g.w - 2) * (g.h - 2));
    for y in 1..g.h - 1 {
        for x in 1..g.w - 1 {
            let c = f32::from(g.at(x, y));
            let l = c * 4.0
                - (((f32::from(g.at(x, y - 1)) + f32::from(g.at(x, y + 1)))
                    + f32::from(g.at(x - 1, y)))
                    + f32::from(g.at(x + 1, y)));
            lap.push(l * l);
        }
    }
    super::num::mean_f32(&lap)
}

fn dark_rect_candidates(g: &Gray, w: usize, h: usize) -> Vec<(f64, RRect)> {
    let dark_mask = mask_mat(g, |v| v < 120, 255);
    let kernel_size = 5.max(13.min(py_round_int(w.min(h) as f64 / 120.0))) as i32;
    // INFALLIBLE: OpenCV only errors here on OOM or a malformed Mat; inputs are internally built Mats of consistent shape/type.
    let kernel = imgproc::get_structuring_element(
        imgproc::MORPH_RECT,
        Size::new(kernel_size, kernel_size),
        Point::new(-1, -1),
    )
    .expect("structuring_element");
    let closed_mask = morph(&dark_mask, imgproc::MORPH_CLOSE, &kernel, 2);
    let mut ranked: Vec<(f64, Vector<Point>)> = contours(&closed_mask, imgproc::RETR_EXTERNAL)
        .iter()
        .map(|contour| (area(&contour), contour))
        .collect();
    ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut out = vec![];
    for (contour_area, contour) in ranked {
        if contour_area < 0.20 * (w * h) as f64 {
            break;
        }
        let rotated = min_area_rect(&contour);
        let (rw, rh) = (f64::from(rotated.w), f64::from(rotated.h));
        if rw.min(rh) <= 0.0 {
            continue;
        }
        let rect = contour_area / (rw * rh);
        let aspect = rw.min(rh) / rw.max(rh);
        if rect < 0.75 || !(0.58..=0.82).contains(&aspect) {
            continue;
        }
        out.push((contour_area, rotated));
    }
    out
}

/// `estimate_card_skew(gray, (0, 0, w, h))` on a whole card plane.
/// Edge-line skew in degrees of the dominant vertical strokes (0 when the
/// frame lacks a strong rectangle or the fit is degenerate).
pub fn estimate_card_skew(g: &Gray) -> f64 {
    let (w, h) = (g.w, g.h);
    let zh = (8usize.max((0.20 * h as f64) as usize)).min(h);
    let stride = 2.max(w / 180);
    let (mut xs, mut ys) = (vec![], vec![]);
    let mut col = (0.08 * w as f64) as usize;
    let end = (0.92 * w as f64) as usize;
    while col < end {
        if let Some(y) = (0..zh).find(|&y| g.at(col, y) < 80) {
            xs.push(col as f32);
            ys.push(y as f32);
        }
        col += stride;
    }
    if xs.len() < 20 {
        return 0.0;
    }
    let yd: Vec<f64> = ys.iter().map(|&v| f64::from(v)).collect();
    let (low, high) = (
        super::num::percentile_f64(&yd, 15.0),
        super::num::percentile_f64(&yd, 85.0),
    );
    let keep: Vec<usize> = (0..ys.len())
        .filter(|&i| f64::from(ys[i]) >= low && f64::from(ys[i]) <= high)
        .collect();
    if keep.len() < 12 {
        return 0.0;
    }
    let slope = polyfit1(
        &keep.iter().map(|&i| xs[i]).collect::<Vec<_>>(),
        &keep.iter().map(|&i| ys[i]).collect::<Vec<_>>(),
    );
    let angle = slope.atan().to_degrees();
    if angle.abs() >= 3.0 {
        for (_a, r) in dark_rect_candidates(g, w, h) {
            let corr = correction(r.w, r.h, r.angle);
            if corr.abs() <= 15.0 {
                return corr;
            }
        }
    }
    angle.clamp(-4.0, 4.0)
}

/// `float(np.polyfit(x_f32, y_f32, 1)[0])`: scaled Vandermonde in float32,
/// least squares in double, coefficients cast back to float32.
fn polyfit1(x: &[f32], y: &[f32]) -> f64 {
    let (mut s0, mut s1) = (0f32, 0f32);
    for &v in x {
        s0 += v * v;
        s1 += 1.0;
    }
    let (c0, c1) = (s0.sqrt(), s1.sqrt());
    let a: Vec<(f64, f64)> = x
        .iter()
        .map(|&v| (f64::from(v / c0), f64::from(1.0f32 / c1)))
        .collect();
    let (mut aa, mut ab, mut bb, mut ay, mut by) = (0f64, 0f64, 0f64, 0f64, 0f64);
    for (i, &(p, q)) in a.iter().enumerate() {
        let yy = f64::from(y[i]);
        aa += p * p;
        ab += p * q;
        bb += q * q;
        ay += p * yy;
        by += q * yy;
    }
    let det = aa * bb - ab * ab;
    let k0 = (ay * bb - ab * by) / det;
    f64::from((k0 as f32) / c0)
}

/// `rectify_rotated_card(crop, skew)` → (image, rectified).
/// Deskew when `|skew| >= 4`: white pad, rotate on the centre, crop.
/// Returns `(None, false)` when not rotated and on any rect/warp failure
/// (the caller continues with the unrotated crop, as Python does).
pub fn rectify_rotated_card(img: &Rgb, skew: f64) -> (Option<Rgb>, bool) {
    if skew.abs() < 4.0 {
        return (None, false);
    }
    // cv2.cvtColor(RGB2GRAY) — OpenCV's own weights, not Pillow's
    let mut gm = Mat::default();
    // INFALLIBLE: OpenCV only errors here on OOM or a malformed Mat; inputs are internally built Mats of consistent shape/type.
    imgproc::cvt_color_def(
        &mat_from(&img.px, img.h, img.w, 3),
        &mut gm,
        imgproc::COLOR_RGB2GRAY,
    )
    .expect("cvt_color");
    let g = Gray {
        w: img.w,
        h: img.h,
        px: mat_bytes(&gm),
    };
    let Some((_a, r)) = dark_rect_candidates(&g, img.w, img.h).into_iter().next() else {
        return (None, false);
    };
    let p = box_points(&r);
    let sums: [f32; 4] = std::array::from_fn(|i| p[i][0] + p[i][1]);
    let diffs: [f32; 4] = std::array::from_fn(|i| p[i][1] - p[i][0]);
    let [tl, tr, br, bl] = [
        p[argmin(&sums)],
        p[argmin(&diffs)],
        p[argmax(&sums)],
        p[argmax(&diffs)],
    ];
    let mut ow = py_round_int(f64::from(norm2(sub(br, bl)).max(norm2(sub(tr, tl)))));
    let mut oh = py_round_int(f64::from(norm2(sub(tr, br)).max(norm2(sub(tl, bl)))));
    let mut o = [tl, tr, br, bl];
    if ow > oh {
        o = [bl, tl, tr, br];
        std::mem::swap(&mut ow, &mut oh);
    }
    if ow < 100 || oh < 140 {
        return (None, false);
    }
    match warp(img, &o, ow, oh, WarpBorder::Constant([255, 255, 255])) {
        Ok(r) => (Some(r), true),
        Err(_) => (None, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_quad_portrait_and_landscape() {
        let q: Quad = [[10.0, 10.0], [110.0, 10.0], [110.0, 150.0], [10.0, 150.0]];
        assert_eq!(order_card_quad(&q), q);
        let l: Quad = [[0.0, 0.0], [150.0, 0.0], [150.0, 100.0], [0.0, 100.0]];
        assert_eq!(
            order_card_quad(&l),
            [[0.0, 100.0], [0.0, 0.0], [150.0, 0.0], [150.0, 100.0]]
        );
    }

    #[test]
    fn pil_gray_weights() {
        let img = Rgb {
            w: 2,
            h: 1,
            px: vec![255, 0, 0, 10, 200, 30],
        };
        let g = Gray::pil_of(&img);
        assert_eq!(g.px, vec![76, 124]); // (10*19595+200*38470+30*7471+0x8000)>>16
    }

    #[test]
    fn synthetic_card_is_detected_and_warped() {
        // dark-bordered portrait card with a bright face on a mid-gray table
        let (w, h) = (900usize, 700usize);
        let mut img = Rgb {
            w,
            h,
            px: vec![128; w * h * 3],
        };
        let put = |img: &mut Rgb, x0: usize, y0: usize, x1: usize, y1: usize, v: u8| {
            for y in y0..y1 {
                for x in x0..x1 {
                    let o = (y * img.w + x) * 3;
                    img.px[o..o + 3].copy_from_slice(&[v, v, v]);
                }
            }
        };
        put(&mut img, 300, 150, 300 + 286, 150 + 400, 20);
        put(&mut img, 315, 165, 300 + 271, 150 + 330, 235);
        put(&mut img, 330, 200, 300 + 256, 150 + 200, 60);
        let g = Gray::pil_of(&img);
        let c = scene_candidates(&img, &g);
        assert!(!c.is_empty());
        let best = &c[0];
        assert!(best.bx[0] >= 280 && best.bx[0] <= 320, "{:?}", best.bx);
        if let Some(q) = best.quad {
            let warped = warp_card_quad(&img, &q).unwrap();
            assert!(warped.h > warped.w);
        }
    }
}

#[cfg(test)]
mod cv5_parity_tests {
    //! Goldens produced by Python cv2 5.0.0 in cardscan:local-scanspeed
    //! (`tests/fixtures/scan_engine`; regenerate with bench/scan-engine/README).
    use super::*;

    fn fx(name: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/scan_engine")
            .join(name)
    }

    fn golden() -> Value {
        serde_json::from_slice(&std::fs::read(fx("golden.json")).unwrap()).unwrap()
    }

    fn quad(v: &Value) -> Quad {
        std::array::from_fn(|i| {
            [
                v[i][0].as_f64().unwrap() as f32,
                v[i][1].as_f64().unwrap() as f32,
            ]
        })
    }

    #[test]
    fn warp_cubic_matches_cv5_bytes() {
        let im = image::open(fx("src.png")).unwrap().to_rgb8();
        let img = Rgb {
            w: im.width() as usize,
            h: im.height() as usize,
            px: im.into_raw(),
        };
        let g = golden();
        let white = WarpBorder::Constant([255, 255, 255]);
        for (q, border, file) in [
            (&g["quad"], WarpBorder::Replicate, "warp_replicate.rgb"),
            (&g["quad"], white, "warp_const.rgb"),
            (&g["quad_out"], white, "warp_const_out.rgb"),
        ] {
            let out = warp(&img, &quad(q), 144, 200, border).unwrap();
            let want_bytes = std::fs::read(fx(file)).unwrap();
            let bad = out
                .px
                .iter()
                .zip(&want_bytes)
                .filter(|(a, b)| a != b)
                .count();
            assert_eq!(bad, 0, "{file}: {bad} bytes differ from cv2 5.0");
        }
    }

    #[test]
    fn min_area_rect_uses_cv5_convention() {
        for r in golden()["rects"].as_array().unwrap() {
            let pts: Vector<Point> = r["pts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| Point::new(p[0].as_i64().unwrap() as i32, p[1].as_i64().unwrap() as i32))
                .collect();
            let m = min_area_rect(&pts);
            let f = |v: &Value| v.as_f64().unwrap() as f32;
            assert_eq!((m.cx, m.cy), (f(&r["c"][0]), f(&r["c"][1])), "{r}");
            assert_eq!((m.w, m.h), (f(&r["wh"][0]), f(&r["wh"][1])), "{r}");
            assert!((m.angle - f(&r["angle"])).abs() < 1e-4, "{r}: {}", m.angle);
        }
    }
}

#[cfg(test)]
mod merge_edge_tests {
    use super::*;

    fn q(b: [i64; 4]) -> [[f64; 2]; 4] {
        let [x, y, bw, bh] = b.map(|v| v as f64);
        [[x, y], [x + bw, y], [x + bw, y + bh], [x, y + bh]]
    }

    /// Edge status is per candidate: an outline grown into the frame edge
    /// must not swallow a smaller in-frame card outline of the same card.
    #[test]
    fn edge_touching_outline_keeps_inner_card_candidate() {
        let big = [10, 60, 760, 1000]; // touches the left 1% band
        let inner = [120, 160, 470, 660]; // card-shaped, well inside
        let c = vec![
            cand(
                big,
                Some(q(big)),
                4.40,
                CandOrigin {
                    source: "edge",
                    anchor: "outer-boundary",
                },
                None,
            ),
            cand(
                inner,
                Some(q(inner)),
                4.30,
                CandOrigin::ENCLOSING_BORDER,
                None,
            ),
        ];
        let out = merge(c, 1920, 1080);
        assert!(
            out.iter().any(|c| c.bx == inner),
            "{:?}",
            out.iter().map(|c| c.bx).collect::<Vec<_>>()
        );
        // a non-card-shaped inner box (art window) is still a duplicate
        let art = [120, 160, 470, 300];
        let c = vec![
            cand(
                big,
                Some(q(big)),
                4.40,
                CandOrigin {
                    source: "edge",
                    anchor: "outer-boundary",
                },
                None,
            ),
            cand(art, Some(q(art)), 4.30, CandOrigin::ENCLOSING_BORDER, None),
        ];
        assert!(!merge(c, 1920, 1080).iter().any(|c| c.bx == art));
    }

    #[test]
    fn edge_band_corner_test() {
        let inside: Quad = [[30.0, 30.0], [500.0, 30.0], [500.0, 700.0], [30.0, 700.0]];
        assert!(!quad_in_edge_band(&inside, 1920, 1080));
        let touching: Quad = [[5.0, 30.0], [500.0, 30.0], [500.0, 700.0], [5.0, 700.0]];
        assert!(quad_in_edge_band(&touching, 1920, 1080));
    }
}
