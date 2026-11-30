//! Lane B unit 6b: `cvScan.js` twin — the `CollectorVision` scan pipeline
//! (cornelius corners → dewarp → milo embed → cosine sweep) plus
//! POST /api/scan-match (`routes/collection.js:279`), behind `RUST_ROUTES=scan_match`.
//!
//! Faithful port of `backend/src/cvScan.js` as verified against disk this
//! iteration (terminal cat — the file's internals are pinned by the harness
//! bench/scan-match-ab.mjs against the live Node lane):
//!
//!   * tensors are ImageNet-normalised **NCHW** planar float32 [1,3,size,size]
//!     under input name `image` (milo also outputs `embedding`; cornelius
//!     outputs `corners` + `presence` + `sharpness`, presence is unread);
//!   * `searchTopK` keeps Float32Array-rounded sims, insert-sorted;
//!   * `verified` is pinned false, the real gates are the winner-vs-neighbourhood
//!     `gap` (`GAP_FLOOR`, per-catalog ranks 2..11) → `notInCatalog`;
//!   * candidates are `{cardId, score, catalogLang}` deduped by the `_back`-
//!     stripped catalog id, topK 8, with the route then hydrating
//!     `{name, set, number, card}` from `card_cache` (Forward-to-Node on any
//!     would-fetch, the unit-6a hydration policy).
//!
//! ORT parity: run through the SAME libonnxruntime the container's
//! onnxruntime-node loads (`ORT_DYLIB_PATH`, `restart-rust-b.sh`) with
//! intra=inter=1, sequential — embeddings are BIT-IDENTICAL to Node
//! (sha256-pinned). Without `ORT_DYLIB_PATH` the whole route forwards: Node
//! answers with its own bundled runtime and the lane stays inert.
//!
//! Image twin: sharp/libvips (mozjpeg/spng + lanczos3 resize) on the Node leg
//! vs the image crate here. JPEG decoders differ ≤1 LSB and the two jpeg
//! ENCODERS (mozjpeg vs image) never agree byte-wise — accepted divergences
//! (decoded-crop compared instead of raw base64); scores are compared with a
//! tolerance, candidate ids / flags / booleans strictly.

const CORN_SIZE: usize = 384;
const EMBED_SIZE: usize = 448;
const MEAN: [f64; 3] = [0.485, 0.456, 0.406];
const STD: [f64; 3] = [0.229, 0.224, 0.225];
const SHARPNESS_GATE: f32 = 0.02;
/// Node's `gapFloor` default (`CV_SCAN_GAP_FLOOR` overrides — see
/// `gap_floor()`). The gap is the winner's sim minus the mean of the next
/// GAP_K-1 sims; below the floor the reply carries `notInCatalog: true`.
pub const GAP_FLOOR_DEFAULT: f64 = 0.10;
/// Rows sampled for the gap average (Node's `gapK`).
const GAP_K: usize = 11;
const TOP_K: usize = 8;
const MAX_SIDE: usize = 1200;
const CROP_SIDE: usize = 220;
const CROP_QUALITY: u8 = 70;

fn gap_floor() -> f64 {
    // Number(process.env.CV_SCAN_GAP || 0.10): unset/empty/garbage → 0.10,
    // JS Number() semantics on a numeric string otherwise.
    std::env::var("CV_SCAN_GAP")
        .ok()
        .filter(|s| !s.is_empty())
        .and_then(|s| js_number(&s))
        .unwrap_or(GAP_FLOOR_DEFAULT)
}

fn js_number(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() {
        return Some(0.0);
    }
    t.parse::<f64>().ok()
}

mod catalog;
mod engine;
mod image_twin;
mod match_pipeline;
mod route;

pub(crate) use catalog::ort_env;
pub use catalog::{
    built_langs, is_built, model_dir_pub, reload, suffix_lang, CatBuf, Catalog, IdStore, MmapF32,
};
pub(crate) use engine::{build_milo_session, embed_raw};
pub use engine::{
    node_base64_decode, order_quad, perspective_transform, search_top_k, warp_rgb, CatRows, Pt,
};
pub use image_twin::{decode_rgb, resize_fill, resize_lanczos3, resize_width, RawRgb};
pub use match_pipeline::{match_scan, score_cards, CropMode, MatchError, MatchReq, ScanJob};
pub(crate) use route::{fetch_card_by_id, now_ms, search_limiter};
pub use route::{handle_scan_match, spawn_warm, warm_requested};

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gap_floor_js_number_semantics() {
        // Number('')===0 but cvScan uses `|| 0.10` after Number() on an
        // empty env string: we treat empty/absent as the 0.10 default.
        // SAFETY: tests binary; this env var is read only by gap_floor() and
        // no other test in this binary touches CV_SCAN_GAP.
        unsafe { std::env::set_var("CV_SCAN_GAP", "") };
        assert_eq!(gap_floor(), GAP_FLOOR_DEFAULT);
        // SAFETY: same single-writer test as above.
        unsafe { std::env::set_var("CV_SCAN_GAP", "0.12") };
        assert_eq!(gap_floor(), 0.12);
        // SAFETY: same single-writer test as above.
        unsafe { std::env::set_var("CV_SCAN_GAP", "garbage") };
        assert_eq!(gap_floor(), GAP_FLOOR_DEFAULT);
        // SAFETY: same single-writer test as above.
        unsafe { std::env::remove_var("CV_SCAN_GAP") };
    }
}
