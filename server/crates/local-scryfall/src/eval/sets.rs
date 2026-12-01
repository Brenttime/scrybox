//! Set, block, group, game, language, legality and release-date filters.

use super::scan;
use crate::index::{Index, NFORMATS};
use crate::prints;
use crate::query::Cmp;
use roaring::RoaringBitmap;
pub(super) fn eval_set(v: &str, ix: &Index) -> RoaringBitmap {
    if let Some(b) = ix.set_idx.get(v) {
        return b.clone();
    }
    // code prefix (e.g. s:fin)
    let mut bm = RoaringBitmap::new();
    for (k, b) in &ix.set_idx {
        if k.starts_with(v) {
            bm |= b;
        }
    }
    if !bm.is_empty() {
        return bm;
    }
    // set name substring
    let q = v.to_string();
    scan(ix, |i| ix.set_name_lc(i).contains(&q))
}

pub(super) fn eval_set_type(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    let q = match v {
        "draftinnovation" | "draft_innovation" => "draft_innovation",
        "collector_central" | "collectorcentral" => "collector_central",
        s => s,
    }
    .to_string();
    ix.settype_idx.get(q.as_str()).cloned().unwrap_or_else(|| {
        w.push(format!("unknown set type '{v}'"));
        RoaringBitmap::new()
    })
}

pub(super) fn eval_in_value(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    let q = v.to_string();
    let mut rows: Vec<u32> = Vec::new();
    for m in [
        &ix.in_sets,
        &ix.in_set_types,
        &ix.in_games,
        &ix.in_langs,
        &ix.in_rarities,
    ] {
        if let Some(b) = m.get(q.as_str()) {
            rows.extend(b.iter());
        }
    }
    if rows.is_empty() {
        // set names (in:allies)
        for code in ix.set_name_matches(&q) {
            if let Some(b) = ix.in_sets.get(code.as_str()) {
                rows.extend(b.iter());
            }
        }
    }
    if rows.is_empty() {
        w.push(format!("unknown in: value '{v}'"));
        return RoaringBitmap::new();
    }
    let mut bm = RoaringBitmap::new();
    for r in rows {
        if let Some(p) = ix.oracle_prints.get(r as usize) {
            bm |= p;
        }
    }
    bm
}

pub(super) fn eval_block(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    let q = v.replace(' ', "");
    if let Some(b) = ix.block_idx.get(q.as_str()) {
        return b.clone();
    }
    for (k, b) in &ix.block_idx {
        if k.replace(' ', "") == q {
            return b.clone();
        }
    }
    // Upstream resolves unknown block values against member-SET
    // names (cached theirs: b:legacy -> 621 = Urza block, matched
    // via set "Urza's Legacy"). OR every block that owns a set whose
    // name has the value as an alphanumeric word.
    let mut acc = RoaringBitmap::new();
    let mut found = false;
    for (setname, blk) in &ix.block_setname {
        let hit = setname.as_ref() == q.as_str()
            || setname
                .split(|c: char| !c.is_alphanumeric())
                .any(|t| t == q.as_str());
        if hit {
            if let Some(b) = ix.block_idx.get(&**blk) {
                acc |= b;
                found = true;
            }
        }
    }
    if found {
        return acc;
    }
    w.push(format!("unknown block '{v}'"));
    RoaringBitmap::new()
}

pub(super) fn eval_group(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    ix.group_idx.get(v).cloned().unwrap_or_else(|| {
        w.push(format!("unknown group '{v}'"));
        RoaringBitmap::new()
    })
}

pub(super) fn eval_games(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    let q = match v {
        "mtgo" | "mtgonline" | "mtg_online" => "mtgo",
        s => s,
    }
    .to_string();
    match q.as_str() {
        "paper" | "mtgo" | "arena" => ix
            .games_idx
            .get(q.as_str())
            .cloned()
            .unwrap_or_else(RoaringBitmap::new),
        "mtg" | "mtg_gold" | "gold" => {
            let mut bm = RoaringBitmap::new();
            for fi in [6usize, 7, 9] {
                bm |= &ix.format_legal[fi];
            }
            if let Some(p) = ix.games_idx.get("paper") {
                bm &= p;
            }
            bm
        }
        _ => {
            w.push(format!("unknown game '{v}'"));
            RoaringBitmap::new()
        }
    }
}

