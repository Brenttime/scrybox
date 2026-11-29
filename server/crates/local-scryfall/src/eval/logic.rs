//! Trivial / pass-through filters: neutral terms, warnings, tag delegations.

use crate::index::Index;
use crate::query::Filter;
use roaring::RoaringBitmap;
pub(super) fn eval_include_val(_: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    // include:extras/all — neutral term; api.rs skips the default-search
    // pool gate when it sees this.
    ix.universe.clone()
}

pub(super) fn eval_key_text(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    // unknown filter key: Scryfall ignores unknown keys entirely
    // (probe: march:of time == *) — neutral term, match-all.
    let _ = v;
    ix.universe.clone()
}

pub(super) fn eval_unique_mode(_: &u8, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    // ---- parity additions (Oct 2026) ----
    // handled by api-layer dedup
    ix.universe.clone()
}

pub(super) fn eval_warn_zero(msg: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    w.push(msg.to_string());
    RoaringBitmap::new()
}

pub(super) fn eval_fatal_400(msg: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    // sentinel-prefixed warning: api.rs turns this into a 400
    w.push(format!("\u{1}{msg}"));
    RoaringBitmap::new()
}

pub(super) fn eval_ignored(msg: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    // unreachable: parse() prunes these (upstream drop-semantics).
    // Defensive fallback: neutral element for AND conjunctions.
    w.push(format!("invalid expression \"{msg}\" was ignored"));
    ix.universe.clone()
}

pub(super) fn eval_oracle_tag(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    // oracle tags: transitive closure over the tagger dump, restricted to
    // oracles visible in default search (calibrated visibility rule).
    // Unknown values -> warning + empty set; NEVER falls back to text search.
    ix.otag_bitmap(v, w)
}

pub(super) fn eval_card_tag(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    // card-level tags live in the online tagger DB only.
    w.push(format!(
            "card-level tags (tag:{v}) require the live tagger API — not supported offline; use otag: for oracle tags"
        ));
    RoaringBitmap::new()
}

pub(super) fn eval_art_tag(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    // art:/atag:/arttag: are Tagger *illustration* tags (art:squirrel =
    // art that contains a squirrel). Not artist aliases (probed upstream:
    // art:squirrel==arttag:squirrel==199, artist:"Larry Elmore"==14,
    // arttag:"Larry Elmore"==0). The illustration-tag dump is not bundled.
    w.push(format!(
            "illustration tags (art:/atag:/arttag:{v}) require the live Tagger API — not supported offline; to search by illustrator use artist: — 0 results"
        ));
    RoaringBitmap::new()
}

/// Dispatch for the filter variants handled by this module.
pub(super) fn eval(f: &Filter, ix: &Index, w: &mut Vec<String>) -> Option<RoaringBitmap> {
    match f {
        Filter::IncludeVal(v) => Some(eval_include_val(v, ix, w)),
        Filter::Text(v) => Some(eval_key_text(v, ix, w)),
        Filter::Unique(u) => Some(eval_unique_mode(u, ix, w)),
        Filter::Warn0(msg) => Some(eval_warn_zero(msg, ix, w)),
        Filter::Fatal400(msg) => Some(eval_fatal_400(msg, ix, w)),
        Filter::Ignored(msg) => Some(eval_ignored(msg, ix, w)),
        Filter::OracleTag(v) => Some(eval_oracle_tag(v, ix, w)),
        Filter::CardTag(v) => Some(eval_card_tag(v, ix, w)),
        Filter::ArtTag(v) => Some(eval_art_tag(v, ix, w)),
        _ => None,
    }
}
