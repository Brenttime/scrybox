//! #173 regression tests: `OpenCV` and buffer failures in the detector
//! propagate as `Err` instead of panicking the scan worker.

use super::{
    estimate_card_skew, mat_from, ones, rectify_rotated_card, scene_candidates, Gray, Rgb,
};

/// #173: a pixel buffer inconsistent with its dimensions used to hit
/// `mat_from`'s `.expect("mat")` and panic the scan worker; it must now
/// fail the scan with an error instead.
#[test]
fn malformed_frame_fails_scan_instead_of_panicking() {
    let bad = Rgb {
        w: 200,
        h: 300,
        px: vec![0; 10],
    };
    let r = std::panic::catch_unwind(|| rectify_rotated_card(&bad, 10.0));
    let r = r.expect("rectify_rotated_card must not panic on a malformed frame");
    let Err(err) = r else {
        panic!("malformed frame must be an Err");
    };
    assert!(err.contains("does not match 300x200x3"), "{err}");
}

#[test]
fn mat_from_rejects_length_mismatch() {
    assert!(mat_from(&[0u8; 5], 2, 2, 1).is_err());
    assert!(mat_from(&[0u8; 12], 2, 2, 3).is_ok());
    assert!(mat_from(&[], usize::MAX, 2, 1).is_err());
    // zero rows: the row width itself must not overflow or wrap.
    assert!(mat_from(&[], 0, usize::MAX, 2).is_err());
    // row width that does not fit OpenCV's i32 dimensions.
    assert!(mat_from(&[], 0, 1 << 31, 1).is_err());
}

/// The detector entry point validates the frame once instead of panicking
/// in a per-pixel pass.
#[test]
fn malformed_frame_fails_scene_candidates() {
    let bad = Rgb {
        w: 200,
        h: 300,
        px: vec![0; 10],
    };
    let g = Gray::pil_of(&bad);
    let r = std::panic::catch_unwind(|| scene_candidates(&bad, &g));
    let Err(err) = r.expect("scene_candidates must not panic") else {
        panic!("malformed frame must be an Err");
    };
    assert!(err.contains("does not match 300x200x3"), "{err}");
}

/// A real `OpenCV` error (negative size) is mapped, tagged with the op,
/// and propagated rather than unwrapped.
#[test]
fn opencv_error_is_propagated_with_op_name() {
    let Err(err) = ones(-1) else {
        panic!("negative kernel size must be an OpenCV error");
    };
    assert!(
        err.starts_with("OpenCV Mat::new_rows_cols_with_default failed:"),
        "{err}"
    );
}

/// The fallible signatures keep the success path: a blank frame still
/// yields zero skew and no rectification.
#[test]
fn skew_and_rectify_ok_on_valid_frame() {
    let (w, h) = (300usize, 420usize);
    let img = Rgb {
        w,
        h,
        px: vec![200; w * h * 3],
    };
    let g = Gray::pil_of(&img);
    assert!(estimate_card_skew(&g).unwrap().abs() < f64::EPSILON);
    let (none, rectified) = rectify_rotated_card(&img, 0.0).unwrap();
    assert!(none.is_none() && !rectified);
}

/// A short grey plane fails skew estimation instead of indexing past it.
#[test]
fn malformed_gray_fails_skew() {
    let bad = Gray {
        w: 200,
        h: 300,
        px: vec![0; 10],
    };
    let r = std::panic::catch_unwind(|| estimate_card_skew(&bad));
    let Err(err) = r.expect("estimate_card_skew must not panic") else {
        panic!("malformed plane must be an Err");
    };
    assert!(err.contains("does not match 300x200"), "{err}");
}
