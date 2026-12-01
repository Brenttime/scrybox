//! Card perspective warps: `_warp_card_quad`, the cv2 `warpPerspective`
//! twin and its cubic-interpolation kernel.

use super::{
    cvc, imgproc, norm2, order_card_quad, py_round_int, sub, Mat, MatTraitConst, Point2f, Quad,
    Rgb, Vector,
};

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
