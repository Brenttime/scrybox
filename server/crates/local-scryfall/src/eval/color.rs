//! Colour-mask filters, colour specials (gold/rainbow/colorless) and `id:`.

use super::scan;
use crate::index::Index;
use crate::query::{Filter, SubOp};
use roaring::RoaringBitmap;
/// Which colour field a colour-style filter reads: the card's display
/// colours or its oracle colour identity. Encapsulates the parsed
/// `identity: bool` so callers read intent instead of a bare flag.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ColorBasis {
    Display,
    Identity,
}

impl ColorBasis {
    pub(super) fn of(flag: bool) -> Self {
        if flag {
            Self::Identity
        } else {
            Self::Display
        }
    }
}

pub(super) fn eval_colors(
    mask: &u8,
    op: &SubOp,
    basis: ColorBasis,
    ix: &Index,
    w: &mut Vec<String>,
) -> RoaringBitmap {
    let (bits, subsets, exacts) = if basis == ColorBasis::Identity {
        (&ix.ci_bits, &ix.ci_subsets, &ix.ci_exacts)
    } else {
        (&ix.color_bits, &ix.subsets, &ix.exacts)
    };
    match op {
        SubOp::Exact => exacts[*mask as usize].clone(),
        SubOp::Subset => subsets[*mask as usize].clone(),
        SubOp::Include => {
            if *mask == 0 {
                return exacts[0].clone();
            }
            if basis == ColorBasis::Display {
                // bare c:/c> = ANY-FACE superset (see Index::color_incl)
                return ix.color_incl[*mask as usize].clone();
            }
            let mut bm: Option<RoaringBitmap> = None;
            for b in 0..5 {
                if mask & (1 << b) != 0 {
                    bm = Some(match bm {
                        None => bits[b].clone(),
                        Some(mut a) => {
                            a &= &bits[b];
                            a
                        }
                    });
                }
            }
            bm.unwrap_or_else(|| ix.universe.clone())
        }
        SubOp::Exclude => {
            let mut a = RoaringBitmap::new();
            for b in 0..5 {
                if mask & (1 << b) != 0 {
                    a |= &bits[b];
                }
            }
            let mut r = ix.universe.clone();
            r -= &a;
            r
        }
    }
}

pub(super) fn eval_color_special(
    basis: ColorBasis,
    kind: &u8,
    ix: &Index,
    w: &mut Vec<String>,
) -> RoaringBitmap {
    let (id, k) = (basis == ColorBasis::Identity, *kind);
    scan(ix, move |i| {
        let c = &ix.cards[i as usize];
        let mask = if id {
            ix.oracle_ci[ix.card_oracle[i as usize] as usize]
        } else {
            c.colors
        };
        match k {
            0 => mask.count_ones() >= 2,
            1 => mask == 0,
            _ => mask == 31,
        }
    })
}

