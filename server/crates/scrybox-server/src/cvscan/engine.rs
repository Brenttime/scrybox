//! Geometry + ONNX execution engine: quad ordering, homography, dewarp,
//! NCHW tensor packing, session runs, cornelius detection, the top-k cosine
//! sweep, and Node-parity base64 decoding.

use super::catalog::{model_dir, ort_env};
use super::image_twin::{resize_fill, resize_width, RawRgb};
use super::{CORN_SIZE, EMBED_SIZE, MAX_SIDE, MEAN, SHARPNESS_GATE, STD};

// ---------------------------------------------------------------------------
// Geometry twins
// ---------------------------------------------------------------------------

/// A point in pixel space (dewarp source/destination corners).
#[derive(Clone, Copy, Debug)]
pub struct Pt {
    pub x: f64,
    pub y: f64,
}

/// orderQuad (shared/imgproc.mjs:546): atan2 sort about the centroid, the
/// min-x+y corner as TL, then the two-branch CW/CCW decision.
pub fn order_quad(p: [Pt; 4]) -> [Pt; 4] {
    let cx = (p[0].x + p[1].x + p[2].x + p[3].x) / 4.0;
    let cy = (p[0].y + p[1].y + p[2].y + p[3].y) / 4.0;
    let mut sorted = p;
    // imgproc.mjs: sort ASCENDING on atan2(y-cy, x-cx); Array#sort is stable.
    sorted.sort_by(|a, b| {
        (a.y - cy)
            .atan2(a.x - cx)
            .partial_cmp(&(b.y - cy).atan2(b.x - cx))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut tl_idx = 0usize;
    let mut min = f64::INFINITY;
    for (i, p) in sorted.iter().enumerate() {
        let score = p.x + p.y;
        if score < min {
            min = score;
            tl_idx = i;
        }
    }
    let tl = sorted[tl_idx];
    let next = sorted[(tl_idx + 1) % 4];
    let prev = sorted[(tl_idx + 3) % 4];
    if next.x - tl.x > prev.x - tl.x || prev.y - tl.y > next.y - tl.y {
        [tl, next, sorted[(tl_idx + 2) % 4], prev]
    } else {
        [tl, prev, sorted[(tl_idx + 2) % 4], next]
    }
}

/// perspectiveTransform (cvScan.js): 8x8 DLT with partial pivoting; null on a
/// zero pivot (the caller falls back to a plain 448 fill).
pub fn perspective_transform(src: &[Pt; 4], dst: &[Pt; 4]) -> Option<[f64; 8]> {
    let mut a = [[0f64; 8]; 8];
    let mut b = [0f64; 8];
    for i in 0..4 {
        let s = src[i];
        let d = dst[i];
        a[2 * i] = [s.x, s.y, 1.0, 0.0, 0.0, 0.0, -s.x * d.x, -s.y * d.x];
        b[2 * i] = d.x;
        a[2 * i + 1] = [0.0, 0.0, 0.0, s.x, s.y, 1.0, -s.x * d.y, -s.y * d.y];
        b[2 * i + 1] = d.y;
    }
    for col in 0..8 {
        let mut piv = col;
        for r in col + 1..8 {
            if a[r][col].abs() > a[piv][col].abs() {
                piv = r;
            }
        }
        a.swap(col, piv);
        b.swap(col, piv);
        let p = a[col][col];
        if p == 0.0 {
            return None;
        }
        // Copy of the pivot row so the elimination sweep below can walk the
        // target row with iterators (partial pivot row is read-only here).
        let pivot_row = a[col];
        for r in 0..8 {
            if r == col {
                continue;
            }
            let factor = a[r][col] / p;
            for (dst, &src) in a[r][col..].iter_mut().zip(&pivot_row[col..]) {
                *dst -= factor * src;
            }
            b[r] -= factor * b[col];
        }
    }
    let mut h = [0f64; 8];
    for r in 0..8 {
        h[r] = b[r] / a[r][r];
    }
    Some(h)
}

/// `warpRgb`: inverse-map the `EMBED_SIZE` square through the homography with
/// bilinear sampling (JS `sx|0` floor, edge clamps, out-of-quad stays black).
///
/// The eight homography coefficients keep the cvScan.js DLT names a..i
/// (row-major 3x3, translation last): the adjugate/determinant formulas below
/// are a direct transcription of the JS, where they carry the same names.
#[expect(
    clippy::many_single_char_names,
    reason = "homography coefficients a..i are transcribed from cvScan.js's DLT naming"
)]
pub fn warp_rgb(src: &[u8], sw: usize, sh: usize, m: &[f64; 8], size: usize) -> Vec<u8> {
    let [a, b, c, d, e, f, g, i] = *m;
    let det = a * (e - f * i) - b * (d - f * g) + c * (d * i - e * g);
    let inv = [
        (e - f * i) / det,
        (c * i - b) / det,
        (b * f - c * e) / det,
        (f * g - d) / det,
        (a - c * g) / det,
        (c * d - a * f) / det,
        (d * i - e * g) / det,
        (b * g - a * i) / det,
        (a * e - b * d) / det,
    ];
    let mut out = vec![0u8; size * size * 3];
    for y in 0..size {
        for x in 0..size {
            let den = inv[6] * x as f64 + inv[7] * y as f64 + inv[8];
            let sx = (inv[0] * x as f64 + inv[1] * y as f64 + inv[2]) / den;
            let sy = (inv[3] * x as f64 + inv[4] * y as f64 + inv[5]) / den;
            let o = (y * size + x) * 3;
            if !(sx >= 0.0 && sy >= 0.0 && sx <= sw as f64 - 1.0 && sy <= sh as f64 - 1.0) {
                continue;
            }
            let x0 = sx as usize; // sx | 0 — sx >= 0 here
            let y0 = sy as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let y1 = (y0 + 1).min(sh - 1);
            let fx = sx - x0 as f64;
            let fy = sy - y0 as f64;
            for ch in 0..3 {
                let p00 = f64::from(src[(y0 * sw + x0) * 3 + ch]);
                let p01 = f64::from(src[(y0 * sw + x1) * 3 + ch]);
                let p10 = f64::from(src[(y1 * sw + x0) * 3 + ch]);
                let p11 = f64::from(src[(y1 * sw + x1) * 3 + ch]);
                out[o + ch] = ((p00 * (1.0 - fx) + p01 * fx) * (1.0 - fy)
                    + (p10 * (1.0 - fx) + p11 * fx) * fy) as u8;
            }
        }
    }
    out
}

