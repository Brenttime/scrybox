//! Behaviour tests of scene-batch card scanning.

use super::*;
use crate::scan_engine::cancel::CancelFlag;
use crate::scan_engine::printings::Printings;
use crate::scan_ocr::names::Oracle;

/// A printings index with one unique and one two-printing title.
fn index(dir: &std::path::Path) -> (Oracle, Printings) {
    std::fs::write(
        dir.join("oracle_titles.json"),
        r#"["Lightning Bolt","Shock"]"#,
    )
    .unwrap();
    let card = |id: &str, name: &str, set: &str, num: &str| {
        format!(
            r#""{set}:{num}":{{"id":"{id}","name":"{name}","set":"{set}","num":"{num}","image":"https://img/{id}","set_name":"{set}","rarity":"common"}}"#
        )
    };
    let idx = format!(
        "{{{},{},{}}}",
        card("a1", "Lightning Bolt", "lea", "161"),
        card("b1", "Shock", "m19", "156"),
        card("b2", "Shock", "m20", "160")
    );
    std::fs::write(dir.join("printing_index.json"), idx).unwrap();
    let mut oracle = Oracle::load(dir).unwrap();
    let printings = Printings::load(dir, &mut oracle).unwrap();
    (oracle, printings)
}

/// #222: a card whose printing is already known (batch-resolved, or a
/// unique title) never reads a per-card footer, so its crop is never
/// deskewed and the payload reports skew as not measured.
#[test]
fn known_printing_reports_skew_unmeasured_without_footer_ocr() {
    let d = tempfile::tempdir().unwrap();
    let (oracle, printings) = index(d.path());
    let no_ocr = |_: &[Rgb]| -> Result<Vec<(String, f64)>, String> {
        panic!("no footer OCR for a known printing")
    };
    let no_call = |_: &Rgb| -> Result<(String, f64), String> {
        panic!("no footer OCR for a known printing")
    };
    let history = std::sync::Mutex::new(History::default());
    let cancel = CancelFlag::new();
    let ctx = Ctx {
        oracle: &oracle,
        printings: &printings,
        rec: &no_ocr,
        rec_call: &no_call,
        history: &history,
        cancel: &cancel,
    };
    let mut image = Rgb::new(250, 350);
    image.px.fill(255);
    let shock = printings.printing_face(printings.by_title["shock"][1], "Shock");
    let cases = [
        ("Shock", Some(shock), PrintingChecked::ByBatch),
        ("Lightning Bolt", None, PrintingChecked::Pending),
    ];
    for (name, hint, checked) in cases {
        let (out, staged) = scan_image_scene(
            &ctx,
            SceneCardScan {
                image: &image,
                name,
                raw_title: Some(name),
                score: 1.0,
                hint,
                evidence: Map::new(),
                checked,
            },
        )
        .unwrap();
        assert_eq!(out["ok"], json!(true), "{name}: {out:?}");
        assert!(staged.is_some(), "{name}");
        assert_eq!(out["skew"], Value::Null, "{name}");
        assert_eq!(out["rectified"], json!(false), "{name}");
    }
}
