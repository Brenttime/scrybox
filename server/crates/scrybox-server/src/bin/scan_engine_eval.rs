//! TOTORO mono scan2 differential runner: replays `requests.jsonl` written by
//! `bench/scan-engine/py_drive.py` through the in-process engine
//! (`scan_engine::handle`) and prints one JSON line per request.
//!
//! usage: `scan_engine_eval <diff_dir> > rust.jsonl`
//! Needs `ORT_DYLIB_PATH`, `SCRYBOX_JPEG_LIB`, `SCRYBOX_OCR_MODEL_DIR` and
//! `SCRYBOX_CARDSCAN_DATA` (oracle + printing indexes).

use scrybox_server::scan_engine;
use serde_json::Value;
use std::io::BufRead;
use std::io::Write;
use std::process::ExitCode;
use std::time::Instant;

/// Harness failures surface on stderr with a non-zero exit (previously panics).
/// Diagnostics go through `writeln!(stderr)` — stdout is the machine-readable
/// JSONL contract (SB012 exemption realised structurally, not by lint waiver).
type EvalResult = Result<(), String>;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // A failure to emit the diagnostic cannot change the exit code we
            // are already reporting, so the write error is not worth a second
            // error channel.
            let _ = writeln!(std::io::stderr(), "scan_engine_eval: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> EvalResult {
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(String::as_str) == Some("--decode") {
        return decode_dump(&argv);
    }
    let Some(dir) = argv.get(1) else {
        return Err("usage: scan_engine_eval <diff_dir> > rust.jsonl".to_string());
    };
    let t0 = Instant::now();
    scan_engine::engine().map_err(|e| format!("engine init: {e}"))?;
    writeln!(
        std::io::stderr(),
        "engine load {:.0} ms",
        t0.elapsed().as_secs_f64() * 1000.0
    )
    .map_err(|e| format!("progress line on stderr: {e}"))?;
    let requests_path = format!("{dir}/requests.jsonl");
    let file =
        std::fs::File::open(&requests_path).map_err(|e| format!("open {requests_path}: {e}"))?;
    for line in std::io::BufReader::new(file).lines() {
        let line = line.map_err(|e| format!("read {requests_path}: {e}"))?;
        replay_request(dir, &line)?;
    }
    report_memory();
    Ok(())
}

/// Raw RGB dump of the engine's JPEG decode (decoder parity check):
/// `scan_engine_eval --decode <in.jpg> <out.rgb>` prints "w h" on stdout.
fn decode_dump(argv: &[String]) -> EvalResult {
    let (Some(in_path), Some(out_path)) = (argv.get(2), argv.get(3)) else {
        return Err("usage: scan_engine_eval --decode <in.jpg> <out.rgb>".to_string());
    };
    let raw = std::fs::read(in_path).map_err(|e| format!("read {in_path}: {e}"))?;
    let img = scan_engine::scene::decode(&raw).map_err(|e| format!("decode {in_path}: {e}"))?;
    std::fs::write(out_path, &img.px).map_err(|e| format!("write {out_path}: {e}"))?;
    writeln!(std::io::stdout(), "{} {}", img.w, img.h)
        .map_err(|e| format!("write parity line to stdout: {e}"))?;
    Ok(())
}

/// Replays one requests.jsonl entry through the engine and prints its result.
fn replay_request(dir: &str, line: &str) -> EvalResult {
    let request: Value = serde_json::from_str(line).map_err(|e| format!("requests.jsonl: {e}"))?;
    let body_name = str_field(&request, "body")?;
    let path = str_field(&request, "path")?;
    let body_path = format!("{dir}/{body_name}");
    let body = std::fs::read(&body_path).map_err(|e| format!("read {body_path}: {e}"))?;
    let headers = request
        .get("headers")
        .and_then(Value::as_object)
        .ok_or_else(|| "requests.jsonl: headers is not an object".to_string())?
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string()))
        .collect::<Vec<(String, String)>>();
    let t = Instant::now();
    let (status, json) =
        scan_engine::handle("POST", &path, &headers, &body).ok_or("engine returned no response")?;
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    let record = serde_json::json!({"id": request["id"], "status": status, "ms": ms, "json": json});
    writeln!(std::io::stdout(), "{record}")
        .map_err(|e| format!("write rust.jsonl line to stdout: {e}"))?;
    Ok(())
}

/// Peak/current RSS lines from /proc/self/status (memory parity check).
fn report_memory() {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status
            .lines()
            .filter(|l| l.starts_with("VmHWM") || l.starts_with("VmRSS"))
        {
            // Best-effort memory report on stderr (stdout is the JSONL
            // contract); a failed diagnostic cannot fail the harness.
            let _ = writeln!(std::io::stderr(), "{line}");
        }
    }
}

fn str_field(v: &Value, key: &str) -> Result<String, String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("requests.jsonl: missing string field {key:?}"))
}