/// `toTensor`: ImageNet-normalised planar NCHW float32 [1,3,size,size]. JS
/// computes in double and rounds ONCE into the `Float32Array` — mirror that.
pub(super) fn to_tensor(rgb: &[u8], size: usize) -> Vec<f32> {
    let plane = size * size;
    let mut x = vec![0f32; 3 * plane];
    for p in 0..plane {
        x[p] = ((f64::from(rgb[p * 3]) / 255.0 - MEAN[0]) / STD[0]) as f32;
        x[plane + p] = ((f64::from(rgb[p * 3 + 1]) / 255.0 - MEAN[1]) / STD[1]) as f32;
        x[2 * plane + p] = ((f64::from(rgb[p * 3 + 2]) / 255.0 - MEAN[2]) / STD[2]) as f32;
    }
    x
}

pub(super) fn run_session(
    session: &std::sync::Mutex<ort::session::Session>,
    input: Vec<f32>,
    size: usize,
    outputs: &[&str],
) -> Result<Vec<Vec<f32>>, String> {
    let t = ort::value::Value::from_array((vec![1usize, 3, size, size], input))
        .map_err(|e| e.to_string())?;
    let mut guard = session.lock().map_err(|e| e.to_string())?;
    let outs = guard
        .run(ort::inputs! { "image" => t })
        .map_err(|e| e.to_string())?;
    outputs
        .iter()
        .map(|name| {
            // Outputs' Index impl PANICS on a missing name; a model that
            // lacks a named output is an error (same 500 downstream), not a
            // process panic on the blocking pool.
            let v = outs
                .get(*name)
                .ok_or_else(|| format!("milo: model has no output '{name}'"))?
                .try_extract_tensor::<f32>()
                .map_err(|e| e.to_string())?;
            Ok(v.1.to_vec())
        })
        .collect()
}

pub(super) struct Det {
    pub(super) rgb: Vec<u8>,
    pub(super) detected: bool,
    pub(super) sharpness: f32,
}

/// catalog.js `runEmbeddings`: a FRESH milo session per build, same
/// `intra=1/inter=1/sequential` config as `load_models` (verified
/// embeddings, iter-4 pin). Wrapped in a Mutex so `run_session` serves both.
pub(crate) fn build_milo_session() -> Result<std::sync::Mutex<ort::session::Session>, String> {
    let dir = model_dir().ok_or("no CV_MODEL_DIR")?;
    let env = ort_env()?;
    let mut b = ort::session::Session::builder(env).map_err(|e| e.to_string())?;
    b = b.with_intra_threads(1).map_err(|e| e.to_string())?;
    b = b.with_inter_threads(1).map_err(|e| e.to_string())?;
    b = b
        .with_parallel_execution(false)
        .map_err(|e| e.to_string())?;
    let s = b
        .commit_from_file(dir.join("milo.onnx"))
        .map_err(|e| e.to_string())?;
    Ok(std::sync::Mutex::new(s))
}

