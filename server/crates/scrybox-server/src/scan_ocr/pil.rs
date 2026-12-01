//! Pillow 12.x image ops the cardscan sidecar runs on title/footer strips,
//! ported bit-exactly: `Image.crop`, `ImageOps.autocontrast` (cutoff=0),
//! `Image.resize(.., LANCZOS)` (libImaging/Resample.c 8bpc fixed point) and
//! the lossless right-angle `Image.rotate(.., expand=True)` transposes.

/// Packed RGB8 image (row-major, 3 bytes/pixel).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rgb {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
}

impl Rgb {
    pub fn new(w: usize, h: usize) -> Rgb {
        Rgb {
            w,
            h,
            px: vec![0; w * h * 3],
        }
    }

    /// PIL `crop((l, t, r, b))`: out-of-bounds area is zero filled.
    #[must_use]
    pub fn crop(&self, l: i64, t: i64, r: i64, b: i64) -> Rgb {
        let cw = (r - l).max(0) as usize;
        let ch = (b - t).max(0) as usize;
        let mut out = Rgb::new(cw, ch);
        for row in 0..ch {
            let sy = t + row as i64;
            if sy < 0 || sy >= self.h as i64 {
                continue;
            }
            for col in 0..cw {
                let sx = l + col as i64;
                if sx < 0 || sx >= self.w as i64 {
                    continue;
                }
                let s_off = (sy as usize * self.w + sx as usize) * 3;
                let d_off = (row * cw + col) * 3;
                out.px[d_off..d_off + 3].copy_from_slice(&self.px[s_off..s_off + 3]);
            }
        }
        out
    }

    /// `ImageOps.autocontrast(img)` with defaults (per-band histogram LUT).
    #[must_use]
    #[expect(
        clippy::chunks_exact_to_as_chunks,
        reason = "as_chunks changes empty-input semantics; the stride-3 walk mirrors Pillow's band split"
    )]
    pub fn autocontrast(&self) -> Rgb {
        let mut hist = [[0u64; 256]; 3];
        for p in self.px.chunks_exact(3) {
            for c in 0..3 {
                hist[c][p[c] as usize] += 1;
            }
        }
        let mut lut = [[0u8; 256]; 3];
        for c in 0..3 {
            let h = &hist[c];
            let lo = (0..256).find(|&i| h[i] != 0).unwrap_or(256) as i64;
            let hi = (0..256).rev().find(|&i| h[i] != 0).map_or(-1, |v| v as i64);
            if hi <= lo {
                for (i, slot) in lut[c].iter_mut().enumerate() {
                    *slot = i as u8;
                }
            } else {
                let scale = 255.0f64 / (hi - lo) as f64;
                let offset = -(lo as f64) * scale;
                for (i, slot) in lut[c].iter_mut().enumerate() {
                    // Python int() truncates toward zero.
                    let v = (i as f64 * scale + offset).trunc() as i64;
                    *slot = v.clamp(0, 255) as u8;
                }
            }
        }
        let mut out = self.clone();
        for p in out.px.chunks_exact_mut(3) {
            for c in 0..3 {
                p[c] = lut[c][p[c] as usize];
            }
        }
        out
    }

    /// `Image.resize((w, h), Image.LANCZOS)` (default box, no `reducing_gap`).
    #[must_use]
    pub fn resize_lanczos(&self, w: usize, h: usize) -> Rgb {
        if w == self.w && h == self.h {
            return self.clone();
        }
        let hf = axis_filter(self.w, w);
        let mut vf = axis_filter(self.h, h);
        let need_h = w != self.w;
        let need_v = h != self.h;
        let ybox_first = vf.bounds[0];
        let ybox_last = vf.bounds[(h - 1) * 2] + vf.bounds[(h - 1) * 2 + 1];
        let src_owned;
        let mut src: &Rgb = self;
        if need_h {
            for i in 0..h {
                vf.bounds[i * 2] -= ybox_first;
            }
            let th = ybox_last - ybox_first;
            src_owned = horizontal_pass(self, w, th, ybox_first, &hf);
            src = &src_owned;
        } else {
            src_owned = Rgb::new(0, 0);
            let _ = &src_owned;
        }
        if !need_v {
            return src.clone();
        }
        vertical_pass(src, h, &vf)
    }

    /// `Image.rotate(angle, expand=True)` for angle in {90, -90, 180}
    /// (Pillow short-circuits these to exact transposes; positive = CCW).
    #[must_use]
    #[expect(
        clippy::panic,
        reason = "callers only ever pass 0, ±90 or 180 (batch_scene_titles is the sole producer of Title.angle and picks from that set); any other angle is a programming error"
    )]
    pub fn rotate_right_angle(&self, angle: i32) -> Rgb {
        match angle.rem_euclid(360) {
            0 => self.clone(),
            180 => {
                let mut o = Rgb::new(self.w, self.h);
                transpose_pixels(self, &mut o, |y, x| (self.w - 1 - x, self.h - 1 - y));
                o
            }
            // ROTATE_90 (CCW): (x, y) -> (y, W-1-x)
            90 => {
                let mut o = Rgb::new(self.h, self.w);
                transpose_pixels(self, &mut o, |y, x| (y, self.w - 1 - x));
                o
            }
            // ROTATE_270 (CW): (x, y) -> (H-1-y, x)
            270 => {
                let mut o = Rgb::new(self.h, self.w);
                transpose_pixels(self, &mut o, |y, x| (self.h - 1 - y, x));
                o
            }
            // INFALLIBLE: rem_euclid(360) maps every multiple of 90 onto
            // 0|90|180|270, and no caller outside that set exists.
            _ => panic!("rotate_right_angle: unsupported angle {angle}"),
        }
    }

    /// RGB -> BGR channel swap (`cv2.cvtColor(.., COLOR_RGB2BGR)`).
    #[must_use]
    #[expect(
        clippy::chunks_exact_to_as_chunks,
        reason = "as_chunks changes empty-input semantics; the stride-3 swap mirrors the C twin"
    )]
    pub fn swap_rb(&self) -> Rgb {
        let mut o = self.clone();
        for p in o.px.chunks_exact_mut(3) {
            p.swap(0, 2);
        }
        o
    }
}

