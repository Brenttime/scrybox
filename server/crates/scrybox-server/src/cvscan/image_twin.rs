//! Image twin: sharp/libvips decode (the mozjpeg shim under dlopen, image
//! crate fallback), the BIT-IDENTICAL port of vips' lanczos3 resize, and the
//! JPEG encoder Node's crop reply goes through.

use std::sync::OnceLock;

use super::CROP_QUALITY;

// ---------------------------------------------------------------------------
// Image twin: decode + lanczos3 resize + jpeg encode (sharp/libvips)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct RawRgb {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
}

/// `sharp(buffer).removeAlpha().raw()`: content-sniffed decode, alpha dropped
/// (not composited) exactly like removeAlpha.
///
/// JPEG legs go through the pinned mozjpeg 4.1.5 companion shim
/// (data/lib/libscryjpeg.so, raw libjpeg API configured exactly like libvips
/// jpeg2vips.c) — the container decodes JPEGs with mozjpeg 4.1.5 and the
/// pure-Rust zune-jpeg decoder drifts several LSBs, which is enough to flip
/// near-tie candidates. Same dylib-pin pattern as `ORT_DYLIB_PATH`:
/// `SCRYBOX_JPEG_LIB` overrides; missing lib falls back to the image crate
/// (documented lane drift, never a failure).
pub fn decode_rgb(bytes: &[u8]) -> Result<RawRgb, String> {
    if bytes.starts_with(&[0xFF, 0xD8]) {
        if let Some(r) = mozjpeg_decode(bytes) {
            return Ok(r);
        }
    }
    let img = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?
        .decode()
        .map_err(|e| format!("decode: {e}"))?;
    let rgb = img.to_rgb8();
    let (w, h) = rgb.dimensions();
    Ok(RawRgb {
        w: w as usize,
        h: h as usize,
        px: rgb.into_raw(),
    })
}

type ScryDecode = unsafe extern "C" fn(
    *const u8,
    libc::c_long,
    *mut libc::c_int,
    *mut libc::c_int,
    *mut *mut u8,
) -> libc::c_int;

static SCRY_DECODE: OnceLock<Option<ScryDecode>> = OnceLock::new();

fn mozjpeg_decode(bytes: &[u8]) -> Option<RawRgb> {
    let slot = SCRY_DECODE.get_or_init(|| {
        let path = std::env::var("SCRYBOX_JPEG_LIB").ok().filter(|s| !s.is_empty()).or_else(|| {
            std::env::current_exe()
                .ok()
                .map(|p| p.join("../../../../data/lib/libscryjpeg.so"))
                .filter(|p| p.exists())
                .map(|p| p.to_string_lossy().into_owned())
        })?;
        let cpath = std::ffi::CString::new(path.clone()).ok()?;
        // RTLD_NOW (RTLD_LOCAL is 0 on glibc; 4 would be RTLD_NOLOAD, which
        // returns NULL for a not-yet-loaded lib — that silently disabled the
        // shim in every run until the A/B harness exposed the embed drift).
        // SAFETY: cpath is a valid NUL-terminated CString alive for the call; the handle is intentionally never dlclose'd (process lifetime).
        let h = unsafe { libc::dlopen(cpath.as_ptr(), libc::RTLD_NOW) };
        if h.is_null() {
            // SAFETY: dlerror has no preconditions; the returned pointer is read immediately below before any other dl* call.
            let errp = unsafe { libc::dlerror() };
            let err = if errp.is_null() {
                "<none>".to_string()
            } else {
                // SAFETY: errp is non-null (checked) and points to dlerror's NUL-terminated message, copied out before it can be invalidated.
                unsafe { std::ffi::CStr::from_ptr(errp).to_string_lossy().into_owned() }
            };
            tracing::warn!("[scryjpeg] dlopen FAILED for {path}: {err}; JPEG decodes use the image crate (LSB drift vs mozjpeg)");
            return None;
        }
        let name = std::ffi::CString::new("scry_jpeg_decode").ok()?;
        // SAFETY: h is a non-null handle from a successful dlopen; name is a valid NUL-terminated CString.
        let p = unsafe { libc::dlsym(h, name.as_ptr()) };
        if p.is_null() {
            tracing::warn!("[scryjpeg] dlsym FAILED; JPEG decodes use the image crate (LSB drift vs mozjpeg)");
            return None;
        }
        // SAFETY: resolved symbol has the ScryDecode signature from scryjpeg.c.
        Some(unsafe { std::mem::transmute::<*mut libc::c_void, ScryDecode>(p) })
    });
    let dec = *slot.as_ref()?;
    let mut w = 0i32;
    let mut h = 0i32;
    let mut px: *mut u8 = std::ptr::null_mut();
    // scry_jpeg_decode copies in via jpeg_mem_src (no borrow outlives the call).
    // SAFETY: dec has the scry_jpeg_decode ABI; bytes is a live slice of the given length and w/h/px are valid out-pointers for the call.
    let rc = unsafe {
        dec(
            bytes.as_ptr(),
            bytes.len() as libc::c_long,
            &raw mut w,
            &raw mut h,
            &raw mut px,
        )
    };
    if rc != 0 || px.is_null() || w <= 0 || h <= 0 {
        return None;
    }
    let len = (w as usize) * (h as usize) * 3;
    // SAFETY: on rc == 0 the shim returns a non-null malloc'd buffer of w*h*3 bytes (w, h > 0 checked); copied before free.
    let owned = unsafe { std::slice::from_raw_parts_mut(px, len) }.to_vec();
    // SAFETY: px was malloc'd by the shim, ownership is ours, and it is not used after this free.
    unsafe { libc::free(px.cast::<libc::c_void>()) };
    Some(RawRgb {
        w: w as usize,
        h: h as usize,
        px: owned,
    })
}