pub(super) fn eval_lang(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    let q = match v {
        "english" => "en",
        "spanish" => "es",
        "german" => "de",
        "french" => "fr",
        "italian" => "it",
        "japanese" => "ja",
        "portuguese" => "pt",
        "korean" => "ko",
        "russian" => "ru",
        "chinese_simplified" | "simplified_chinese" | "zh_hans" | "zh" => "zhs",
        "chinese_traditional" | "traditional_chinese" | "zh_hant" => "zht",
        "any" | "all" => return ix.universe.clone(),
        s => s,
    };
    // Wave-5 item 3: prefer the full-bulk oracle side table
    // (default-cards is English-slimmed; upstream lang:ja = 30,853
    // cards vs 421 from the dump alone). en falls through to the
    // print-level index (side table deliberately skips en).
    if let Some(b) = ix.oracle_lang_idx.get(q) {
        return b.clone();
    }
    if let Some(b) = ix.lang_idx.get(q) {
        return b.clone();
    }
    w.push(format!("unknown lang '{v}'"));
    RoaringBitmap::new()
}

pub(super) fn eval_format(f: usize, ix: &Index) -> RoaringBitmap {
    if f < NFORMATS {
        ix.format_legal[f].clone()
    } else {
        RoaringBitmap::new()
    }
}

pub(super) fn eval_banned(fi: usize, ix: &Index) -> RoaringBitmap {
    ix.format_banned[fi].clone()
}

pub(super) fn eval_restricted(fi: usize, ix: &Index) -> RoaringBitmap {
    ix.format_restricted[fi].clone()
}

/// `char::is_ascii_digit` borrows its receiver, so a bare fn reference cannot be
/// passed to `Iterator::all`/`filter` over `char`s; these keep call sites fn-ref clean.
fn is_ascii_digit_char(c: char) -> bool {
    c.is_ascii_digit()
}

fn is_ascii_alphanumeric_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
}

/// Resolve a `released:`/`date:` query value to a YYYYMMDD threshold.
fn released_threshold(q: &str, o: Cmp, ix: &Index) -> Option<u32> {
    if q == "now" || q == "today" {
        Some(ix.today)
    } else if q == "yesterday" {
        Some(ix.today.saturating_sub(1))
    } else if let Some(x) = q.strip_suffix(" years ago").or(q.strip_suffix(" year ago")) {
        let n: u32 = x.trim().parse().unwrap_or(0);
        let y = (ix.today / 10_000).saturating_sub(n);
        Some(y * 10_000 + ix.today % 10_000)
    } else if q.len() == 4 && q.chars().all(is_ascii_digit_char) {
        // INFALLIBLE: q is exactly 4 ASCII digits (checked above), fits u32.
        let y: u32 = q.parse().expect("4 ascii digits");
        match o {
            Cmp::Lt => Some(y * 10_000),
            Cmp::Gt | Cmp::Ge => Some(y * 10_000 + 12_31),
            _ => Some(y * 10_000 + 6_15),
        }
    } else if q.matches('-').count() == 2 {
        // `filter` hands the predicate `&char`, so the borrowing `char::is_ascii_digit`
        // fn ref fits directly here (unlike `all`, which needs the by-value helpers).
        let digits: String = q.chars().filter(char::is_ascii_digit).collect();
        digits.parse().ok()
    } else if (q.len() == 3 || q.len() == 4) && q.chars().all(is_ascii_alphanumeric_char) {
        ix.set_idx
            .get(q)
            .and_then(|b| b.iter().next())
            .map(|i| ix.cards[i as usize].released)
    } else {
        None
    }
}

