//! #178: a scan whose requester disconnects mid-OCR must stop, write no
//! history and no identity-cache entry, and leave later scans exactly as if
//! it never arrived. Runs the real engine (OCR model + cardscan indexes),
//! like `scan_engine_golden`; the disconnect is simulated with
//! `CancelFlag::trip_after(k)`, which raises the flag while OCR batch `k`
//! is running (its checkpoint already passed), the case where no later
//! checkpoint exists.
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy; clippy allow-*-in-tests does not reach helpers)"
)]

use scrybox_server::scan_engine::{self, cancel::CancelFlag};
use serde_json::Value;
use std::path::PathBuf;

fn frame() -> Vec<u8> {
    // frame2.png: one card the golden test identifies (ok + exact id).
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/scan_engine/frame2.png");
    std::fs::read(p).unwrap()
}

fn scan(raw: &[u8], session: Option<&str>, cancel: &CancelFlag) -> (u16, Value) {
    let mut hdr = vec![("content-type".to_string(), "image/jpeg".to_string())];
    if let Some(s) = session {
        hdr.push(("x-scan-session".to_string(), s.to_string()));
    }
    scan_engine::handle_cancellable("POST", "/api/scan-frame", &hdr, raw, cancel).unwrap()
}

fn only_result(j: &Value) -> &Value {
    let r = j["results"].as_array().unwrap();
    assert_eq!(r.len(), 1, "{j}");
    &r[0]
}

fn history_count(r: &Value) -> i64 {
    r["history"]["entry"]["count"].as_i64().unwrap()
}

/// The identity part of a result (what the client acts on).
fn identity(r: &Value) -> Value {
    serde_json::json!([
        r["scene_number"],
        r["ok"],
        r["card"].get("id"),
        r["footer_ocr"],
        r["identified"]
    ])
}

fn engine_ready() -> bool {
    if scan_engine::engine().is_ok() {
        return true;
    }
    assert!(
        std::env::var("SCRYBOX_ALLOW_EVAL_SKIP").is_ok(),
        "scan engine assets missing; set SCRYBOX_ALLOW_EVAL_SKIP=1 to skip"
    );
    eprintln!("skip: scan engine assets not configured");
    false
}

// One test fn: the engine's history and identity cache are process-global,
// so the steps must run in this order.
#[test]
fn disconnect_mid_ocr_writes_nothing_and_changes_no_later_result() {
    if !engine_ready() {
        return;
    }
    let raw = frame();

    // --- history (session-less reads never touch the identity cache)
    let probe = CancelFlag::new();
    let (st, base) = scan(&raw, None, &probe);
    assert_eq!(st, 200, "{base}");
    let base_r = only_result(&base).clone();
    assert_eq!(base_r["ok"], Value::Bool(true), "{base}");
    let base_count = history_count(&base_r);
    let n = probe.checkpoints();
    assert!(n >= 1, "frame2 must run OCR");
    assert!(!probe.is_cancelled());

    // Disconnect during each OCR batch, including the last one.
    for k in 1..=n {
        let f = CancelFlag::trip_after(k);
        let (st, j) = scan(&raw, None, &f);
        assert_eq!(st, 499, "trip_after({k}) of {n}: {j}");
        assert_eq!(
            f.checkpoints(),
            k,
            "no OCR batch may start after the disconnect"
        );
    }

    let (st, again) = scan(&raw, None, &CancelFlag::new());
    assert_eq!(st, 200, "{again}");
    let again_r = only_result(&again);
    assert_eq!(
        identity(again_r),
        identity(&base_r),
        "result changed after cancelled scans"
    );
    assert_eq!(
        history_count(again_r),
        base_count + 1,
        "cancelled scans recorded history"
    );

    // --- identity cache (sessioned reads)
    let (st, first) = scan(&raw, Some("cancel-a"), &CancelFlag::new());
    assert_eq!(st, 200, "{first}");
    assert_eq!(first["timings"]["cached_cards"], 0, "{first}");
    let (_, second) = scan(&raw, Some("cancel-a"), &CancelFlag::new());
    let cached = second["timings"]["cached_cards"].as_i64().unwrap();
    assert!(
        cached >= 1,
        "frame2 must be a cache hit on re-read: {second}"
    );

    // A different session would clear the cache and seed its own entry if
    // the abandoned read were committed.
    let (st, j) = scan(&raw, Some("cancel-b"), &CancelFlag::trip_after(n));
    assert_eq!(st, 499, "{j}");

    let (st, third) = scan(&raw, Some("cancel-a"), &CancelFlag::new());
    assert_eq!(st, 200, "{third}");
    assert_eq!(
        third["timings"]["cached_cards"].as_i64().unwrap(),
        cached,
        "the abandoned frame changed the identity cache: {third}"
    );
    assert_eq!(identity(only_result(&third))[2], identity(&base_r)[2]);
}
