//! Differential harness for the in-process cardscan OCR (TOTORO mono scan).
//!
//!   `scan-ocr-eval <corpus_dir> <python_ref_dir> > rust.json`
//!
//! `corpus_dir/manifest.json`: `[{frame, boxes:[[x,y,w,h]..]}]`;
//! `python_ref_dir` holds `ref.json` + `strips/<frame>_<card>.png` from the
//! sidecar harness. Needs `ORT_DYLIB_PATH`, `SCRYBOX_OCR_MODEL_DIR`,
//! `SCRYBOX_CARDSCAN_DATA`.

use scrybox_server::cvscan::decode_rgb;
use scrybox_server::scan_ocr;
use scrybox_server::scan_ocr::names::Oracle;
use scrybox_server::scan_ocr::pil::Rgb;
use scrybox_server::scan_ocr::rec;
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

/// Harness failures surface on stderr with a non-zero exit (previously panics).
/// Diagnostics go through `writeln!(stderr)` — stdout is the machine-readable
/// JSON contract (SB012 exemption realised structurally, not by lint waiver).
type EvalResult<T> = Result<T, String>;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // A failure to emit the diagnostic cannot change the exit code we
            // are already reporting, so the write error is not worth a second
            // error channel.
            drop(writeln!(std::io::stderr(), "scan-ocr-eval: {e}"));
            ExitCode::FAILURE
        }
    }
}

fn run() -> EvalResult<()> {
    let argv: Vec<String> = std::env::args().collect();
    let (Some(corpus_arg), Some(refdir_arg)) = (argv.get(1), argv.get(2)) else {
        return Err("usage: scan-ocr-eval <corpus_dir> <python_ref_dir> > rust.json".to_string());
    };
    let corpus = PathBuf::from(corpus_arg);
    let refdir = PathBuf::from(refdir_arg);
    let manifest = read_manifest(&corpus)?;
    let eng = rec::engine().map_err(|e| format!("rec engine: {e}"))?;
    let oracle = scan_ocr::oracle().map_err(|e| format!("oracle: {e}"))?;
    warm_engine(&eng)?;
    let mut strips = StripParity::default();
    let mut out: Vec<Value> = Vec::new();
    let harness = Harness {
        corpus: &corpus,
        refdir: &refdir,
        eng: &eng,
        oracle,
    };
    for (frame_idx, item) in manifest.iter().enumerate() {
        out.push(evaluate_frame(&harness, frame_idx, item, &mut strips)?);
    }
    strips.report();
    let resize = check_cv_resize(&refdir)?;
    resize.report();
    let rendered = serde_json::to_string(&out).map_err(|e| format!("serialize output: {e}"))?;
    writeln!(std::io::stdout(), "{rendered}")
        .map_err(|e| format!("write rust.json to stdout: {e}"))?;
    Ok(())
}

fn read_manifest(corpus: &Path) -> EvalResult<Vec<Value>> {
    let manifest_path = corpus.join("manifest.json");
    let raw = std::fs::read(&manifest_path)
        .map_err(|e| format!("read {}: {e}", manifest_path.display()))?;
    serde_json::from_slice(&raw).map_err(|e| format!("parse {}: {e}", manifest_path.display()))
}

/// Warm the recognizer once like `init_ocr` does.
fn warm_engine(eng: &rec::RecEngine) -> EvalResult<()> {
    let blank = Rgb {
        w: 512,
        h: 64,
        px: vec![255; 512 * 64 * 3],
    };
    eng.recognize(&[blank])
        .map(|_| ())
        .map_err(|e| format!("warmup recognize: {e}"))
}

/// Byte-identity counters for the generated title strips vs the Python refs.
#[derive(Default)]
struct StripParity {
    equal: u32,
    compared: u32,
    max_diff: u8,
}

impl StripParity {
    /// Compares one generated strip against `strips/<frame>_<card>.png`.
    fn observe(&mut self, refdir: &Path, frame_idx: usize, card_idx: usize, strip: &Rgb) {
        let Ok(loaded) = image::open(refdir.join(format!("strips/{frame_idx}_{card_idx}.png")))
        else {
            return;
        };
        let reference = loaded.to_rgb8();
        self.compared += 1;
        if reference.width() as usize != strip.w || reference.height() as usize != strip.h {
            self.max_diff = 255;
            return;
        }
        let diff = max_channel_diff(reference.as_raw(), &strip.px);
        self.max_diff = self.max_diff.max(diff);
        if diff == 0 {
            self.equal += 1;
        }
    }

    fn report(self) {
        // Best-effort parity summary on stderr (stdout is the JSON contract);
        // a failed diagnostic cannot fail the harness.
        drop(writeln!(
            std::io::stderr(),
            "strips byte-identical {}/{} (max channel diff {})",
            self.equal,
            self.compared,
            self.max_diff
        ));
    }
}

/// Largest per-channel byte difference between two equal-length pixel buffers.
fn max_channel_diff(reference: &[u8], mine: &[u8]) -> u8 {
    reference
        .iter()
        .zip(mine)
        .map(|(left, right)| left.abs_diff(*right))
        .max()
        .unwrap_or(0)
}

/// Everything frame evaluation needs that stays constant across the corpus.
struct Harness<'a> {
    corpus: &'a Path,
    refdir: &'a Path,
    eng: &'a rec::RecEngine,
    oracle: &'a Oracle,
}