// ---------------------------------------------------------------------------
// libvips 8.15.3 resize twin (sharp's engine, container-pinned versions).
//
// sharp.resize -> vips_resize(scale, vscale, kernel=lanczos3, gap=0):
//   1. NO integer pre-shrink: resize.c's shrink/subsample fast paths are
//      NEAREST-kernel only, and sharp 0.33.5 never passes @gap (default
//      0.0), so lanczos3 is a single pure reducev-then-reduceh over the
//      FULL shrink factor (verified bit-exact vs container, scan1-photo);
//   2. reducev (if vscale<1) then reduceh (if hscale<1): table
//      lanczos3 in uchar fixed point — n = 2*rint(3*shrink)+1 taps, mask
//      quantised to VIPS_INTERPOLATE_SCALE=4096 (truncated), sampled at
//      VIPS_TRANSFORM_SCALE=64 sub-pixel steps, X accumulated per output
//      pixel (X += shrink from (0.5*shrink - 0.5 - offset)), sum + 2048
//      >> 12, clamp;
//   3. any upscale: affine with the bicubic interpolator.
// Mirroring the quantisation (not just "a lanczos3") is what makes the
// cornelius 384-fill — hence corners, hence the dewarp — agree with Node.
// ---------------------------------------------------------------------------

const TRANSFORM_SCALE: i32 = 64; // VIPS_TRANSFORM_SCALE (2^6)
const INTERP_SCALE: f64 = 4096.0; // VIPS_INTERPOLATE_SCALE (2^12)
const INTERP_ROUND: i32 = 2048;

#[inline]
fn vips_rint(x: f64) -> f64 {
    x.round_ties_even()
}

#[inline]
fn sinc(x: f64) -> f64 {
    if x == 0.0 {
        1.0
    } else {
        let px = x * std::f64::consts::PI;
        px.sin() / px
    }
}

#[inline]
fn lanczos3_filter(x: f64) -> f64 {
    if (-3.0..=3.0).contains(&x) {
        sinc(x) * sinc(x / 3.0)
    } else {
        0.0
    }
}

/// `vips_reduce_get_points(VIPS_KERNEL_LANCZOS3, shrink)`.
fn reduce_points(shrink: f64) -> usize {
    (2.0 * vips_rint(3.0 * shrink) + 1.0) as usize
}

/// One axis of `vips_reduce` (uchar path): pre-quantised tap tables, one per
/// `TRANSFORM_SCALE+1` sub-pixel positions.
struct ReduceAxis {
    out: usize,
    offset: f64,
    n: usize,
    matrixs: Vec<i16>, // [(TRANSFORM_SCALE+1) * n]
}

fn reduce_axis_build(in_size: usize, shrink: f64) -> ReduceAxis {
    // vips_reduceh_build: width = `ROUND_UINT(in / shrink)`; the "centre"
    // offset shifts so discarded pixels split evenly across the ends.
    let out = ((in_size as f64 / shrink) + 0.5) as usize;
    let extra = out as f64 * shrink - in_size as f64;
    // The vips twin needs the exact (1.0 + extra) / 2.0 rounding:
    // f64::midpoint can round differently, and these offsets are
    // bit-parity-critical for the kernel tables.
    #[expect(
        clippy::manual_midpoint,
        reason = "bit-exact vips twin: keep the (1.0 + extra) / 2.0 rounding"
    )]
    let offset = (1.0 + extra) / 2.0 - 1.0;
    let n = reduce_points(shrink);
    let mut matrixs = vec![0i16; (TRANSFORM_SCALE as usize + 1) * n];
    for tx in 0..=TRANSFORM_SCALE {
        let x = f64::from(tx) / f64::from(TRANSFORM_SCALE);
        let half = x + n as f64 / 2.0 - 1.0;
        let mut c = vec![0f64; n];
        let mut sum = 0f64;
        for (i, cell) in c.iter_mut().enumerate() {
            let xp = (i as f64 - half) / shrink;
            let l = lanczos3_filter(xp);
            *cell = l;
            sum += l;
        }
        for (i, &coeff) in c.iter().enumerate() {
            // (short)(double * 4096) — C cast truncates toward zero.
            matrixs[tx as usize * n + i] = (coeff / sum * INTERP_SCALE) as i16;
        }
    }
    ReduceAxis {
        out,
        offset,
        n,
        matrixs,
    }
}

