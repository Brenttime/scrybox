//! `RapidOCR` 3.9.2 recognition-only path (`TextRecognizer` + `CTCLabelDecode`)
//! over the SAME PP-OCRv6_rec_small.onnx the sidecar ships, on the shared ort
//! runtime. Detection/classification are never used by cardscan
//! (`use_det=False, use_cls=False`), so only recognition is ported.

use super::cvresize::resize_linear;
use super::pil::Rgb;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Model filename inside the OCR model dir (`SCRYBOX_OCR_MODEL_DIR`) —
/// the SAME PP-OCRv6_rec_small.onnx the sidecar ships.
pub const REC_MODEL_FILE: &str = "PP-OCRv6_rec_small.onnx";
const IMG_H: usize = 48;
const IMG_W: usize = 320;
const BATCH: usize = 6;

pub struct RecEngine {
    session: Mutex<ort::session::Session>,
    chars: Vec<String>,
    output: String,
    input: String,
}

/// The shared recogniser. TOTORO mem: droppable (`unload`) so an idle
/// scanner returns the ORT session; the next `engine()` reloads it from the
/// same model file. A load error stays cached like the old `OnceLock` did.
static ENGINE: Mutex<Option<Result<Arc<RecEngine>, String>>> = Mutex::new(None);

/// Serialises cold-start loads so a burst of concurrent first scans builds
/// exactly one ORT session (each carries up to 8 intra-op threads — the
/// memory point of this module). Kept separate from `ENGINE` so the model
/// load never runs inside the cache lock.
static LOAD: Mutex<()> = Mutex::new(());

pub fn engine() -> Result<Arc<RecEngine>, String> {
    // Drop the guard BEFORE the match: a temporary in a match scrutinee
    // lives until the whole match ends, so on edition 2021 a guard held in
    // the scrutinee would still be locked when the `None` arm calls
    // `load_cached()`, which re-locks `ENGINE` on the same thread — and
    // `std::sync::Mutex` is not reentrant (cold-start deadlock).
    let cached = lock_engine()?.clone();
    match cached {
        Some(cached) => cached,
        None => load_cached(),
    }
}

/// Cached `ENGINE` guard type (kept named: the raw type trips
/// `type_complexity`).
type EngineCache<'a> = std::sync::MutexGuard<'a, Option<Result<Arc<RecEngine>, String>>>;

fn lock_engine() -> Result<EngineCache<'static>, String> {
    ENGINE
        .lock()
        .map_err(|e| format!("rec engine lock poisoned: {e}"))
}

/// Cold path: hold `LOAD` (NOT `ENGINE`) across `load()` so exactly one
/// thread builds a session; the winner publishes into `ENGINE`, everyone
/// else takes the first cached answer ("first answer wins", errors included).
fn load_cached() -> Result<Arc<RecEngine>, String> {
    // The guard is the serialiser: held across the whole load on purpose.
    // Every call inside this critical section returns `Result` (`load()`
    // map_errs every ort call; `Arc::new`/`format!` don't panic), so
    // poisoning can only mean a foreign bug — we surface it as an error
    // instead of reaching inside the poison (SB017).
    let _load_guard = LOAD
        .lock()
        .map_err(|e| format!("rec engine load lock poisoned: {e}"))?;
    if let Some(cached) = lock_engine()?.clone() {
        // Another thread finished its load while we waited for LOAD.
        return cached;
    }
    let r = load().map(Arc::new);
    let mut g = lock_engine()?;
    if let Some(existing) = g.as_ref() {
        // A concurrent unload+load published first — keep that answer.
        return existing.clone();
    }
    *g = Some(r.clone());
    r
}

/// Model dir: `SCRYBOX_OCR_MODEL_DIR`, else `<CV_MODEL_DIR>/ocr`.
pub fn model_dir() -> Option<PathBuf> {
    if let Ok(d) = std::env::var("SCRYBOX_OCR_MODEL_DIR") {
        if !d.is_empty() {
            return Some(PathBuf::from(d));
        }
    }
    crate::cvscan::model_dir_pub().map(|d| d.join("ocr"))
}

