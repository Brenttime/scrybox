//! In-process cardscan OCR (TOTORO mono scan): the recognition-only
//! PP-OCRv6 path, Pillow/OpenCV-exact strip prep and the oracle title
//! matcher, ported from cardscan server.py (Brenttime/cardscan ef4ebd5).

pub mod cvresize;
pub mod names;
pub mod pil;
pub mod rec;

use names::Oracle;
use pil::Rgb;
use std::cmp::Ordering;
use std::path::PathBuf;
use std::sync::OnceLock;

/// Data dir holding the sidecar's indexes (`oracle_titles.json`, ...).
pub fn data_dir() -> Option<PathBuf> {
    std::env::var("SCRYBOX_CARDSCAN_DATA")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Process-wide oracle (the sidecar's title indexes), loaded lazily on
/// first use and shared by every scan.
///
/// # Errors
/// `SCRYBOX_CARDSCAN_DATA` unset, or the index files failing to read/parse.
pub fn oracle() -> Result<&'static Oracle, String> {
    static O: OnceLock<Result<Oracle, String>> = OnceLock::new();
    O.get_or_init(|| Oracle::load(&data_dir().ok_or("SCRYBOX_CARDSCAN_DATA unset")?))
        .as_ref()
        .map_err(Clone::clone)
}

fn env_flag(k: &str, default: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| default.to_string())
}

/// Python `round()` on a float: banker's rounding to an int.
fn py_round(x: f64) -> i64 {
    x.round_ties_even() as i64
}

/// Fractional crop rectangle + output height for one title strip: the
/// `server.py` strip-prep geometry (four fractions + a target height) as a
/// named value instead of five loose positional parameters (SB010).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TitleStrip {
    /// Left edge as a fraction of the image width.
    pub x0: f64,
    /// Right edge as a fraction of the image width.
    pub x1: f64,
    /// Top edge as a fraction of the image height.
    pub y0: f64,
    /// Bottom edge as a fraction of the image height.
    pub y1: f64,
    /// Output height in pixels (width scales to preserve aspect).
    pub target_h: usize,
}

/// crop by fractions + autocontrast + LANCZOS to `target_h` (`server.py` idiom).
pub fn title_strip_in(img: &Rgb, strip: &TitleStrip) -> Option<Rgb> {
    let (w, h) = (img.w as f64, img.h as f64);
    let s = img.crop(
        (w * strip.x0) as i64,
        (h * strip.y0) as i64,
        (w * strip.x1) as i64,
        (h * strip.y1) as i64,
    );
    if s.w < 8 || s.h < 4 {
        return None;
    }
    let s = s.autocontrast();
    let tw = py_round(s.w as f64 * strip.target_h as f64 / s.h as f64).max(64) as usize;
    Some(s.resize_lanczos(tw, strip.target_h))
}

/// One scanned title strip: best oracle match (None = unnamed), its score,
/// the raw OCR text, and the rotation angle that produced the winner.
#[derive(Clone, Debug, PartialEq)]
pub struct Title {
    pub name: Option<String>,
    pub score: f64,
    pub raw: Option<String>,
    pub angle: i32,
}

type Cand = (f64, f64, String, String, i32);

/// Batch recognizer over RGB strips (the engine's rec session, or the eval
/// binary's stand-in), returning (raw text, confidence) per strip.
type Recognize<'a> = &'a dyn Fn(&[Rgb]) -> Result<Vec<(String, f64)>, String>;

/// (x0, x1, y0, y1) of the first and second line of a wrapped title
/// (measured on Zeta Set scans: line one 0.040-0.095, line two 0.100-0.150).
pub const TWO_LINE_TITLE_BANDS: [(f64, f64, f64, f64); 2] =
    [(0.040, 0.80, 0.030, 0.100), (0.040, 0.80, 0.095, 0.160)];

