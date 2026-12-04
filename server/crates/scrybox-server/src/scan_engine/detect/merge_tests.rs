//! `merge` edge-band unit tests.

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