const PRECISION_BITS: u32 = 32 - 8 - 2;

#[inline]
fn clip8(v: i32) -> u8 {
    (v >> PRECISION_BITS).clamp(0, 255) as u8
}

fn sinc(x: f64) -> f64 {
    if x == 0.0 {
        return 1.0;
    }
    let x = x * std::f64::consts::PI;
    x.sin() / x
}

fn lanczos(x: f64) -> f64 {
    // Pillow: truncated sinc, support 3.
    if (-3.0..3.0).contains(&x) {
        sinc(x) * sinc(x / 3.0)
    } else {
        0.0
    }
}

/// Resample.c `precompute_coeffs` + `normalize_coeffs_8bpc`.
/// Returns (bounds [xmin, xmax]*, int coefficients, ksize).
fn precompute_coeffs(
    in_size: usize,
    in0: f64,
    in1: f64,
    out_size: usize,
) -> (Vec<usize>, Vec<i32>, usize) {
    let support_base = 3.0f64;
    let scale = (in1 - in0) / out_size as f64;
    let filterscale = if scale < 1.0 { 1.0 } else { scale };
    let support = support_base * filterscale;
    let ksize = support.ceil() as usize * 2 + 1;
    let mut kk = vec![0f64; out_size * ksize];
    let mut bounds = vec![0usize; out_size * 2];
    let ss = 1.0 / filterscale;
    for xx in 0..out_size {
        let center = in0 + (xx as f64 + 0.5) * scale;
        let mut ww = 0.0;
        // C (int) cast truncates toward zero.
        let mut xmin = (center - support + 0.5) as i64;
        if xmin < 0 {
            xmin = 0;
        }
        let mut xmax = (center + support + 0.5) as i64;
        if xmax > in_size as i64 {
            xmax = in_size as i64;
        }
        xmax -= xmin;
        let n = xmax as usize;
        let k = &mut kk[xx * ksize..(xx + 1) * ksize];
        for (x, slot) in k[..n].iter_mut().enumerate() {
            let w = lanczos((x as f64 + xmin as f64 - center + 0.5) * ss);
            *slot = w;
            ww += w;
        }
        if ww != 0.0 {
            for slot in &mut k[..n] {
                *slot /= ww;
            }
        }
        k[n..].fill(0.0);
        bounds[xx * 2] = xmin as usize;
        bounds[xx * 2 + 1] = xmax as usize;
    }
    let ik = kk
        .iter()
        .map(|&k| {
            let s = k * (1u64 << PRECISION_BITS) as f64;
            if k < 0.0 {
                (-0.5 + s) as i32
            } else {
                (0.5 + s) as i32
            }
        })
        .collect();
    (bounds, ik, ksize)
}