fn better(a: &Cand, b: &Cand) -> bool {
    // Python tuple max: (score, confidence, name, raw, angle) compared
    // field-by-field, first non-equal field decides. A NaN operand is never
    // equal to anything, so it IS the first non-equal field and the
    // comparison stops there "not greater" — the incumbent wins. Falling
    // through to the tie-break chain (the old Equal fallback) would let
    // name/raw/angle replace Python's winner, and the recognizer callback
    // can supply a NaN confidence (NaN < 0.60 is false, so it passes the
    // absorb filter). A differing finite score still decides even when the
    // loser's confidence is NaN.
    match a.0.partial_cmp(&b.0) {
        Some(Ordering::Equal) => {}
        Some(o) => return o.is_gt(),
        None => return false,
    }
    match a.1.partial_cmp(&b.1) {
        Some(Ordering::Equal) => {}
        Some(o) => return o.is_gt(),
        None => return false,
    }
    (a.2.as_str(), a.3.as_str(), a.4) > (b.2.as_str(), b.3.as_str(), b.4)
}

/// `_batch_scene_titles(images)`; `recognize` is `_recognize_scene_strips`
/// minus the BGR swap (done here).
pub fn batch_scene_titles(
    images: &[Rgb],
    oracle: &Oracle,
    recognize: Recognize<'_>,
) -> Result<Vec<Title>, String> {
    let mut results: Vec<Vec<Cand>> = vec![vec![]; images.len()];
    let (strips, owners) = first_pass_strips(images);
    absorb(
        oracle,
        &owners,
        &vec![0; owners.len()],
        recognize_bgr(recognize, &strips)?,
        &mut results,
    );

    let tight_h: usize = env_flag("CARDSCAN_TIGHT_H", "128").parse().unwrap_or(128);
    let first_len = if env_flag("CARDSCAN_TITLE_FAST", "0") == "1" {
        1
    } else {
        TITLE_VARIANTS.len()
    };
    let (ts, to) = tight_pass_strips(images, &results, tight_h, first_len);
    if !ts.is_empty() {
        absorb(
            oracle,
            &to,
            &vec![0; to.len()],
            recognize_bgr(recognize, &ts)?,
            &mut results,
        );
    }

    let (ws, wo) = two_line_strips(images, &results, tight_h);
    if !ws.is_empty() {
        // ws is extended TWO strips at a time (lines.len() == 2 gate) and
        // recognize_bgr maps 1:1, so out has even length and every chunk is 2.
        let joined = join_line_pairs(&recognize_bgr(recognize, &ws)?);
        absorb(oracle, &wo, &vec![0; wo.len()], joined, &mut results);
    }

    let (rs, ro, ra) = rotated_strips(images, &results);
    if !rs.is_empty() {
        absorb(
            oracle,
            &ro,
            &ra,
            recognize_bgr(recognize, &rs)?,
            &mut results,
        );
    }

    Ok(results.into_iter().map(pick_title).collect())
}

/// Batch recognizer over RGB strips, including the PIL->cv2 channel swap.
fn recognize_bgr(recognize: Recognize<'_>, strips: &[Rgb]) -> Result<Vec<(String, f64)>, String> {
    if strips.is_empty() {
        return Ok(vec![]);
    }
    let bgr: Vec<Rgb> = strips.iter().map(Rgb::swap_rb).collect();
    recognize(&bgr)
}

/// Python `absorb`: keep candidate tuples that pass the raw/confidence gate.
fn absorb(
    oracle: &Oracle,
    owners: &[usize],
    angles: &[i32],
    out: Vec<(String, f64)>,
    results: &mut [Vec<Cand>],
) {
    for ((&o, &a), (raw, conf)) in owners.iter().zip(angles).zip(out) {
        if raw.is_empty() || conf < 0.60 {
            continue;
        }
        if let (Some(name), score) = oracle.find_card_by_ocr(&raw, names::NAME_MATCH_MIN) {
            results[o].push((score, conf, name, raw, a));
        }
    }
}

/// The two standard title strips (`x0`, `x1`, `y0`, `y1`, `target_h`).
const TITLE_VARIANTS: [(f64, f64, f64, f64, usize); 2] = [
    (0.030, 0.82, 0.025, 0.100, 96),
    (0.040, 0.80, 0.055, 0.120, 96),
];
/// Extra bands tried on cards whose first-pass title came back short
/// (<12 normalized chars) or empty, at `CARDSCAN_TIGHT_H`.
const TIGHT_EXTRA_BANDS: [(f64, f64, f64, f64); 3] = [
    (0.045, 0.80, 0.045, 0.140),
    (0.050, 0.80, 0.090, 0.170),
    (0.010, 0.95, 0.000, 0.090),
];