/// `sharp(448-fill).raw()` → `toTensor` → `session.run({image})` → embedding.
pub(crate) fn embed_raw(
    session: &std::sync::Mutex<ort::session::Session>,
    rgb: &[u8],
) -> Result<Vec<f32>, String> {
    let mut outs = run_session(
        session,
        to_tensor(rgb, EMBED_SIZE),
        EMBED_SIZE,
        &["embedding"],
    )?;
    outs.pop()
        .ok_or_else(|| "milo: no embedding output".to_string())
}

/// useClientCrop: an already-rectified browser crop is resized, not trusted.
pub(super) fn use_client_crop(decoded: &RawRgb) -> Det {
    let r = resize_fill(decoded, EMBED_SIZE, EMBED_SIZE);
    Det {
        rgb: r.px,
        detected: true,
        sharpness: 1.0,
    }
}

/// detectAndDewarp (cvScan.js:276): decode at most 1200 wide, cornelius on the
/// 384-fill, sharpness gate, orderQuad, homography, bilinear dewarp to 448.
/// Undetected (or a degenerate quad) falls back to the plain 448-fill of the
/// ORIGINAL frame — matching the pre-detector behaviour on purpose.
#[expect(
    clippy::float_cmp,
    reason = "exact pixel-coordinate equality mirrors cvScan.js's degenerate-quad check"
)]
pub(super) fn detect_and_dewarp(
    corn: &std::sync::Mutex<ort::session::Session>,
    decoded: &RawRgb,
) -> Result<Det, String> {
    let small = resize_fill(decoded, CORN_SIZE, CORN_SIZE);
    let out = run_session(
        corn,
        to_tensor(&small.px, CORN_SIZE),
        CORN_SIZE,
        &["corners", "sharpness"],
    )?;
    // Invariant: run_session yields exactly ONE tensor per requested name,
    // in order — out.len() == 2 by construction here.
    let corners = &out[0];
    // out.sharpness ? out.sharpness.data[0] : 1
    let sharpness = if out[1].is_empty() { 1.0 } else { out[1][0] };
    // JS `!(sharpness > gate)` — NaN sharpness also falls back, hence the
    // explicit is_nan arm (plain `<=` would let NaN through).
    if sharpness <= SHARPNESS_GATE || sharpness.is_nan() || corners.len() < 8 {
        return Ok(fallback_fill(decoded, sharpness));
    }
    let rgb1200 = resize_width(decoded, MAX_SIDE);
    let iw = rgb1200.w;
    let ih = rgb1200.h;
    let pts: Vec<Pt> = (0..4)
        .map(|k| Pt {
            x: (f64::from(corners[k * 2])) * iw as f64,
            y: (f64::from(corners[k * 2 + 1])) * ih as f64,
        })
        .collect();
    let quad = [pts[0], pts[1], pts[2], pts[3]];
    let ordered = order_quad(quad);
    if std::env::var("SCAN_DEBUG").is_ok() {
        // info (not debug): SCAN_DEBUG=1 must surface without also raising
        // the subscriber's level filter, preserving the old eprintln
        // behaviour of the env switch alone.
        tracing::info!("[dewarp] iw={iw} ih={ih} raw={corners:?} ordered={ordered:?}");
    }
    if ordered[0].x == ordered[1].x && ordered[0].y == ordered[1].y {
        return Ok(fallback_fill(decoded, sharpness));
    }
    // cvScan.js: dst = 0..EMBED_SIZE-1 (NOT 448) — the homography maps the
    // ordered quad onto the 447-pixel span, pixel-centre to pixel-centre.
    let dst = [
        Pt { x: 0.0, y: 0.0 },
        Pt {
            x: (EMBED_SIZE - 1) as f64,
            y: 0.0,
        },
        Pt {
            x: (EMBED_SIZE - 1) as f64,
            y: (EMBED_SIZE - 1) as f64,
        },
        Pt {
            x: 0.0,
            y: (EMBED_SIZE - 1) as f64,
        },
    ];
    let Some(m) = perspective_transform(&ordered, &dst) else {
        return Ok(fallback_fill(decoded, sharpness));
    };
    Ok(Det {
        rgb: warp_rgb(&rgb1200.px, iw, ih, &m, EMBED_SIZE),
        detected: true,
        sharpness,
    })
}