/// Fixed-point window sum for one output pixel: `k` taps at `stride`-byte
/// pitch starting at `base` (the inner loop of Resample.c's H/V resample).
fn window_sum(px: &[u8], base: usize, stride: usize, k: &[i32]) -> [i32; 3] {
    let mut ss = [1i32 << (PRECISION_BITS - 1); 3];
    for (i, &kk) in k.iter().enumerate() {
        let s = base + i * stride;
        for (acc, &p) in ss.iter_mut().zip(&px[s..s + 3]) {
            *acc = acc.wrapping_add(i32::from(p) * kk);
        }
    }
    ss
}

/// One resample axis's precomputed filter: bounds `[xmin, xmax]*`, the
/// fixed-point coefficients, and the per-output-pixel kernel stride.
struct AxisFilter {
    bounds: Vec<usize>,
    coefs: Vec<i32>,
    ksize: usize,
}

/// Resample.c `precompute_coeffs` + `normalize_coeffs_8bpc` for a full
/// `in_size -> out_size` axis starting at 0.
fn axis_filter(in_size: usize, out_size: usize) -> AxisFilter {
    let (bounds, coefs, ksize) = precompute_coeffs(in_size, 0.0, in_size as f64, out_size);
    AxisFilter {
        bounds,
        coefs,
        ksize,
    }
}

/// Resample.c `HResample` over the cropped vertical range
/// `[ybox_first, ybox_first + th)` (the crop offsets the source rows).
fn horizontal_pass(src: &Rgb, w: usize, th: usize, ybox_first: usize, filt: &AxisFilter) -> Rgb {
    let mut out = Rgb::new(w, th);
    for y in 0..th {
        let srow = (y + ybox_first) * src.w * 3;
        for x in 0..w {
            let xmin = filt.bounds[x * 2];
            let xmax = filt.bounds[x * 2 + 1];
            let k = &filt.coefs[x * filt.ksize..x * filt.ksize + xmax];
            let ss = window_sum(&src.px, srow + xmin * 3, 3, k);
            let d = (y * w + x) * 3;
            for (slot, &v) in out.px[d..d + 3].iter_mut().zip(&ss) {
                *slot = clip8(v);
            }
        }
    }
    out
}

/// Resample.c `VResample` on an already-horizontal-passed image.
fn vertical_pass(src: &Rgb, h: usize, filt: &AxisFilter) -> Rgb {
    let mut out = Rgb::new(src.w, h);
    let row_pitch = src.w * 3;
    for y in 0..h {
        let ymin = filt.bounds[y * 2];
        let ymax = filt.bounds[y * 2 + 1];
        let k = &filt.coefs[y * filt.ksize..y * filt.ksize + ymax];
        for x in 0..src.w {
            let ss = window_sum(&src.px, (ymin * src.w + x) * 3, row_pitch, k);
            let d = (y * src.w + x) * 3;
            for (slot, &v) in out.px[d..d + 3].iter_mut().zip(&ss) {
                *slot = clip8(v);
            }
        }
    }
    out
}

/// Copy every source pixel to its `(x, y) -> (nx, ny)` destination.
fn transpose_pixels(src: &Rgb, dst: &mut Rgb, map: impl Fn(usize, usize) -> (usize, usize)) {
    for y in 0..src.h {
        for x in 0..src.w {
            let s = (y * src.w + x) * 3;
            let (nx, ny) = map(y, x);
            let d = (ny * dst.w + nx) * 3;
            dst.px[d..d + 3].copy_from_slice(&src.px[s..s + 3]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autocontrast_stretches_each_band() {
        let img = Rgb {
            w: 2,
            h: 1,
            px: vec![10, 0, 7, 20, 255, 7],
        };
        let o = img.autocontrast();
        assert_eq!(o.px, vec![0, 0, 7, 255, 255, 7]);
    }

    #[test]
    fn rotate_90_is_ccw() {
        // 2x1: [A B] -> CCW -> column [B; A]
        let img = Rgb {
            w: 2,
            h: 1,
            px: vec![1, 1, 1, 2, 2, 2],
        };
        let o = img.rotate_right_angle(90);
        assert_eq!((o.w, o.h), (1, 2));
        assert_eq!(o.px, vec![2, 2, 2, 1, 1, 1]);
        let o = img.rotate_right_angle(-90);
        assert_eq!(o.px, vec![1, 1, 1, 2, 2, 2]);
    }

    #[test]
    fn lanczos_identity_and_constant() {
        let img = Rgb {
            w: 5,
            h: 4,
            px: vec![77; 60],
        };
        let o = img.resize_lanczos(13, 9);
        assert!(o.px.iter().all(|&v| v == 77));
    }
}