/// First pass: the standard strips (one variant with `CARDSCAN_TITLE_FAST`).
fn first_pass_strips(images: &[Rgb]) -> (Vec<Rgb>, Vec<usize>) {
    let variants: &[_] = if env_flag("CARDSCAN_TITLE_FAST", "0") == "1" {
        &TITLE_VARIANTS[..1]
    } else {
        &TITLE_VARIANTS[..]
    };
    let (mut strips, mut owners) = (vec![], vec![]);
    for (o, im) in images.iter().enumerate() {
        for &(x0, x1, y0, y1, th) in variants {
            if let Some(s) = title_strip_in(
                im,
                &TitleStrip {
                    x0,
                    x1,
                    y0,
                    y1,
                    target_h: th,
                },
            ) {
                strips.push(s);
                owners.push(o);
            }
        }
    }
    (strips, owners)
}

/// Tight pass: cards whose accepted title is still short (Python
/// `norm_name` char count < 12) get narrow strips at `CARDSCAN_TIGHT_H`.
fn tight_pass_strips(
    images: &[Rgb],
    results: &[Vec<Cand>],
    tight_h: usize,
    first_len: usize,
) -> (Vec<Rgb>, Vec<usize>) {
    let (mut ts, mut to) = (vec![], vec![]);
    for (o, cands) in results.iter().enumerate() {
        if !cands.is_empty()
            && cands
                .iter()
                .map(|c| names::norm_name(&c.2).chars().count())
                .max()
                .unwrap_or(0)
                >= 12
        {
            continue;
        }
        let mut extra: Vec<(f64, f64, f64, f64)> = TITLE_VARIANTS[first_len..]
            .iter()
            .map(|v| (v.0, v.1, v.2, v.3))
            .collect();
        extra.extend(TIGHT_EXTRA_BANDS);
        for (x0, x1, y0, y1) in extra {
            if let Some(s) = title_strip_in(
                &images[o],
                &TitleStrip {
                    x0,
                    x1,
                    y0,
                    y1,
                    target_h: tight_h,
                },
            ) {
                ts.push(s);
                to.push(o);
            }
        }
    }
    (ts, to)
}

/// Two-line titles. Frames that print the name in a large font with no
/// title bar (Secret Lair "The Zeta Set": "Oboro, Palace in / the
/// Clouds") wrap a long name onto a second line, so every single-line
/// strip reads only a fragment that matches no oracle name. Only cards
/// still unnamed pay for it: read the two line bands separately and match
/// their joined text (see [`join_line_pairs`]).
fn two_line_strips(
    images: &[Rgb],
    results: &[Vec<Cand>],
    tight_h: usize,
) -> (Vec<Rgb>, Vec<usize>) {
    let (mut ws, mut wo) = (vec![], vec![]);
    for (o, cands) in results.iter().enumerate() {
        if !cands.is_empty() {
            continue;
        }
        let lines: Vec<Rgb> = TWO_LINE_TITLE_BANDS
            .iter()
            .filter_map(|&(x0, x1, y0, y1)| {
                title_strip_in(
                    &images[o],
                    &TitleStrip {
                        x0,
                        x1,
                        y0,
                        y1,
                        target_h: tight_h,
                    },
                )
            })
            .collect();
        if lines.len() == 2 {
            ws.extend(lines);
            wo.push(o);
        }
    }
    (ws, wo)
}

/// Join the two per-line rec results of a wrapped title ("A B", min conf),
/// or blank the pair when either line failed to read.
fn join_line_pairs(out: &[(String, f64)]) -> Vec<(String, f64)> {
    let mut joined = vec![];
    for pair in out.chunks(2) {
        let ((a, ca), (b, cb)) = (&pair[0], &pair[1]);
        let ok = !a.trim().is_empty() && !b.trim().is_empty() && *ca >= 0.60 && *cb >= 0.60;
        joined.push(if ok {
            (format!("{} {}", a.trim(), b.trim()), ca.min(*cb))
        } else {
            (String::new(), 0.0)
        });
    }
    joined
}