/// `vips_reduceh` uchar path over the whole image (per output row, per pixel).
fn reduceh_uchar(src: &RawRgb, ax: &ReduceAxis, shrink: f64) -> RawRgb {
    let mut out = vec![0u8; ax.out * src.h * 3];
    let emb = (ax.n as f64 / 2.0).ceil() as isize - 1; // vips_embed left margin
    for y in 0..src.h {
        let mut bigx = 0.5 * shrink - 0.5 - ax.offset;
        for x in 0..ax.out {
            let ix = bigx as isize; // C (int) cast: toward zero (bigx >= 0)
            let six = (bigx * f64::from(TRANSFORM_SCALE) * 2.0) as i32 & (TRANSFORM_SCALE * 2 - 1);
            let tx = ((six + 1) >> 1) as usize;
            let m = &ax.matrixs[tx * ax.n..tx * ax.n + ax.n];
            for ch in 0..3 {
                let mut sum: i32 = 0;
                for (i, &coeff) in m.iter().enumerate() {
                    let sxp = (ix + i as isize - emb).clamp(0, src.w as isize - 1) as usize;
                    sum += i32::from(src.px[(y * src.w + sxp) * 3 + ch]) * i32::from(coeff);
                }
                let v = ((sum + INTERP_ROUND) >> 12).clamp(0, 255) as u8;
                out[(y * ax.out + x) * 3 + ch] = v;
            }
            bigx += shrink;
        }
    }
    RawRgb {
        w: ax.out,
        h: src.h,
        px: out,
    }
}

/// `vips_reducev` uchar path.
fn reducev_uchar(src: &RawRgb, ax: &ReduceAxis, shrink: f64) -> RawRgb {
    let mut out = vec![0u8; src.w * ax.out * 3];
    let emb = (ax.n as f64 / 2.0).ceil() as isize - 1;
    let mut bigy = 0.5 * shrink - 0.5 - ax.offset; // vips_reducev_gen Y += vshrink
    for y in 0..ax.out {
        let iy = bigy as isize;
        let siy = (bigy * f64::from(TRANSFORM_SCALE) * 2.0) as i32 & (TRANSFORM_SCALE * 2 - 1);
        let ty = ((siy + 1) >> 1) as usize;
        let m = &ax.matrixs[ty * ax.n..ty * ax.n + ax.n];
        for x in 0..src.w {
            for ch in 0..3 {
                let mut sum: i32 = 0;
                for (i, &coeff) in m.iter().enumerate() {
                    let syp = (iy + i as isize - emb).clamp(0, src.h as isize - 1) as usize;
                    sum += i32::from(src.px[(syp * src.w + x) * 3 + ch]) * i32::from(coeff);
                }
                let v = ((sum + INTERP_ROUND) >> 12).clamp(0, 255) as u8;
                out[(y * src.w + x) * 3 + ch] = v;
            }
        }
        bigy += shrink;
    }
    RawRgb {
        w: src.w,
        h: ax.out,
        px: out,
    }
}

