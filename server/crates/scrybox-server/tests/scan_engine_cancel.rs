//! #178: a scan whose requester disconnects mid-OCR must stop, write no
//! history and no identity-cache entry, and leave later scans exactly as if
//! it never arrived. Runs the real engine (OCR model + cardscan indexes),
//! like `scan_engine_golden`. Each step drives `scene::scan_frame` with its
//! OWN history and identity cache (no process-global state), and the
//! disconnect is simulated with `CancelFlag::trip_after(k)`, which raises
//! the flag while ORT batch `k` is running (its checkpoint already passed),
//! or with a pre-raised flag for the no-OCR paths (disconnect during
//! detection).
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy; clippy allow-*-in-tests does not reach helpers)"
)]

use scrybox_server::scan_engine::cancel::{CancelFlag, CANCELLED};
use scrybox_server::scan_engine::{self, scene, Engine};
use scrybox_server::scan_ocr::pil::Rgb;
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn frame2() -> Vec<u8> {
    // One card the golden test identifies (ok + exact id).
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/scan_engine/frame2.png");
    std::fs::read(p).unwrap()
}

struct Rig {
    eng: Arc<Engine>,
    history: Mutex<scene::History>,
    cache: scene::IdentityCache,
}

impl Rig {
    fn scan(
        &mut self,
        raw: &[u8],
        session: Option<&str>,
        cancel: &CancelFlag,
    ) -> Result<Map<String, Value>, String> {
        let eng = Arc::clone(&self.eng);
        let gate = || cancel.checkpoint();
        let rec = |s: &[Rgb]| eng.rec.recognize_checked(s, &gate);
        let call = |s: &Rgb| eng.rec.recognize_call_checked(s, &gate);
        let ctx = scene::Ctx {
            oracle: &eng.oracle,
            printings: &eng.printings,
            rec: &rec,
            rec_call: &call,
            history: &self.history,
            cancel,
        };
        scene::scan_frame(&ctx, &mut self.cache, raw, session.map(str::to_string))
    }
}

fn only_result(m: &Map<String, Value>) -> &Value {
    let r = m["results"].as_array().unwrap();
    assert_eq!(r.len(), 1, "{m:?}");
    &r[0]
}

fn history_count(r: &Value) -> i64 {
    r["history"]["entry"]["count"].as_i64().unwrap()
}

fn cached_cards(m: &Map<String, Value>) -> i64 {
    m["timings"]["cached_cards"].as_i64().unwrap()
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

#[expect(
    clippy::print_stderr,
    reason = "an opted-in skip must leave a `skip:` line in the run log"
)]
fn engine() -> Option<Arc<Engine>> {
    if let Ok(e) = scan_engine::engine() {
        return Some(e);
    }
    assert!(
        std::env::var("SCRYBOX_ALLOW_EVAL_SKIP").is_ok(),
        "scan engine assets missing; set SCRYBOX_ALLOW_EVAL_SKIP=1 to skip"
    );
    eprintln!("skip: scan engine assets not configured");
    None
}

fn assert_cancelled(got: Result<Map<String, Value>, String>, what: &str) {
    assert_eq!(got.err().as_deref(), Some(CANCELLED), "{what}");
}

/// History: session-less reads never touch the identity cache. Returns the
/// clean baseline result and its OCR checkpoint count N.
fn history_phase(rig: &mut Rig, raw: &[u8]) -> (Value, usize) {
    // --- history: session-less reads never touch the identity cache.
    let probe = CancelFlag::new();
    let base = rig.scan(raw, None, &probe).unwrap();
    let base_r = only_result(&base).clone();
    assert_eq!(base_r["ok"], Value::Bool(true), "{base:?}");
    assert_eq!(history_count(&base_r), 1, "first read records once");
    let n = probe.checkpoints();
    assert!(n >= 1, "frame2 must run OCR");
    assert!(!probe.is_cancelled(), "a clean read is never cancelled");

    // Disconnect during each ORT batch, including the LAST one (no later
    // checkpoint: only the commit point can stop the writes).
    for k in 1..=n {
        let f = CancelFlag::trip_after(k);
        let got = rig.scan(raw, None, &f);
        assert_cancelled(got, &format!("trip_after({k}) of {n}"));
        assert_eq!(
            f.checkpoints(),
            k,
            "an ORT batch started after the disconnect"
        );
    }

    let again = rig.scan(raw, None, &CancelFlag::new()).unwrap();
    let again_r = only_result(&again);
    assert_eq!(
        identity(again_r),
        identity(&base_r),
        "result changed after cancelled scans"
    );
    assert_eq!(
        history_count(again_r),
        2,
        "cancelled scans recorded history"
    );

    (base_r, n)
}