/// Python `str.splitlines()` (no keepends).
pub fn py_splitlines(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\r' => {
                if it.peek() == Some(&'\n') {
                    it.next();
                }
                out.push(std::mem::take(&mut cur));
            }
            '\n' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}'
            | '\u{2029}' => {
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The recogniser model's raw `character` metadata (the CTC dictionary
/// `build_client_index.py` ships as `rec-dict.<hash>.txt`).
pub fn model_character(path: &std::path::Path) -> Result<String, String> {
    let env = crate::cvscan::ort_env()?;
    let mut b = ort::session::Session::builder(env).map_err(|e| e.to_string())?;
    b = b.with_intra_threads(1).map_err(|e| e.to_string())?;
    let s = b
        .commit_from_file(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let meta = s.metadata().map_err(|e| e.to_string())?;
    let raw = meta
        .custom("character")
        .ok_or("rec model has no character metadata")?;
    Ok(raw)
}

/// Drop the cached recogniser (idle unload). In-flight users keep their
/// `Arc`; a cached load error is kept (nothing to free, same answer).
pub fn unload() -> bool {
    // A poisoned lock means a foreign panic under the lock; report "nothing
    // unloaded" rather than reaching inside the poison (SB017).
    let Ok(mut g) = ENGINE.lock() else {
        return false;
    };
    if matches!(g.as_ref(), Some(Ok(_))) {
        *g = None;
        true
    } else {
        false
    }
}

fn load() -> Result<RecEngine, String> {
    let dir = model_dir().ok_or("no OCR model dir")?;
    let env = crate::cvscan::ort_env()?;
    let threads: usize = std::env::var("CARDSCAN_OCR_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map_or(4, std::num::NonZeroUsize::get)
                .clamp(1, 8)
        });
    let eps = [ort::ep::CPU::default().with_arena_allocator(false).build()];
    let mut b = ort::session::Session::builder(env).map_err(|e| e.to_string())?;
    b = b.with_intra_threads(threads).map_err(|e| e.to_string())?;
    b = b.with_inter_threads(1).map_err(|e| e.to_string())?;
    b = b
        .with_execution_providers(&eps)
        .map_err(|e| e.to_string())?;
    let s = b
        .commit_from_file(dir.join(REC_MODEL_FILE))
        .map_err(|e| e.to_string())?;
    let meta = s.metadata().map_err(|e| e.to_string())?;
    let raw = meta
        .custom("character")
        .ok_or("rec model has no character metadata")?;
    let mut chars = py_splitlines(&raw);
    chars.push(" ".into());
    chars.insert(0, "blank".into());
    let input = s.inputs()[0].name().to_string();
    let output = s.outputs()[0].name().to_string();
    drop(meta);
    Ok(RecEngine {
        session: Mutex::new(s),
        chars,
        output,
        input,
    })
}

/// numpy `pairwise_sum` (float64) as used by `np.mean`.
fn np_pairwise_sum(a: &[f64]) -> f64 {
    let n = a.len();
    if n < 8 {
        let mut r = 0.0;
        for v in a {
            r += v;
        }
        r
    } else if n <= 128 {
        let mut r = [0f64; 8];
        r.copy_from_slice(&a[..8]);
        let mut i = 8;
        while i < n - (n % 8) {
            for j in 0..8 {
                r[j] += a[i + j];
            }
            i += 8;
        }
        let mut res = ((r[0] + r[1]) + (r[2] + r[3])) + ((r[4] + r[5]) + (r[6] + r[7]));
        while i < n {
            res += a[i];
            i += 1;
        }
        res
    } else {
        let mut n2 = n / 2;
        n2 -= n2 % 8;
        np_pairwise_sum(&a[..n2]) + np_pairwise_sum(&a[n2..])
    }
}

/// Python builtin `round(x, 5)` (correctly rounded decimal).
fn py_round5(x: f64) -> f64 {
    format!("{x:.5}").parse().unwrap_or(x)
}

/// numpy `ndarray.round(5)` on a float64 scalar.
fn np_round5(x: f64) -> f64 {
    (x * 1e5).round_ties_even() / 1e5
}

/// `TextRecognizer.resize_norm_img` into a CHW f32 slab of width `pad_w`.
fn resize_norm(img: &Rgb, max_wh_ratio: f64, out: &mut [f32]) {
    let img_w = (IMG_H as f64 * max_wh_ratio) as usize;
    let ratio = img.w as f64 / img.h as f64;
    let c = (IMG_H as f64 * ratio).ceil() as usize;
    let rw = if c > img_w { img_w } else { c };
    let r = resize_linear(img, rw, IMG_H);
    let plane = IMG_H * img_w;
    for y in 0..IMG_H {
        for x in 0..rw {
            let p = (y * rw + x) * 3;
            for ch in 0..3 {
                // astype(float32) / 255 - 0.5 / 0.5, all f32 numpy ops.
                let mut v = f32::from(r.px[p + ch]) / 255.0f32;
                v -= 0.5;
                v /= 0.5;
                out[ch * plane + y * img_w + x] = v;
            }
        }
    }
}

impl RecEngine {
    /// Vocabulary rows; index == class id, index 0 is the CTC blank.
    pub fn chars(&self) -> &[String] {
        &self.chars
    }

    /// `TextRecognizer.__call__` on a list of images (channel order as given;
    /// the sidecar passes BGR for scene strips, RGB for `ocr_name` reads).
    pub fn recognize(&self, imgs: &[Rgb]) -> Result<Vec<(String, f64)>, String> {
        self.recognize_checked(imgs, &|| Ok(()))
    }

    /// [`RecEngine::recognize`] that calls `before_batch` before every ORT
    /// batch and stops at its first `Err` (#178 cancellation). Batch order and
    /// membership are unchanged, so a hook that never fails changes nothing.
    ///
    /// # Errors
    ///
    /// The hook's error, or an ORT/decode failure.
    pub fn recognize_checked(
        &self,
        imgs: &[Rgb],
        before_batch: &dyn Fn() -> Result<(), String>,
    ) -> Result<Vec<(String, f64)>, String> {
        let count = imgs.len();
        let mut res = vec![(String::new(), 0.0f64); count];
        if count == 0 {
            return Ok(res);
        }
        let ratios: Vec<f64> = imgs.iter().map(|im| im.w as f64 / im.h as f64).collect();
        let mut idx: Vec<usize> = (0..count).collect();
        idx.sort_by(|&a, &b| {
            ratios[a]
                .partial_cmp(&ratios[b])
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut beg = 0;
        while beg < count {
            let end = (beg + BATCH).min(count);
            before_batch()?;
            let decoded = self.recognize_batch(imgs, &idx[beg..end])?;
            for (slot, value) in decoded.into_iter().enumerate() {
                res[idx[beg + slot]] = value;
            }
            beg = end;
        }
        Ok(res)
    }

    /// One padded, aspect-sorted batch through the ORT session, decoded via CTC.
    /// `members` holds the original image indices in this batch, in bucket order.
    fn recognize_batch(
        &self,
        imgs: &[Rgb],
        members: &[usize],
    ) -> Result<Vec<(String, f64)>, String> {
        let mut max_wh = IMG_W as f64 / IMG_H as f64;
        for &img_at in members {
            let height = imgs[img_at].h as f64;
            let width = imgs[img_at].w as f64;
            max_wh = max_wh.max(width * 1.0 / height);
        }
        let img_w = (IMG_H as f64 * max_wh) as usize;
        let per = 3 * IMG_H * img_w;
        let bn = members.len();
        let mut slab = vec![0f32; bn * per];
        for (slot, &img_at) in members.iter().enumerate() {
            resize_norm(
                &imgs[img_at],
                max_wh,
                &mut slab[slot * per..(slot + 1) * per],
            );
        }
        let tensor = ort::value::Value::from_array((vec![bn, 3, IMG_H, img_w], slab))
            .map_err(|e| e.to_string())?;
        let (shape, probs) = {
            let mut session = self.session.lock().map_err(|e| e.to_string())?;
            let outs = session
                .run(ort::inputs! { self.input.as_str() => tensor })
                .map_err(|e| e.to_string())?;
            let (logit_shape, logit_values) = outs[self.output.as_str()]
                .try_extract_tensor::<f32>()
                .map_err(|e| e.to_string())?;
            (
                logit_shape
                    .iter()
                    .map(|&dim| dim as usize)
                    .collect::<Vec<_>>(),
                logit_values.to_vec(),
            )
        };
        // Logits are [batch, T, classes]; any other shape (or zero
        // classes) is a broken-model error, not an indexing panic.
        let tn = *shape
            .get(1)
            .ok_or_else(|| format!("rec logits rank {}", shape.len()))?;
        let cn = *shape
            .get(2)
            .ok_or_else(|| format!("rec logits rank {}", shape.len()))?;
        if cn == 0 {
            return Err("rec logits have zero classes".to_string());
        }
        let decoded = (0..members.len())
            .map(|slot| self.ctc_decode(&probs[slot * tn * cn..(slot + 1) * tn * cn], tn, cn))
            .collect();
        Ok(decoded)
    }

    fn ctc_decode(&self, p: &[f32], tn: usize, cn: usize) -> (String, f64) {
        let mut ids = Vec::with_capacity(tn);
        let mut mx = Vec::with_capacity(tn);
        for t in 0..tn {
            let row = &p[t * cn..(t + 1) * cn];
            let (mut bi, mut bv) = (0usize, row[0]);
            for (j, &v) in row.iter().enumerate().skip(1) {
                if v > bv {
                    bi = j;
                    bv = v;
                }
            }
            ids.push(bi);
            mx.push(bv);
        }
        let mut text = String::new();
        let mut confs = Vec::new();
        for t in 0..tn {
            if t > 0 && ids[t] == ids[t - 1] {
                continue;
            }
            if ids[t] == 0 {
                continue;
            }
            text.push_str(self.chars.get(ids[t]).map_or("", String::as_str));
            confs.push(py_round5(f64::from(mx[t])));
        }
        if confs.is_empty() {
            confs.push(0.0);
        }
        let mean = np_pairwise_sum(&confs) / confs.len() as f64;
        (text, np_round5(mean))
    }

    /// `RapidOCR.__call__(img, use_det=False, use_cls=False, use_rec=True)`
    /// on an ndarray (no channel conversion; max/min side bounds applied).
    pub fn recognize_call(&self, img: &Rgb) -> Result<(String, f64), String> {
        self.recognize_call_checked(img, &|| Ok(()))
    }

    /// [`RecEngine::recognize_call`] with the per-batch `before_batch` gate.
    ///
    /// # Errors
    ///
    /// The hook's error, or an ORT/decode failure.
    pub fn recognize_call_checked(
        &self,
        img: &Rgb,
        before_batch: &dyn Fn() -> Result<(), String>,
    ) -> Result<(String, f64), String> {
        let mut im = img.clone();
        let (h, w) = (im.h as f64, im.w as f64);
        if h.max(w) > 2000.0 {
            let ratio = if h > w { 2000.0 / h } else { 2000.0 / w };
            let rh = (((h * ratio) as i64 as f64) / 32.0).round_ties_even() as usize * 32;
            let rw = (((w * ratio) as i64 as f64) / 32.0).round_ties_even() as usize * 32;
            im = resize_linear(&im, rw.max(1), rh.max(1));
        }
        let (h, w) = (im.h as f64, im.w as f64);
        if h.min(w) < 30.0 {
            let ratio = if h < w { 30.0 / h } else { 30.0 / w };
            let rh = (((h * ratio) as i64 as f64) / 32.0).round_ties_even() as usize * 32;
            let rw = (((w * ratio) as i64 as f64) / 32.0).round_ties_even() as usize * 32;
            im = resize_linear(&im, rw.max(1), rh.max(1));
        }
        Ok(self
            .recognize_checked(std::slice::from_ref(&im), before_batch)?
            .remove(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitlines_matches_python() {
        assert_eq!(py_splitlines("a\nb\r\nc\x0bd\n"), vec!["a", "b", "c", "d"]);
        assert_eq!(py_splitlines("a\n\nb"), vec!["a", "", "b"]);
    }

    #[test]
    fn numpy_mean_and_rounding() {
        let v: Vec<f64> = (0..11).map(|i| 0.9 + f64::from(i) * 0.001).collect();
        let m = np_pairwise_sum(&v) / v.len() as f64;
        assert!((m - 0.905).abs() < 1e-12);
        assert_eq!(py_round5(0.123_456_789), 0.12346);
        assert_eq!(np_round5(0.999_995), 1.0);
    }

    /// Regression (review round 2): `engine()` used to hold the `ENGINE`
    /// `MutexGuard` as a match-scrutinee temporary, which lives until the
    /// whole match ends, so the cold path (`None` cache -> `load_cached()`)
    /// re-locked `ENGINE` on the same thread and hung the first scan after
    /// boot and after every idle `unload()`. If this test *hangs* instead
    /// of passing, the guard-lifetime bug is back.
    #[test]
    fn engine_cold_load_unload_reload_does_not_deadlock() {
        // Force the cold cache: this first call must take the
        // None -> load_cached() path that previously self-deadlocked.
        *lock_engine().expect("engine cache lock") = None;
        match engine() {
            Ok(eng) => {
                // Warm path answers from the cache without reloading.
                assert!(Arc::ptr_eq(&eng, &engine().expect("warm re-read")));
                // Idle unload, then scan again — the after-idle sequence.
                assert!(unload(), "Some(Ok) cache must be droppable");
                assert!(engine().is_ok(), "reload after unload must succeed");
            }
            Err(e) => {
                // No model dir in this test env: the cold path still ran
                // (that is what the deadlock guarded), the error is cached
                // "first answer wins", and unload keeps cached errors.
                assert!(!unload(), "cached load error must survive unload: {e}");
                assert!(engine().is_err());
            }
        }
    }
}