/// Rotation pass: cards that never matched, at 90/-90/180
/// (`CARDSCAN_TITLE_ROTATE`, on by default).
fn rotated_strips(images: &[Rgb], results: &[Vec<Cand>]) -> (Vec<Rgb>, Vec<usize>, Vec<i32>) {
    let (mut rs, mut ro, mut ra) = (vec![], vec![], vec![]);
    if env_flag("CARDSCAN_TITLE_ROTATE", "1") != "1" {
        return (rs, ro, ra);
    }
    for (o, cands) in results.iter().enumerate() {
        if !cands.is_empty() {
            continue;
        }
        for angle in [90, -90, 180] {
            let r = images[o].rotate_right_angle(angle);
            let s = r.crop(
                ((r.w as f64) * 0.01) as i64,
                0,
                ((r.w as f64) * 0.95) as i64,
                ((r.h as f64) * 0.12) as i64,
            );
            if s.w < 8 || s.h < 4 {
                continue;
            }
            let s = s.autocontrast();
            let th = 160usize;
            let tw = py_round(s.w as f64 * th as f64 / s.h as f64).max(64) as usize;
            rs.push(s.resize_lanczos(tw, th));
            ro.push(o);
            ra.push(angle);
        }
    }
    (rs, ro, ra)
}

/// Per-card winner: Python tuple max (see [`better`]) over the candidates.
fn pick_title(cands: Vec<Cand>) -> Title {
    let mut best: Option<Cand> = None;
    for c in cands {
        if best.as_ref().is_none_or(|b| better(&c, b)) {
            best = Some(c);
        }
    }
    match best {
        None => Title {
            name: None,
            score: 0.0,
            raw: None,
            angle: 0,
        },
        Some((score, _c, name, raw, angle)) => Title {
            name: Some(name),
            score,
            raw: Some(raw),
            angle,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(score: f64, conf: f64, name: &str, raw: &str, angle: i32) -> Cand {
        (score, conf, name.to_string(), raw.to_string(), angle)
    }

    #[test]
    fn better_keeps_incumbent_on_nan_confidence_tie() {
        // Equal scores, NaN confidence from the recognizer callback (NaN
        // passes the `conf < 0.60` filter). Python stops at the first
        // non-equal field — NaN != 0.75 — so `a` is NOT greater even though
        // its name/raw/angle would win the tie-break chain.
        let a = cand(0.9, f64::NAN, "Zzz", "zzz", 180);
        let b = cand(0.9, 0.75, "Aaa", "aaa", 0);
        assert!(!better(&a, &b), "NaN conf must not replace the incumbent");
        assert!(
            !better(&b, &a),
            "finite conf is never greater than NaN either"
        );
    }

    #[test]
    fn better_finite_score_decides_over_nan_confidence() {
        // A differing finite score decides at the first field, regardless
        // of either candidate's confidence being NaN.
        assert!(better(
            &cand(0.95, f64::NAN, "A", "a", 0),
            &cand(0.90, 0.99, "Z", "z", 0)
        ));
        assert!(!better(
            &cand(0.90, 0.99, "A", "a", 0),
            &cand(0.95, f64::NAN, "Z", "z", 0)
        ));
    }

    #[test]
    fn better_rejects_nan_score_and_keeps_python_tie_breaks() {
        assert!(
            !better(
                &cand(f64::NAN, 0.9, "Z", "z", 0),
                &cand(0.9, 0.9, "A", "a", 0)
            ),
            "NaN score loses to any finite score"
        );
        assert!(
            !better(
                &cand(0.9, 0.9, "A", "a", 0),
                &cand(f64::NAN, 0.9, "Z", "z", 0)
            ),
            "finite score vs NaN score is 'not greater' too"
        );
        // All fields equal => not greater (max keeps the incumbent).
        assert!(!better(
            &cand(0.9, 0.8, "X", "x", 0),
            &cand(0.9, 0.8, "X", "x", 0)
        ));
        // The plain tie-break chain still works on finite, equal scores.
        assert!(better(
            &cand(0.9, 0.8, "B", "a", 0),
            &cand(0.9, 0.8, "A", "z", 0)
        ));
        assert!(better(
            &cand(0.9, 0.8, "A", "b", 0),
            &cand(0.9, 0.8, "A", "a", 0)
        ));
        assert!(better(
            &cand(0.9, 0.8, "A", "a", 1),
            &cand(0.9, 0.8, "A", "a", 0)
        ));
    }
}