/// The plain 448-fill of the ORIGINAL frame (undetected / degenerate quad).
fn fallback_fill(decoded: &RawRgb, sharpness: f32) -> Det {
    let r = resize_fill(decoded, EMBED_SIZE, EMBED_SIZE);
    Det {
        rgb: r.px,
        detected: false,
        sharpness,
    }
}

/// The `n × dim` embedding rows swept by [`search_top_k`] — normally a borrow
/// of a [`Catalog`](super::catalog::Catalog)'s `cat` buffer plus its shape.
///
/// Invariant (upheld by every caller): `cat` is exactly `n * dim` long —
/// `load_catalog` validates both on-disk formats, which is what keeps the
/// `cat[off + d]` indexing in the sweep below panic-free.
pub struct CatRows<'a> {
    pub cat: &'a [f32],
    pub n: usize,
    pub dim: usize,
}

/// `searchTopK`: `Float32Array` sims (-inf for filtered rows), insert-sorted top-k.
///
/// Invariant (upheld by every caller): `k >= 1` — they pass
/// `top_k.max(GAP_K)`.
#[expect(
    clippy::needless_pass_by_value,
    reason = "CatRows is a by-value view struct (slices + counts); taking &CatRows only adds deref noise at the destructure"
)]
pub fn search_top_k(
    emb: &[f32],
    rows: CatRows<'_>,
    k: usize,
    allow: Option<&dyn Fn(usize) -> bool>,
) -> Vec<(usize, f32)> {
    let CatRows { cat, n, dim } = rows;
    let mut sims = vec![0f32; n];
    for (i, sim) in sims.iter_mut().enumerate() {
        if let Some(a) = allow {
            if !a(i) {
                *sim = f32::NEG_INFINITY;
                continue;
            }
        }
        let off = i * dim;
        let mut s = 0f64;
        for d in 0..dim {
            // .get() mirrors score_cards' dot loop: identical results for a
            // model-shaped query (len == dim), NaN instead of a panic for a
            // corrupt one.
            s += f64::from(emb.get(d).copied().unwrap_or(f32::NAN)) * f64::from(cat[off + d]);
        }
        *sim = s as f32;
    }
    let mut top: Vec<usize> = Vec::with_capacity(k);
    for i in 0..n {
        if top.len() < k {
            top.push(i);
            if top.len() == k {
                top.sort_by(|a, b| {
                    sims[*b]
                        .partial_cmp(&sims[*a])
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
            }
            continue;
        }
        if sims[i] <= sims[top[k - 1]] {
            continue;
        }
        let mut j = k - 1;
        while j > 0 && sims[top[j - 1]] < sims[i] {
            top[j] = top[j - 1];
            j -= 1;
        }
        top[j] = i;
    }
    top.into_iter().map(|i| (i, sims[i])).collect()
}

// ---------------------------------------------------------------------------
// Node Buffer.from(s, 'base64') tolerance: invalid characters are SKIPPED and
// decoding STOPS at the first '=' (padding). Node then decodes the surviving
// stream 4 chars → 3 bytes (2 chars → 1 byte, 3 → 2, lone 1 → dropped).
// ---------------------------------------------------------------------------

/// Node `Buffer.from(s, 'base64')` parity: invalid characters are skipped,
/// decoding stops at the first `=`, and the surviving stream decodes 4→3 /
/// 2→1 / 3→2 bytes (a lone 1 is dropped).
pub fn node_base64_decode(s: &str) -> Vec<u8> {
    const TBL: fn(u8) -> Option<u8> = |byte| match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let mut vals: Vec<u8> = Vec::with_capacity(s.len() / 4 * 3 + 4);
    for &byte in s.as_bytes() {
        if byte == b'=' {
            break;
        }
        if let Some(v) = TBL(byte) {
            vals.push(v);
        }
    }
    let mut out = Vec::with_capacity(vals.len() / 4 * 3 + 3);
    let mut pos = 0;
    while pos + 1 < vals.len() {
        let c0 = u32::from(vals[pos]);
        let c1 = u32::from(vals[pos + 1]);
        if pos + 3 < vals.len() {
            let c2 = u32::from(vals[pos + 2]);
            let c3 = u32::from(vals[pos + 3]);
            out.push(((c0 << 2) | (c1 >> 4)) as u8);
            out.push((((c1 & 0xf) << 4) | (c2 >> 2)) as u8);
            out.push((((c2 & 3) << 6) | c3) as u8);
        } else if pos + 2 < vals.len() {
            let c2 = u32::from(vals[pos + 2]);
            out.push(((c0 << 2) | (c1 >> 4)) as u8);
            out.push((((c1 & 0xf) << 4) | (c2 >> 2)) as u8);
        } else {
            out.push(((c0 << 2) | (c1 >> 4)) as u8);
        }
        pos += 4;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pt(x: f64, y: f64) -> Pt {
        Pt { x, y }
    }

    #[test]
    fn order_quad_clockwise_from_topleft() {
        // Shuffled TL,BR,TR,BL input of a square must come out TL,TR,BR,BL.
        let q = [
            pt(300.0, 500.0),
            pt(900.0, 100.0),
            pt(950.0, 520.0),
            pt(280.0, 90.0),
        ];
        let o = order_quad(q);
        assert_eq!((o[0].x, o[0].y), (280.0, 90.0)); // TL
        assert_eq!((o[1].x, o[1].y), (900.0, 100.0)); // TR
        assert_eq!((o[2].x, o[2].y), (950.0, 520.0)); // BR
        assert_eq!((o[3].x, o[3].y), (300.0, 500.0)); // BL
    }

    #[test]
    fn order_quad_matches_js_for_skew() {
        // Rotated-ish quad: imgproc.mjs branch (pNext.x - pTL.x > pPrev.x - pTL.x)
        // picks the CW order; the CCW branch is the mirror. Pinned against the
        // Node source by transcribing the comparator, so exercise both arms.
        let cw = [
            pt(10.0, 10.0),
            pt(100.0, 20.0),
            pt(90.0, 110.0),
            pt(5.0, 95.0),
        ];
        let o = order_quad(cw);
        assert_eq!((o[0].x, o[0].y), (10.0, 10.0));
        assert!(o[1].x > o[3].x, "TR right of BL");
        let ccw = [
            pt(10.0, 10.0),
            pt(105.0, 95.0),
            pt(90.0, 110.0),
            pt(100.0, 20.0),
        ];
        let o2 = order_quad(ccw);
        assert_eq!((o2[0].x, o2[0].y), (10.0, 10.0));
    }

    #[test]
    fn perspective_transform_identity_and_singular() {
        let s = [pt(0.0, 0.0), pt(1.0, 0.0), pt(1.0, 1.0), pt(0.0, 1.0)];
        let m = perspective_transform(&s, &s).unwrap();
        // H maps corners to themselves: [1,0,0, 0,1,0, 0,0] up to scale.
        assert!((m[0] - 1.0).abs() < 1e-9 && (m[4] - 1.0).abs() < 1e-9);
        assert!(m[6].abs() < 1e-9);
        // Degenerate quad (all same point) => null (Node returns null => fill).
        let d = [pt(1.0, 1.0); 4];
        assert!(perspective_transform(&d, &s).is_none());
    }

    #[test]
    fn node_base64_skips_invalid_and_stops_at_padding() {
        // Buffer.from('!!aGVsbG8=', 'base64') === Buffer.from('aGVsbG8') — the
        // '!'s are skipped, decoding STOPS at the first '='.
        assert_eq!(node_base64_decode("!!aGVsbG8="), b"hello".to_vec());
        assert_eq!(node_base64_decode("aGVsbG8="), b"hello".to_vec());
        assert_eq!(node_base64_decode("aGVsbG8"), b"hello".to_vec());
        // 2 valid chars => 1 byte; lone char dropped, exactly like Node.
        assert_eq!(node_base64_decode("aG="), b"h".to_vec());
        assert_eq!(node_base64_decode("a"), Vec::<u8>::new());
        // whitespace/newlines skipped (Node's whitespace tolerance).
        assert_eq!(node_base64_decode("aGVs\nbG8="), b"hello".to_vec());
    }

    #[test]
    fn search_top_k_float32_sims_and_insert_order() {
        // 2-dim toy catalog: rows along +x then noise; k=2.
        let emb = [1.0f32, 0.0];
        let cat = vec![
            0.9, 0.0, // 0.9
            1.0, 0.0, // 1.0
            0.0, 1.0, // 0.0
            0.95, 0.0, // 0.95
        ];
        let top = search_top_k(
            &emb,
            CatRows {
                cat: &cat,
                n: 4,
                dim: 2,
            },
            2,
            None,
        );
        assert_eq!(top[0].0, 1);
        assert_eq!(top[1].0, 3);
        // allow-filter rows get -inf and never enter.
        let allow = |i: usize| i != 1;
        let top2 = search_top_k(
            &emb,
            CatRows {
                cat: &cat,
                n: 4,
                dim: 2,
            },
            2,
            Some(&allow),
        );
        assert_eq!(top2[0].0, 3);
        assert_eq!(top2[1].0, 0);
    }
}
