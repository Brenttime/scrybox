//! Issue #177 on the REAL cardscan title population: the targeted I/l + c/e
//! confusion rescue must name Icy Reception for the live read
//! 'ley Reception' (telemetry c8jizyck-1568/1571) and never Deception.
//! Needs `SCRYBOX_CARDSCAN_DATA` (the full indexes, as in production).
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy; clippy allow-*-in-tests does not reach helpers)"
)]

use scrybox_server::scan_engine::printings::Printings;
use scrybox_server::scan_ocr::names::{Oracle, NAME_MATCH_MIN};
use std::path::PathBuf;

fn oracle() -> Option<Oracle> {
    let Some(dir) = std::env::var_os("SCRYBOX_CARDSCAN_DATA").map(PathBuf::from) else {
        assert!(
            std::env::var("SCRYBOX_ALLOW_EVAL_SKIP").is_ok(),
            "SCRYBOX_CARDSCAN_DATA unset; set SCRYBOX_ALLOW_EVAL_SKIP=1 to skip"
        );
        eprintln!("skip: SCRYBOX_CARDSCAN_DATA not configured");
        return None;
    };
    // Same order as the engine: oracle titles, then paper titles + aliases.
    let mut o = Oracle::load(&dir).unwrap();
    Printings::load(&dir, &mut o).unwrap();
    Some(o)
}

#[test]
fn ley_reception_is_icy_reception_on_real_titles() {
    let Some(o) = oracle() else { return };
    for read in ["ley Reception", "lcy Reception", "Icy Rcccption"] {
        let (name, score) = o.find_card_by_ocr(read, NAME_MATCH_MIN);
        assert_eq!(name.as_deref(), Some("Icy Reception"), "{read} ({score})");
    }
    // Reads that fold to nothing real, and clean crops of longer titles,
    // still abstain (no global lowering; Astra R1 fragments).
    for read in [
        "Lley Reception",
        "ley Rcception x",
        "recali",
        "recoll",
        "eastie",
        "rcbound",
    ] {
        let (name, score) = o.find_card_by_ocr(read, NAME_MATCH_MIN);
        assert_eq!(name, None, "{read} ({score})");
    }
    assert_eq!(
        o.find_card_by_ocr("Deception", NAME_MATCH_MIN).0.as_deref(),
        Some("Deception")
    );
}
