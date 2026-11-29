//! Numeric comparisons (`Cmp`, ranges, cross-field) and rarity.

use super::{cmp_f, num_any, num_field, price_kind, scan, side_price_any};
use crate::index::Index;
use crate::prints;
use crate::query::{Cmp, Filter, NumField};
use roaring::RoaringBitmap;
pub(super) fn eval_compare_field(
    field: &NumField,
    op: &Cmp,
    val: &f32,
    ix: &Index,
    w: &mut Vec<String>,
) -> RoaringBitmap {
    let v = *val;
    if v.is_nan() {
        if matches!(
            *field,
            NumField::Pt
                | NumField::Power
                | NumField::Toughness
                | NumField::Loyalty
                | NumField::Defense
        ) {
            // non-numeric p/t/loyalty/defense value (pow=3+, tou=2+…):
            // upstream 404s — mirror with an empty result instead of
            // leaking the pool through the ignored-filter universe.
            return RoaringBitmap::new();
        }
        w.push("ignored numeric filter with non-numeric value".into());
        return ix.universe.clone();
    }
    let o = *op;
    // parity w5 §6: pow/tou/loyalty/defense comparisons satisfy on the
    // top-level value OR any card_faces[] value (packed), '*'
    // satisfies every inequality; pt: keeps "either" semantics.
    match *field {
        NumField::Pt => scan(ix, move |i| {
            let c = &ix.cards[i as usize];
            num_any(c.power, c.face_pow, o, v) || num_any(c.toughness, c.face_tou, o, v)
        }),
        NumField::Power => scan(ix, move |i| {
            let c = &ix.cards[i as usize];
            num_any(c.power, c.face_pow, o, v)
        }),
        NumField::Toughness => scan(ix, move |i| {
            let c = &ix.cards[i as usize];
            num_any(c.toughness, c.face_tou, o, v)
        }),
        NumField::Loyalty => scan(ix, move |i| {
            let c = &ix.cards[i as usize];
            num_any(c.loyalty, c.face_loy, o, v)
        }),
        NumField::Defense => scan(ix, move |i| {
            let c = &ix.cards[i as usize];
            num_any(c.defense, c.face_def, o, v)
        }),
        // Parity w7 (borrow A1): date:/year: RANGES are ∃-over-all-
        // printings (DEF rows ∪ side all_cards rows) with preview
        // suppression: a printing only counts unless it carries the
        // preview flag AND its release date is still in the future
        // (upstream hides unreleased preview printings). Result is
        // pool-gated (∩ id_vis_bits) and oracle-deduped by the api
        // layer — w7 replay date>2020-01-01 22,375 vs 22,094,
        // date<2010-06-15 11,146 vs 11,143, year>2020 20,784 vs
        // 20,480, year>=2020 22,375 vs 22,094. Eq/Ne keep the legacy
        // own-row model (year=2000 799 vs 736 would inflate under ∃).
        NumField::Date | NumField::Year if matches!(o, Cmp::Gt | Cmp::Ge | Cmp::Lt | Cmp::Le) => {
            let is_year = matches!(*field, NumField::Year);
            let today = ix.today;
            let mut bm = scan(ix, move |i| {
                let c = &ix.cards[i as usize];
                let pass = |rel: u32| -> bool {
                    if rel == 0 {
                        return false;
                    }
                    let x = if is_year {
                        (rel / 10_000) as f32
                    } else {
                        rel as f32
                    };
                    cmp_f(x, o, v)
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
        _ => {
            let f = *field;
            // Parity w6a: price comparisons are ∃-over-printings —
            // own printing OR any all_cards side print (variant/
            // promo/foreign rows carry prices the default dump
            // lacks). Eq and Ne are deliberately NOT extended:
            // goldens usd=5 (61 overshoot with ∃) and Ne trivially
            // match everything once any print of any language is
            // considered; own-value semantics stay closer upstream.
            let rescue_high = matches!(o, Cmp::Gt | Cmp::Ge) && v >= 2.0;
            let pk = if ix.side.loaded && !matches!(o, Cmp::Ne | Cmp::Eq) {
                match price_kind(f) {
                    // usd_etched has no own-row slot: always side.
                    Some(5) => Some(5),
                    // other kinds: side fallback is off unless
                    // explicitly enabled (see prints::side_prices_enabled)
                    // — EXCEPT high-band lower-bound queries (v>=2),
                    // where genuine special-drop printings missing
                    // from default-cards are real matches (w5 DRIFT
                    // usd>5 6125→6264 vs 6229; low-band 0.25/1 rows
                    // stay exactly w5 because v<2 never rescues).
                    Some(k) if prints::side_prices_enabled() => Some(k),
                    Some(k @ (0 | 1 | 3 | 4)) if rescue_high => Some(k),
                    _ => None,
                }
            } else {
                None
            };
            scan(ix, move |i| {
                let x = num_field(ix, i as usize, f);
                if !x.is_nan() {
                    // Own printing carries the price field: it is
                    // authoritative (w5 model). w6a calibration:
                    // letting side prints rescue a FAILING own price
                    // pushed usd>0.25 to 21365 vs upstream 21115 —
                    // upstream prices the DISPLAYED printing.
                    return cmp_f(x, o, v);
                }
                match pk {
                    Some(k) => side_price_any(ix, i, k, |y| cmp_f(y, o, v)),
                    None => false,
                }
            })
        }
    }
}

pub(super) fn eval_compare_range(
    field: &NumField,
    lo: &f32,
    hi: &f32,
    ix: &Index,
    w: &mut Vec<String>,
) -> RoaringBitmap {
    let (lo, hi) = (*lo, *hi);
    let f = *field;
    let pk = if ix.side.loaded {
        match price_kind(f) {
            Some(5) => Some(5),
            Some(k) if prints::side_prices_enabled() => Some(k),
            _ => None,
        }
    } else {
        None
    };
    scan(ix, |i| {
        let x = num_field(ix, i as usize, f);
        if !x.is_nan() {
            return x >= lo && x <= hi;
        }
        match pk {
            Some(k) => side_price_any(ix, i, k, |y| y >= lo && y <= hi),
            None => false,
        }
    })
}

pub(super) fn eval_compare_cross(
    a: &NumField,
    op: &Cmp,
    b: &NumField,
    ix: &Index,
    w: &mut Vec<String>,
) -> RoaringBitmap {
    let (a, o, b) = (*a, *op, *b);
    scan(ix, |i| {
        let va = num_field(ix, i as usize, a);
        let vb = num_field(ix, i as usize, b);
        !va.is_nan() && !vb.is_nan() && cmp_f(va, o, vb)
    })
}

pub(super) fn eval_rarity(r: &u8, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    if *r as usize >= 8 {
        RoaringBitmap::new()
    } else if *r == 6 && ix.side.loaded {
        // Parity w6a: rarity:timeshifted — the timeshifted prints
        // (Time Shift-style special drops) exist only in the
        // all_cards bulk: default-cards gave 0 vs upstream 347.
        let bit = 1u8 << 6;
        scan(ix, |i| {
            ix.cards[i as usize].rarity == 6
                || ix.side.rar_or[ix.card_oracle[i as usize] as usize] & bit != 0
        })
    } else {
        ix.rarity_idx[*r as usize].clone()
    }
}

/// Dispatch for the filter variants handled by this module.
pub(super) fn eval(f: &Filter, ix: &Index, w: &mut Vec<String>) -> Option<RoaringBitmap> {
    match f {
        Filter::Cmp { field, op, val } => Some(eval_compare_field(field, op, val, ix, w)),
        Filter::CmpRange { field, lo, hi } => Some(eval_compare_range(field, lo, hi, ix, w)),
        Filter::CrossCmp { a, op, b } => Some(eval_compare_cross(a, op, b, ix, w)),
        Filter::Rarity(r) => Some(eval_rarity(r, ix, w)),
        _ => None,
    }
}
