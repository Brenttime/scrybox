//! Whole-card sharpness, skew estimation and rotated-card rectification.

use super::{
    area, argmax, argmin, box_points, check_gray, check_rgb, contours, correction, cv, imgproc,
    mask_mat, mat_bytes, mat_from, min_area_rect, morph, norm2, py_round_int, sub, warp, CvResult,
    Gray, Mat, Point, RRect, Rgb, Size, Vector, WarpBorder,
};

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
    super::super::num::mean_f32(&lap)
}

fn dark_rect_candidates(g: &Gray, w: usize, h: usize) -> CvResult<Vec<(f64, RRect)>> {
    let dark_mask = mask_mat(g, |v| v < 120, 255)?;
    let kernel_size = 5.max(13.min(py_round_int(w.min(h) as f64 / 120.0))) as i32;
    let kernel = cv(
        imgproc::get_structuring_element(
            imgproc::MORPH_RECT,
            Size::new(kernel_size, kernel_size),
            Point::new(-1, -1),
        ),
        "get_structuring_element",
    )?;
    let closed_mask = morph(&dark_mask, imgproc::MORPH_CLOSE, &kernel, 2)?;
    let found = contours(&closed_mask, imgproc::RETR_EXTERNAL)?;
    let mut ranked: Vec<(f64, Vector<Point>)> = Vec::with_capacity(found.len());
    for contour in found.iter() {
        ranked.push((area(&contour)?, contour));
    }
    ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut out = vec![];
    for (contour_area, contour) in ranked {
        if contour_area < 0.20 * (w * h) as f64 {
            break;
        }
        let rotated = min_area_rect(&contour)?;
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
    Ok(out)
}

/// `estimate_card_skew(gray, (0, 0, w, h))` on a whole card plane.
/// Edge-line skew in degrees of the dominant vertical strokes (0 when the
/// frame lacks a strong rectangle or the fit is degenerate).
///
/// # Errors
///
/// A grey buffer inconsistent with its dimensions, or an `OpenCV` failure
/// in the dark-rectangle fallback.
pub fn estimate_card_skew(g: &Gray) -> CvResult<f64> {
    check_gray(g)?;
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
        return Ok(0.0);
    }
    let yd: Vec<f64> = ys.iter().map(|&v| f64::from(v)).collect();
    let (low, high) = (
        super::super::num::percentile_f64(&yd, 15.0),
        super::super::num::percentile_f64(&yd, 85.0),
    );
    let keep: Vec<usize> = (0..ys.len())
        .filter(|&i| f64::from(ys[i]) >= low && f64::from(ys[i]) <= high)
        .collect();
    if keep.len() < 12 {
        return Ok(0.0);
    }
    let slope = polyfit1(
        &keep.iter().map(|&i| xs[i]).collect::<Vec<_>>(),
        &keep.iter().map(|&i| ys[i]).collect::<Vec<_>>(),
    );
    let angle = slope.atan().to_degrees();
    if angle.abs() >= 3.0 {
        for (_a, r) in dark_rect_candidates(g, w, h)? {
            let corr = correction(r.w, r.h, r.angle);
            if corr.abs() <= 15.0 {
                return Ok(corr);
            }
        }
    }
    Ok(angle.clamp(-4.0, 4.0))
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
/// Returns `Ok((None, false))` when not rotated, when no card rectangle is
/// found, or when the final warp fails (the caller continues with the
/// unrotated crop, as Python does).
///
/// # Errors
///
/// An RGB buffer inconsistent with its dimensions, or an `OpenCV` failure
/// while locating the card rectangle (grey conversion,
/// masks, contours); the scan fails instead of the worker panicking.
pub fn rectify_rotated_card(img: &Rgb, skew: f64) -> CvResult<(Option<Rgb>, bool)> {
    if skew.abs() < 4.0 {
        return Ok((None, false));
    }
    check_rgb(img)?;
    // cv2.cvtColor(RGB2GRAY) — OpenCV's own weights, not Pillow's
    let mut gm = Mat::default();
    cv(
        imgproc::cvt_color_def(
            &mat_from(&img.px, img.h, img.w, 3)?,
            &mut gm,
            imgproc::COLOR_RGB2GRAY,
        ),
        "cvt_color(RGB2GRAY)",
    )?;
    let g = Gray {
        w: img.w,
        h: img.h,
        px: mat_bytes(&gm)?,
    };
    let Some((_a, r)) = dark_rect_candidates(&g, img.w, img.h)?.into_iter().next() else {
        return Ok((None, false));
    };
    let p = box_points(&r)?;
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
        return Ok((None, false));
    }
    Ok(
        match warp(img, &o, ow, oh, WarpBorder::Constant([255, 255, 255])) {
            Ok(r) => (Some(r), true),
            Err(_) => (None, false),
        },
    )
}
