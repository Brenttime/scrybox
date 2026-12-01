//! Colour-mask filters, colour specials (gold/rainbow/colorless) and `id:`.

use super::scan;
use crate::index::Index;
use crate::query::SubOp;
use roaring::RoaringBitmap;
/// Which colour field a colour-style filter reads: the card's display
/// colours or its oracle colour identity. Encapsulates the parsed
/// `identity: bool` so callers read intent instead of a bare flag.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ColorBasis {
    Display,
    Identity,
}

impl From<bool> for ColorBasis {
    /// Maps the parser's `identity` flag (true = oracle identity basis) onto
    /// the colour field to read. `From<bool>` keeps a bool out of the
    /// function signature (enum over bool, Google style).
    fn from(identity: bool) -> Self {
        if identity {
            Self::Identity
        } else {
            Self::Display
        }
    }
}

pub(super) fn eval_colors(mask: u8, op: SubOp, basis: ColorBasis, ix: &Index) -> RoaringBitmap {
    let (bits, subsets, exacts) = if basis == ColorBasis::Identity {
        (&ix.ci_bits, &ix.ci_subsets, &ix.ci_exacts)
    } else {
        (&ix.color_bits, &ix.subsets, &ix.exacts)
    };
    match op {
        SubOp::Exact => exacts[mask as usize].clone(),
        SubOp::Subset => subsets[mask as usize].clone(),
        SubOp::Include => {
            if mask == 0 {
                return exacts[0].clone();
            }
            if basis == ColorBasis::Display {
                // bare c:/c> = ANY-FACE superset (see Index::color_incl)
                return ix.color_incl[mask as usize].clone();
            }
            let mut bm: Option<RoaringBitmap> = None;
            for (b, bit) in bits.iter().enumerate() {
                if mask & (1 << b) != 0 {
                    bm = Some(match bm {
                        None => bit.clone(),
                        Some(mut a) => {
                            a &= bit;
                            a
                        }
                    });
                }
            }
            bm.unwrap_or_else(|| ix.universe.clone())
        }
        SubOp::Exclude => {
            let mut a = RoaringBitmap::new();
            for (b, bit) in bits.iter().enumerate() {
                if mask & (1 << b) != 0 {
                    a |= bit;
                }
            }
            let mut r = ix.universe.clone();
            r -= &a;
            r
        }
    }
}

pub(super) fn eval_color_special(basis: ColorBasis, kind: u8, ix: &Index) -> RoaringBitmap {
    let (id, k) = (basis == ColorBasis::Identity, kind);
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

/// Parse the `id:` operator prefix out of `norm`, returning an op code:
/// 0 subset (`<=`/bare), 1 superset (`>=`), 2 exact (`=`/`==`),
/// 3 proper subset (`<`), 4 proper superset (`>`).
fn id_parse_operator(norm: &mut String) -> u8 {
    // operator forms: id<=xyz (subset, the default), id>=xyz
    // (superset), id=xyz (exact).
    if let Some(r) = norm.strip_prefix("<=") {
        *norm = r.to_string();
        0
    } else if let Some(r) = norm.strip_prefix(">=") {
        *norm = r.to_string();
        1
    } else if let Some(r) = norm.strip_prefix('<') {
        *norm = r.to_string();
        3
    } else if let Some(r) = norm.strip_prefix('>') {
        *norm = r.to_string();
        4
    } else if let Some(r) = norm.strip_prefix("==").or(norm.strip_prefix('=')) {
        *norm = r.to_string();
        2
    } else {
        0
    }
}

/// OR the visible oracles whose colour identity passes `keep`.
fn collect_visible_ci(ix: &Index, keep: impl Fn(u8) -> bool) -> RoaringBitmap {
    let mut hits: Vec<u32> = Vec::with_capacity(4096);
    for (i, &row) in ix.card_oracle.iter().enumerate() {
        let r = row as usize;
        if ix.oracle_id_vis[r] && keep(ix.oracle_ci[r]) {
            hits.push(i as u32);
        }
    }
    RoaringBitmap::from_iter(hits)
}

/// Decode the `id:` value into a colour mask; pushes the upstream-mirroring
/// warning and returns None when Scryfall would 400 the whole term.
fn id_colour_mask(norm: &str, v: &str, w: &mut Vec<String>) -> Option<u8> {
    let mut m = 0u8;
    if !norm
        .chars()
        .all(|c| matches!(c, 'w' | 'u' | 'b' | 'r' | 'g' | 'c'))
    {
        // colour nicknames: id<=esper, id=jund ...
        if let Some(nm) = crate::query::color_nickname(norm) {
            return Some(nm);
        }
        w.push(format!(
            "\u{1}invalid id \"{v}\" — id: values are colour abbreviations: 'c' (colorless) or letters from w/u/b/r/g"
        ));
        return None;
    }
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
                return None;
            }
        }
    }
    Some(m)
}

/// Exactly-N-colours digit form (id:0 .. id:5).
fn id_digit_bitmap(ix: &Index, n: u32) -> RoaringBitmap {
    // single digit 0-5: exactly that many colours in the identity
    // (live-verified: id:0==id:c==2977, id:1==24935, id:2==4845,
    // id:3==903, id:4==23, id:5==133; 6-9 / multi-digit => 400).
    collect_visible_ci(ix, |ci| ci.count_ones() == n)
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
    let op = id_parse_operator(&mut norm);
    if norm.is_empty() {
        w.push("id: with no value — 0 results".into());
        return RoaringBitmap::new();
    }
    if norm == "c" {
        return ix.id_bitmap(0);
    }
    if norm.len() == 1 && norm.as_bytes()[0].is_ascii_digit() {
        let n = u32::from(norm.as_bytes()[0] - b'0');
        if n > 5 {
            w.push(format!(
                    "unknown id \"{v}\" — id: digits mean \"exactly N colours in the colour identity\" and only 0-5 exist; all terms ignored, 0 results"
                ));
            return RoaringBitmap::new();
        }
        return id_digit_bitmap(ix, n);
    }
    let Some(m) = id_colour_mask(&norm, v, w) else {
        return RoaringBitmap::new();
    };
    match op {
        0 => ix.id_bitmap(m),
        1 | 4 => {
            // id>=xyz: colour identity is a SUPERSET of the letters;
            // id>xyz: PROPER superset (live-probed: id>bg t:instant
            // 17 vs id>=bg 47 — the 30 exactly-bg instants drop out).
            let strict = op == 4;
            collect_visible_ci(ix, |ci| (ci & m) == m && (!strict || ci != m))
        }
        3 => {
            // id<xyz: PROPER subset (live-probed: id<esper t:instant
            // 2363 vs id<=esper 2372 — the 9 exactly-esper drop out).
            collect_visible_ci(ix, |ci| (ci & !m) == 0 && ci != m)
        }
        _ => {
            // id=xyz: exact colour identity
            ix.ci_exacts.get(m as usize).cloned().unwrap_or_default()
        }
    }
}