/// ∃-over-all-printings range scan for `released:`/`date:` (w7 model).
fn released_range_bitmap(ix: &Index, o: Cmp, t: u32) -> RoaringBitmap {
    // Parity w7 (borrow A1): range date:/released: are
    // ∃-over-all-printings (DEF rows ∪ side all_cards rows),
    // pool-gated, excluding rows that are BOTH preview:true
    // AND unreleased (released_at > today). Upstream has NO
    // today-clamp otherwise: a non-preview unreleased print
    // (trk 300, rel 2026-11-13, preview:false) legitimately
    // answers date>2020-01-01. w7 replay 22,375 vs upstream
    // 22,094 (residual = post-dump growth), date<2010-06-15
    // 11,146 vs 11,143. Eq/Ne keep the legacy own-row model.
    let today = ix.today;
    let mut bm = scan(ix, move |i: u32| -> bool {
        let c = &ix.cards[i as usize];
        let pass = |r: u32| -> bool {
            r != 0
                && match o {
                    Cmp::Lt => r < t,
                    Cmp::Le => r <= t,
                    Cmp::Gt => r > t,
                    _ => r >= t,
                }
        };
        let own = pass(c.released);
        own || prints::recs(ix, i).iter().any(|p| {
            // Side (all_cards) rows contribute only once
            // actually released: unreleased side prints are
            // preview-pending upstream even when the dump's
            // preview key lags. Released preview rows DO
            // count (sld 2840 rel 2026-10-12 evidence).
            p.released != 0 && p.released <= today && pass(p.released)
        })
    });
    bm &= &ix.id_vis_bits;
    bm
}

/// Legacy own-row Eq/Ne semantics for `released:`/`date:`.
fn released_eq_bitmap(ix: &Index, o: Cmp, t: u32) -> RoaringBitmap {
    scan(ix, move |i: u32| -> bool {
        let r = ix.cards[i as usize].released;
        if r == 0 {
            return false;
        }
        match o {
            Cmp::Eq => {
                // A month/day-less value (MMDD < 100) resolves to the
                // whole year; a full date value matches exactly.
                if t % 10_000 < 100 {
                    r / 10_000 == t / 10_000
                } else {
                    r == t
                }
            }
            Cmp::Ne => r != t,
            _ => false,
        }
    })
}

pub(super) fn eval_released(op: Cmp, v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    let o = op;
    let th = released_threshold(v, o, ix);
    match th {
        None => {
            w.push(format!("unknown released: value '{v}'"));
            RoaringBitmap::new()
        }
        Some(t) if matches!(o, Cmp::Gt | Cmp::Ge | Cmp::Lt | Cmp::Le) => {
            released_range_bitmap(ix, o, t)
        }
        Some(t) => released_eq_bitmap(ix, o, t),
    }
}

pub(super) fn eval_in_field(
    kind: u8,
    value: &str,
    ix: &Index,
    w: &mut Vec<String>,
) -> RoaringBitmap {
    let q = match (kind, value) {
        (0, "no-border" | "noborder") => "borderless",
        (1, "futureseries" | "future-series") => "future",
        // frame:retro (cached theirs 7289): bulk has no frame
        // "retro" value; the retro-frame printings are exactly the
        // frame_effects "inverted" population (Kamigawa-style
        // retro reprints) — resolve against the ffx index.
        (1, "retro") => "inverted",
        (_, s) => s,
    }
    .to_string();
    let m = match kind {
        0 => &ix.border_idx,
        1 => &ix.frame_idx,
        2 => &ix.stamp_idx,
        3 => &ix.ffx_idx,
        _ => &ix.ptype_idx,
    };
    if let Some(b) = m.get(q.as_str()) {
        return b.clone();
    }
    // frame: values that are actually frame *effects* (tombstone,
    // legendary, inverted, ...) resolve against the ffx index.
    if kind == 1 {
        if let Some(b) = ix.ffx_idx.get(q.as_str()) {
            return b.clone();
        }
    }
    w.push(format!("unknown value '{value}' (field {kind})"));
    RoaringBitmap::new()
}