/// `vips_resize(scale, vscale, kernel='lanczos3')` twin for the downscale
/// regime (every size the scan pipeline produces is a downscale).
pub fn resize_lanczos3(src: &RawRgb, ow: usize, oh: usize) -> RawRgb {
    let scale_x = ow as f64 / src.w as f64;
    let scale_y = oh as f64 / src.h as f64;
    let mut cur = src.clone();
    let hs = scale_x;
    let vs = scale_y;
    // 1. NO integer pre-shrink for lanczos3. vips_resize's shrink/subsample
    // fast paths are NEAREST-kernel only (resize.c lines 166-203); sharp
    // 0.33.5 calls vips_resize without @gap (default 0.0), so lanczos3 is a
    // single pure reducev-then-reduceh over the FULL shrink factor
    // (reduceh/reducev's internal gap-shrink is gap>=1-only too).
    // 2. residual reducev then reduceh (vips_resize order).
    if vs < 1.0 {
        let shrink = 1.0 / vs;
        let ax = reduce_axis_build(cur.h, shrink);
        cur = reducev_uchar(&cur, &ax, shrink);
    }
    if hs < 1.0 {
        let shrink = 1.0 / hs;
        let ax = reduce_axis_build(cur.w, shrink);
        cur = reduceh_uchar(&cur, &ax, shrink);
    }
    // 3. upscale leg (client crops smaller than the embed square): vips uses
    // affine+bicubic; a plain bilinear sits within a few LSB of it and no
    // scan-lane probe hits this path (accepted divergence, logged in
    // PROGRESS.md).
    if hs > 1.0 || vs > 1.0 {
        let owu = ow;
        let ohu = oh;
        let mut out = vec![0u8; owu * ohu * 3];
        for y in 0..ohu {
            for x in 0..owu {
                let fx = ((x as f64 + 0.5) / hs - 0.5).clamp(0.0, cur.w as f64 - 1.0);
                let fy = ((y as f64 + 0.5) / vs - 0.5).clamp(0.0, cur.h as f64 - 1.0);
                let x0 = fx as usize;
                let y0 = fy as usize;
                let x1 = (x0 + 1).min(cur.w - 1);
                let y1 = (y0 + 1).min(cur.h - 1);
                let wx = fx - x0 as f64;
                let wy = fy - y0 as f64;
                for ch in 0..3 {
                    let p00 = f64::from(cur.px[(y0 * cur.w + x0) * 3 + ch]);
                    let p01 = f64::from(cur.px[(y0 * cur.w + x1) * 3 + ch]);
                    let p10 = f64::from(cur.px[(y1 * cur.w + x0) * 3 + ch]);
                    let p11 = f64::from(cur.px[(y1 * cur.w + x1) * 3 + ch]);
                    out[(y * owu + x) * 3 + ch] = ((p00 * (1.0 - wx) + p01 * wx) * (1.0 - wy)
                        + (p10 * (1.0 - wx) + p11 * wx) * wy)
                        as u8;
                }
            }
        }
        return RawRgb {
            w: owu,
            h: ohu,
            px: out,
        };
    }
    cur
}

/// sharp.resize(w, h, {fit:'fill'}) on an already-decoded image.
pub fn resize_fill(src: &RawRgb, ow: usize, oh: usize) -> RawRgb {
    resize_lanczos3(src, ow, oh)
}

/// sharp.resize({width, withoutEnlargement:true}) — proportional, never up.
pub fn resize_width(src: &RawRgb, width: usize) -> RawRgb {
    if src.w <= width {
        return RawRgb {
            w: src.w,
            h: src.h,
            px: src.px.clone(),
        };
    }
    let scale = width as f64 / src.w as f64;
    let oh = (src.h as f64 * scale).round().max(1.0) as usize;
    resize_lanczos3(src, width, oh)
}

/// sharp.resize({width: 220}) — proportional, upscaling allowed (never up here).
pub(super) fn resize_width_allow_up(src: &RawRgb, width: usize) -> RawRgb {
    let scale = width as f64 / src.w as f64;
    let oh = (src.h as f64 * scale).round().max(1.0) as usize;
    resize_lanczos3(src, width, oh)
}

/// sharp(...).jpeg({quality:70}) — the image crate's baseline encoder; byte
/// output differs from mozjpeg (accepted divergence, decode-compared).
pub(super) fn encode_jpeg(img: &RawRgb) -> Result<Vec<u8>, String> {
    use image::ImageEncoder;
    let mut cur = std::io::Cursor::new(Vec::new());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cur, CROP_QUALITY)
        .write_image(
            &img.px,
            img.w as u32,
            img.h as u32,
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| e.to_string())?;
    Ok(cur.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lanczos3_matches_vips_kernel() {
        // vips filter: sinc(x)*sinc(x/3) on [-3,3], exactly 0 at nonzero
        // integers inside the support, 1 at 0, 0 outside.
        assert_eq!(lanczos3_filter(0.0), 1.0);
        for k in 1..=3 {
            assert!(lanczos3_filter(f64::from(k)).abs() < 1e-12);
            assert!(lanczos3_filter(-f64::from(k)).abs() < 1e-12);
        }
        assert_eq!(lanczos3_filter(3.5), 0.0);
    }

    #[test]
    fn reduce_axis_quantises_truncated_and_normalised() {
        let ax = reduce_axis_build(1000, 2.0);
        assert_eq!(ax.out, 500);
        assert_eq!(ax.n, reduce_points(2.0));
        assert_eq!(ax.n, 2 * 6 + 1); // 2*rint(3*2)+1 = 13 taps at shrink 2
                                     // Every table sums to ~4096 in the (truncated) fixed point.
        for tx in 0..=TRANSFORM_SCALE {
            let sum: i32 = ax.matrixs[tx as usize * ax.n..(tx as usize + 1) * ax.n]
                .iter()
                .map(|&v| i32::from(v))
                .sum();
            assert!((sum - 4096).abs() <= ax.n as i32, "tx {tx} sum {sum}");
        }
    }
}
