//! #230: set-code digits are not collector numbers, at the scene-batch
//! boundary. A fake recognizer reads every footer strip as the set-code
//! line `M21·EN`; main's parse proved Shock M21 #21 from it (code m21 +
//! "number" 21). The batch must instead stop that owner unresolved
//! (`code_digits`), with no hint and no `choices`, so neither a later stage
//! nor the per-card fallback can answer a different printing.
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy)"
)]

use scrybox_server::scan_engine::cancel::CancelFlag;
use scrybox_server::scan_engine::printings::Printings;
use scrybox_server::scan_engine::scene;
use scrybox_server::scan_ocr::names::Oracle;
use scrybox_server::scan_ocr::pil::Rgb;
use scrybox_server::scan_ocr::Title;
use serde_json::{Map, Value};
use std::sync::Mutex;

fn printings(idx: &str) -> (tempfile::TempDir, Oracle, Printings) {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("oracle_titles.json"), r#"["Shock"]"#).unwrap();
    std::fs::write(d.path().join("printing_index.json"), idx).unwrap();
    std::fs::write(
        d.path().join("printing_index.meta.json"),
        r#"{"set_codes":["plst","m21","sta"]}"#,
    )
    .unwrap();
    let mut oracle = Oracle::load(d.path()).unwrap();
    let p = Printings::load(d.path(), &mut oracle).unwrap();
    (d, oracle, p)
}

/// One Shock card through `batch_scene_printings`, every strip read as `text`.
fn batch(
    oracle: &Oracle,
    p: &Printings,
    text: &str,
) -> (Option<Map<String, Value>>, Map<String, Value>) {
    let rec = |s: &[Rgb]| -> Result<Vec<(String, f64)>, String> {
        Ok(s.iter().map(|_| (text.to_string(), 0.99)).collect())
    };
    let call = |_: &Rgb| -> Result<(String, f64), String> { Ok((text.to_string(), 0.99)) };
    let history = Mutex::new(scene::History::default());
    let cancel = CancelFlag::new();
    let ctx = scene::Ctx {
        oracle,
        printings: p,
        rec: &rec,
        rec_call: &call,
        history: &history,
        cancel: &cancel,
    };
    let title = Title {
        name: Some("Shock".into()),
        score: 1.0,
        raw: Some("Shock".into()),
        angle: 0,
    };
    let (mut hints, mut ev) =
        scene::batch_scene_printings(&ctx, &[Rgb::new(488, 680)], &[title]).unwrap();
    (hints.remove(0), ev.remove(0))
}

#[test]
fn a_set_code_line_never_proves_its_digits() {
    let (_d, oracle, p) = printings(
        r#"{"m21:21":{"id":"m21-21","name":"Shock","set":"m21","num":"21"},
            "sta:21":{"id":"sta-21","name":"Shock","set":"sta","num":"21"},
            "sta:44":{"id":"sta-44","name":"Shock","set":"sta","num":"44"}}"#,
    );
    let (hint, ev) = batch(&oracle, &p, "M21·EN");
    assert!(hint.is_none(), "main proved M21 #21 here: {hint:?}");
    assert_eq!(ev.get("code_digits"), Some(&Value::Bool(true)), "{ev:?}");
    // A real number next to the code still proves, as before.
    let (hint, _) = batch(&oracle, &p, "044/281 C STA·EN");
    assert_eq!(
        hint.and_then(|h| h.get("id").cloned()),
        Some(Value::from("sta-44"))
    );
}

#[test]
fn a_set_code_line_never_offers_choices_from_its_digits() {
    // M21 #21 and its plst twin 'M21-21' are one physical footer: main
    // offered them as choices from 'M21·EN' alone.
    let (_d, oracle, p) = printings(
        r#"{"m21:21":{"id":"m21-21","name":"Shock","set":"m21","num":"21"},
            "plst:M21-21":{"id":"plst-21","name":"Shock","set":"plst","num":"M21-21"},
            "sta:44":{"id":"sta-44","name":"Shock","set":"sta","num":"44"}}"#,
    );
    let (hint, ev) = batch(&oracle, &p, "M21·EN");
    assert!(hint.is_none(), "{hint:?}");
    assert!(
        ev.get("choices").is_none(),
        "main offered choices here: {ev:?}"
    );
    assert_eq!(ev.get("code_digits"), Some(&Value::Bool(true)), "{ev:?}");
}