/// Identity cache (sessioned reads): abandoned frames leave it untouched.
fn cache_phase(rig: &mut Rig, raw: &[u8], n: usize, base_r: &Value) {
    // --- identity cache (sessioned reads).
    let first = rig.scan(raw, Some("cancel-a"), &CancelFlag::new()).unwrap();
    assert_eq!(cached_cards(&first), 0, "{first:?}");
    let second = rig.scan(raw, Some("cancel-a"), &CancelFlag::new()).unwrap();
    assert!(
        cached_cards(&second) >= 1,
        "frame2 must be a cache hit on re-read: {second:?}"
    );

    // Abandoned frames from another session: committed, any of these would
    // clear session A's entries (set_session) and seed their own.
    let got = rig.scan(raw, Some("cancel-b"), &CancelFlag::trip_after(n));
    assert_cancelled(got, "OCR path, last batch");
    let gone = CancelFlag::new();
    gone.cancel();
    let got = rig.scan(raw, Some("cancel-b"), &gone);
    assert_cancelled(got, "disconnect during detection");
    let got = rig.scan(&[], Some("cancel-b"), &gone);
    assert_cancelled(got, "empty upload, no OCR");
    // Session A all-cache-hit frame (todo empty, no OCR) abandoned.
    let got = rig.scan(raw, Some("cancel-a"), &gone);
    assert_cancelled(got, "cache-hit frame, no OCR");
    assert_eq!(gone.checkpoints(), 0, "no OCR on the no-OCR paths");

    let third = rig.scan(raw, Some("cancel-a"), &CancelFlag::new()).unwrap();
    assert_eq!(
        cached_cards(&third),
        cached_cards(&second),
        "an abandoned frame changed the identity cache: {third:?}"
    );
    assert_eq!(
        identity(only_result(&third))[2],
        identity(base_r)[2],
        "same card after the abandoned frames"
    );

    // A fresh uncached read: exactly one write since session A's first
    // (uncached) read, i.e. none from the abandoned frames above.
    let fresh = rig.scan(raw, None, &CancelFlag::new()).unwrap();
    assert_eq!(
        history_count(only_result(&fresh)),
        history_count(only_result(&first)) + 1,
        "abandoned frames recorded history"
    );
}

/// Route: `handle_cancellable` wires its flag into the recognizers.
fn route_phase(raw: &[u8], base_r: &Value) {
    // --- route: handle_cancellable wires its flag into the recognizers,
    // answers 499, and never leaves the scan lock held (the next request
    // on the same engine succeeds right away).
    let hdr = vec![("content-type".to_string(), "image/jpeg".to_string())];
    let f = CancelFlag::trip_after(1);
    let (st, j) =
        scan_engine::handle_cancellable("POST", "/api/scan-frame", &hdr, raw, &f).unwrap();
    assert_eq!(st, 499, "{j}");
    assert_eq!(
        f.checkpoints(),
        1,
        "route flag not wired to the recognizers"
    );
    let (st, j) = scan_engine::handle("POST", "/api/scan-frame", &hdr, raw).unwrap();
    assert_eq!(st, 200, "lock leaked or result broken: {j}");
    let after = j["results"].as_array().unwrap();
    assert_eq!(after.len(), 1, "{j}");
    assert_eq!(after[0]["card"].get("id"), base_r["card"].get("id"), "{j}");
}

#[test]
fn disconnect_mid_ocr_writes_nothing_and_changes_no_later_result() {
    // Cache freshness must not depend on runner speed: entries stay fresh
    // for the whole test. Single test fn in this binary, so no env race.
    std::env::set_var("CARDSCAN_IDENTITY_GAP_S", "3600");
    let Some(eng) = engine() else {
        return;
    };
    let raw = frame2();
    let mut rig = Rig {
        eng,
        history: Mutex::new(scene::History::default()),
        cache: scene::IdentityCache::default(),
    };
    let (base_r, n) = history_phase(&mut rig, &raw);
    cache_phase(&mut rig, &raw, n, &base_r);
    route_phase(&raw, &base_r);
}