/// Replays one manifest frame: crops, strips, batch vs single recognition,
/// oracle matches — the JSON row the harness compares against ref.json.
fn evaluate_frame(
    harness: &Harness<'_>,
    frame_idx: usize,
    item: &Value,
    strips_parity: &mut StripParity,
) -> EvalResult<Value> {
    let frame_name = item
        .get("frame")
        .and_then(Value::as_str)
        .ok_or_else(|| "manifest: frame is not a string".to_string())?;
    let frame_path = harness.corpus.join(frame_name);
    let raw =
        std::fs::read(&frame_path).map_err(|e| format!("read {}: {e}", frame_path.display()))?;
    let decoded = decode_rgb(&raw).map_err(|e| format!("decode {}: {e}", frame_path.display()))?;
    let image = Rgb {
        w: decoded.w,
        h: decoded.h,
        px: decoded.px,
    };
    let crops = parse_boxes(item, &image)?;
    let mut strips: Vec<Rgb> = Vec::with_capacity(crops.len());
    for (card_idx, crop) in crops.iter().enumerate() {
        let strip = scan_ocr::title_strip_in(
            crop,
            &scan_ocr::TitleStrip {
                x0: 0.030,
                x1: 0.82,
                y0: 0.025,
                y1: 0.100,
                target_h: 96,
            },
        )
        .ok_or_else(|| format!("title_strip failed for frame {frame_idx} card {card_idx}"))?;
        strips_parity.observe(harness.refdir, frame_idx, card_idx, &strip);
        strips.push(strip);
    }
    let bgr: Vec<Rgb> = strips.iter().map(Rgb::swap_rb).collect();
    let t0 = Instant::now();
    let batch = harness
        .eng
        .recognize(&bgr)
        .map_err(|e| format!("batch recognize: {e}"))?;
    let t1 = Instant::now();
    let single: Vec<(String, f64)> = bgr
        .iter()
        .map(|strip| {
            harness
                .eng
                .recognize(std::slice::from_ref(strip))
                .map(|mut hits| hits.remove(0))
        })
        .collect::<Result<Vec<_>, String>>()
        .map_err(|e| format!("single recognize: {e}"))?;
    let t2 = Instant::now();
    let titles =
        scan_ocr::batch_scene_titles(&crops, harness.oracle, &|x| harness.eng.recognize(x))
            .map_err(|e| format!("batch_scene_titles: {e}"))?;
    let t3 = Instant::now();
    Ok(json!({
        "frame": item["frame"],
        "batch_strip": batch.iter().map(|(title, score)| json!([title, score])).collect::<Vec<_>>(),
        "single_strip": single.iter().map(|(title, score)| json!([title, score])).collect::<Vec<_>>(),
        "match": batch.iter().map(|(title, _)| {
            let (name, score) = harness.oracle.find_card_by_ocr(title, 0.9);
            json!([name, score])
        }).collect::<Vec<_>>(),
        "titles": titles.iter().map(|t| json!([t.name, t.score, t.raw, t.angle])).collect::<Vec<_>>(),
        "ms": {"batch_rec": (t1 - t0).as_secs_f64() * 1e3, "titles": (t3 - t2).as_secs_f64() * 1e3},
    }))
}

fn parse_boxes(item: &Value, image: &Rgb) -> EvalResult<Vec<Rgb>> {
    let boxes = item
        .get("boxes")
        .and_then(Value::as_array)
        .ok_or_else(|| "manifest: boxes is not an array".to_string())?;
    boxes
        .iter()
        .map(|entry| {
            let coords = entry
                .as_array()
                .ok_or_else(|| "manifest: box is not an array".to_string())?
                .iter()
                .map(Value::as_i64)
                .collect::<Option<Vec<i64>>>()
                .ok_or("manifest: box coords are not integers")?;
            let (left, top, width, height) = (coords[0], coords[1], coords[2], coords[3]);
            Ok(image.crop(left, top, left + width, top + height))
        })
        .collect()
}

/// `OpenCV` `INTER_LINEAR` parity on the Python strips (`ref/cv/<b>_{a,l,u}.png`).
#[derive(Default)]
struct ResizeParity {
    equal: u32,
    compared: u32,
    max_diff: u8,
}

impl ResizeParity {
    fn observe(&mut self, label: &str, reference: &[u8], mine: &[u8]) {
        let diff = max_channel_diff(reference, mine);
        self.compared += 1;
        self.max_diff = self.max_diff.max(diff);
        if diff == 0 {
            self.equal += 1;
        } else if self.compared - self.equal <= 3 {
            // Best-effort diff report on stderr (stdout is the JSON contract).
            drop(writeln!(std::io::stderr(), "cv diff {label} max {diff}"));
        }
    }

    fn report(self) {
        // Best-effort parity summary on stderr (stdout is the JSON contract).
        drop(writeln!(
            std::io::stderr(),
            "cv2.resize byte-identical {}/{} (max channel diff {})",
            self.equal,
            self.compared,
            self.max_diff
        ));
    }
}

fn check_cv_resize(refdir: &Path) -> EvalResult<ResizeParity> {
    let mut parity = ResizeParity::default();
    let Ok(entries) = std::fs::read_dir(refdir.join("strips")) else {
        return Ok(parity);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(stem) = path.file_stem() else {
            return Err(format!("{}: no file stem", path.display()));
        };
        let base = stem.to_string_lossy().to_string();
        let loaded = image::open(&path)
            .map_err(|e| format!("open {}: {e}", path.display()))?
            .to_rgb8();
        let src = Rgb {
            w: loaded.width() as usize,
            h: loaded.height() as usize,
            px: loaded.into_raw(),
        };
        for variant in ["a", "l", "u"] {
            let Ok(reference) = image::open(refdir.join(format!("cv/{base}_{variant}.png"))) else {
                continue;
            };
            let reference = reference.to_rgb8();
            let mine = scan_ocr::cvresize::resize_linear(
                &src,
                reference.width() as usize,
                reference.height() as usize,
            );
            parity.observe(&format!("{base}_{variant}"), reference.as_raw(), &mine.px);
        }
    }
    Ok(parity)
}