pub(super) fn eval_card_id(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    // id: — "card name abbreviation" (docs lie; proven via live full-set
    // diffs): oracle color_identity ⊆ value letters; "c" = colorless.
    // Case-insensitive, order/dupes irrelevant (id:rb == id:BR == id:rrb).
    // Values mixing 'c' with colours (id:rc) or foreign letters (id:jb,
    // id:zz) make Scryfall drop the whole term with 400 "All of your
    // terms were ignored" — we mirror: warning + 0 results. Counts for
    // id: queries are oracle-deduplicated (see api.rs dedup + uses_id).
    if let Some(rest) = v.strip_prefix('\u{0}') {
        // parsed from the non-operator `cardid:` key (Scryfall 400s it)
        w.push(format!(
                "\"{rest}\" is not a Scryfall operator (cardid: does not exist; use id:) — all terms ignored, 0 results"
            ));
        return RoaringBitmap::new();
    }
    let mut norm: String = v.trim().chars().filter(|c| !c.is_whitespace()).collect();
    // operator forms: id<=xyz (subset, the default), id>=xyz
    // (superset), id=xyz (exact).
    let op = if let Some(r) = norm.strip_prefix("<=") {
        norm = r.to_string();
        0
    } else if let Some(r) = norm.strip_prefix(">=") {
        norm = r.to_string();
        1
    } else if let Some(r) = norm.strip_prefix('<') {
        norm = r.to_string();
        3
    } else if let Some(r) = norm.strip_prefix('>') {
        norm = r.to_string();
        4
    } else if let Some(r) = norm.strip_prefix("==").or(norm.strip_prefix('=')) {
        norm = r.to_string();
        2
    } else {
        0
    };
    if norm.is_empty() {
        w.push("id: with no value — 0 results".into());
        return RoaringBitmap::new();
    }
    if norm == "c" {
        return ix.id_bitmap(0);
    }
    // single digit 0-5: exactly that many colours in the identity
    // (live-verified: id:0==id:c==2977, id:1==24935, id:2==4845,
    // id:3==903, id:4==23, id:5==133; 6-9 / multi-digit => 400).
    if norm.len() == 1 && norm.as_bytes()[0].is_ascii_digit() {
        let n = (norm.as_bytes()[0] - b'0') as u32;
        if n > 5 {
            w.push(format!(
                    "unknown id \"{v}\" — id: digits mean \"exactly N colours in the colour identity\" and only 0-5 exist; all terms ignored, 0 results"
                ));
            return RoaringBitmap::new();
        }
        let mut hits: Vec<u32> = Vec::with_capacity(4096);
        for (i, &row) in ix.card_oracle.iter().enumerate() {
            let r = row as usize;
            if ix.oracle_id_vis[r] && ix.oracle_ci[r].count_ones() == n {
                hits.push(i as u32);
            }
        }
        return RoaringBitmap::from_iter(hits);
    }
    let mut m = 0u8;
    if !norm
        .chars()
        .all(|c| matches!(c, 'w' | 'u' | 'b' | 'r' | 'g' | 'c'))
    {
        // colour nicknames: id<=esper, id=jund ...
        if let Some(nm) = crate::query::color_nickname(&norm) {
            m = nm;
        } else {
            w.push(format!(
                    "\u{1}invalid id \"{v}\" — id: values are colour abbreviations: 'c' (colorless) or letters from w/u/b/r/g"
                ));
            return RoaringBitmap::new();
        }
    } else {
        for ch in norm.chars() {
            match ch {
                'w' => m |= 1,
                'u' => m |= 2,
                'b' => m |= 4,
                'r' => m |= 8,
                'g' => m |= 16,
                _ => {
                    w.push(format!(
                        "unknown id \"{v}\" — id: values are colour abbreviations: 'c' (colorless) or letters from w/u/b/r/g; card colour identity must be a subset of the letters given; all terms ignored, 0 results"
                    ));
                    return RoaringBitmap::new();
                }
            }
        }
    }
    match op {
        0 => ix.id_bitmap(m),
        1 | 4 => {
            // id>=xyz: colour identity is a SUPERSET of the letters;
            // id>xyz: PROPER superset (live-probed: id>bg t:instant
            // 17 vs id>=bg 47 — the 30 exactly-bg instants drop out).
            let strict = op == 4;
            let mut hits: Vec<u32> = Vec::with_capacity(4096);
            for (i, &row) in ix.card_oracle.iter().enumerate() {
                let r = row as usize;
                let ci = ix.oracle_ci[r];
                if ix.oracle_id_vis[r] && (ci & m) == m && (!strict || ci != m) {
                    hits.push(i as u32);
                }
            }
            RoaringBitmap::from_iter(hits)
        }
        3 => {
            // id<xyz: PROPER subset (live-probed: id<esper t:instant
            // 2363 vs id<=esper 2372 — the 9 exactly-esper drop out).
            let mut hits: Vec<u32> = Vec::with_capacity(4096);
            for (i, &row) in ix.card_oracle.iter().enumerate() {
                let r = row as usize;
                let ci = ix.oracle_ci[r];
                if ix.oracle_id_vis[r] && (ci & !m) == 0 && ci != m {
                    hits.push(i as u32);
                }
            }
            RoaringBitmap::from_iter(hits)
        }
        _ => {
            // id=xyz: exact colour identity
            ix.ci_exacts.get(m as usize).cloned().unwrap_or_default()
        }
    }
}

/// Dispatch for the filter variants handled by this module.
pub(super) fn eval(f: &Filter, ix: &Index, w: &mut Vec<String>) -> Option<RoaringBitmap> {
    match f {
        Filter::Colors { mask, op, identity } => {
            Some(eval_colors(mask, op, ColorBasis::of(*identity), ix, w))
        }
        Filter::ColorSpecial { identity, kind } => {
            Some(eval_color_special(ColorBasis::of(*identity), kind, ix, w))
        }
        Filter::Id(v) => Some(eval_card_id(v, ix, w)),
        _ => None,
    }
}
