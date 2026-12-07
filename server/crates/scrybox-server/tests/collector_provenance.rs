//! Drive the real batch resolver against the full printing index. Only the
//! OCR transcript is controlled, so the positive/negative rows differ by
//! the observed fields, not by fabricated resolver labels or selected IDs.
use scrybox_server::scan_engine::{cancel::CancelFlag, engine, scene};
use scrybox_server::scan_ocr::{pil::Rgb, Title};
use serde_json::Value;

#[test]
fn fresh_fields_certify_the_observed_variant_not_set_code_digits() {
    let engine = engine().expect("collector proof test requires the real scan indexes and model");
    let image = Rgb::new(180, 260);
    let history = std::sync::Mutex::new(scene::History::default());
    let cancel = CancelFlag::never();
    let run = |name: &str, title_raw: &str, reads: [&str; 2], conf| {
        let rec = |imgs: &[Rgb]| {
            Ok((0..imgs.len())
                .map(|i| (reads[i % 2].to_owned(), conf))
                .collect())
        };
        let ctx = scene::Ctx {
            oracle: &engine.oracle,
            printings: &engine.printings,
            rec: &rec,
            rec_call: &|_| panic!("batch never calls the single-image recognizer"),
            history: &history,
            cancel: &cancel,
        };
        let title = Title {
            name: Some(name.into()),
            raw: Some(title_raw.into()),
            score: 1.0,
            angle: 0,
        };
        let (cards, evidence) =
            scene::batch_scene_printings(&ctx, std::slice::from_ref(&image), &[title]).unwrap();
        (
            cards[0].as_ref().and_then(|c| c.get("id")).cloned(),
            evidence[0].clone(),
        )
    };
    for (field, id) in [
        ("R 0078", "69e90acc-96c3-4f4b-96cd-e6998c75824d"),
        ("R 0320", "8ad6ca9e-727f-4df9-9e8a-5ad173156b4a"),
    ] {
        let (card, evidence) = run("Hornet Queen", "Hornet Queen", ["SLZ • EN", field], 0.98);
        assert_eq!(card.as_ref().and_then(Value::as_str), Some(id));
        assert_eq!(
            evidence.get("collector_proof_id").and_then(Value::as_str),
            Some(id)
        );
    }
    for (name, raw, reads, conf) in [
        ("Purify", "Purify", ["C19 EN", "C19 EN"], 0.99),
        ("Purify", "Purify", ["2020 Wizards C19", "C19/274"], 0.99),
        ("Hornet Queen", "Hornet Queen", ["R 0320", "R 0078"], 0.99),
        ("Hornet Queen", "Hornet Queen", ["R 0320", "C19 EN"], 0.99),
        ("Hornet Queen", "Hornet Queen", ["SLZ • EN", "R 0320"], 0.7),
        ("Hornet Queen", "ornet queen", ["SLZ • EN", "R 0320"], 0.99),
        ("Hornet Queen", "Hornet Queen", ["SLZ • EN", "R O32O"], 0.99),
        // A unique title label may be the clipped start of a longer card.
        ("Flicker", "Flicker", ["FRA EN", "U 0007"], 0.99),
        ("Plains", "Plains", ["BFZ EN", "L 0250"], 0.99),
        ("Plains", "Plains", ["BFZ EN", "L 0250a"], 0.99),
        // The List printing has the original ARB collector line.
        (
            "Grizzled Leotau",
            "Grizzled Leotau",
            ["ARB EN", "C 0069"],
            0.99,
        ),
        // PFRA 7p is a promo of FRA 7. Neither the missing promo marker
        // nor the unobserved suffix is positive evidence for the original.
        (
            "Flickering Hound",
            "Flickering Hound",
            ["FRA EN", "U 0007"],
            0.99,
        ),
    ] {
        let (_, evidence) = run(name, raw, reads, conf);
        assert!(
            !evidence.contains_key("collector_proof_id"),
            "{reads:?}: {evidence:?}"
        );
    }
}
