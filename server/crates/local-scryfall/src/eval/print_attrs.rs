//! Per-printing attribute filters: collector numbers, has-flags, prices,
//! finishes, layout, watermarks, produces, parity.

use super::{cn_match, scan, side_price_any};
use crate::index::{
    Card, Index, F2_HIDDEN, F2_NAME_SLASH, F2_TOKEN, FIN_ETCHED, FIN_FOIL, FIN_NONFOIL,
    F_BOOSTER_FLAG, F_FULLART, F_HAS_IND, F_HAS_TEXT, F_HAS_WM, F_HIRES, F_PROMO, F_SPOTLIGHT,
    F_TEXTLESS,
};
use crate::prints;
use crate::query::{
    Cmp, Filter, HAS_ALCHEMY, HAS_ARTIST, HAS_ARTSERIES, HAS_BOOSTER, HAS_ETCHED, HAS_EXTART,
    HAS_FLAVOR, HAS_FOIL, HAS_FULLART, HAS_HIRES, HAS_INDICATOR, HAS_NONFOIL, HAS_PROMO,
    HAS_REPRINT, HAS_SPOTLIGHT, HAS_TEXT, HAS_TEXTLESS, HAS_UNIQUE, HAS_VIDEO, HAS_WATERMARK,
};
use roaring::RoaringBitmap;
/// Whether `cmc:` even/odd asks for even or odd converted mana cost.
/// Replaces the parsed bool so the filter function reads by intent.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CmcParity {
    Even,
    Odd,
}

impl CmcParity {
    pub(super) fn of(even: bool) -> Self {
        if even {
            Self::Even
        } else {
            Self::Odd
        }
    }
}

pub(super) fn eval_collector_number(
    op: &Cmp,
    num: &u32,
    full: &Option<String>,
    ix: &Index,
    w: &mut Vec<String>,
) -> RoaringBitmap {
    // Parity w5 §1 (borrow-plan): per-printing collector-number
    // compare with (numeric_prefix, alpha_suffix) PAIR ordering —
    // "12b" > "12" > "9". Quantifier model validated on the bulk
    // dump against cached upstream answers: pure-numeric query
    // values use ∃-over-printings (suffixed prints are NULL for
    // range ops; alpha-only bonus prints satisfy >=/>), while an
    // alpha-suffixed query value ("12a") uses ∀-over-printings —
    // golden cn>12a 24987 EXACT, cn>=12a 24989 vs 25064 (−0.3%).
    // '=' keeps exact-string semantics (cn=12a). Pool visibility is
    // enforced uniformly by the api layer's id_vis_bits gate.
    let op = *op;
    let num = *num;
    let full = full.clone();
    let print_ok = {
        let full = full.clone();
        move |c: &Card| -> bool {
            cn_match(
                op,
                num,
                full.as_deref(),
                &ix.strings[c.collector_number as usize],
                c.cn_val,
            )
        }
    };
    if full.is_some() && matches!(op, Cmp::Gt | Cmp::Ge) {
        // ∀-over-printings: oracle matches only when EVERY printing
        // satisfies the pair comparison. Parity w6a calibration: the
        // upper-bound alpha queries are ∀ upstream (golden cn>12a
        // 24987 vs 25018 with default prints; adding side prints
        // moved it away from golden), while < / <= with an alpha
        // suffix are ∃ upstream (golden cn<12a 3082: page-1 members
        // like ['178','171','2','319'] carry only ONE low print —
        // ∀ over the oracle's printings would exclude them).
        let mut bm = RoaringBitmap::new();
        for pr in ix.oracle_prints.iter() {
            let mut all = true;
            for i in pr.iter() {
                if !print_ok(&ix.cards[i as usize]) {
                    all = false;
                    break;
                }
            }
            if all && !pr.is_empty() {
                bm |= pr;
            }
        }
        return bm;
    }
    // Parity w6a: ∃-over-printings also quantifies over the
    // all_cards side records — variant sub-numbers (12a), bonus
    // sheets and gated prints now exist for the oracle. The
    // ∀-path above stays default-cards-only (w5 goldens validated
    // there).
    let alpha = full.is_some();
    // Parity w7 (borrow A5): LOWER-BOUND ranges (cn>100, cn>=100)
    // quantify ∃ over DEF ∪ allprints for BOTH numeric and alpha
    // query values (w6 kept the side leg alpha-only, leaving
    // cn>100 at 24,624 vs golden 23,492), and every row — default
    // or side — must pass the replay's hidden-set / hidden-set_type
    // row gate (OTAG_HIDDEN_SETS ∪ ID_EXTRA_*). Promos DO feed it
    // (golden cn>100 is:promo = 4,947; the old promo/variation/
    // token/nonen side gate cost ~1,400 oracles). ALPHA upper
    // bounds (cn<12a) join the side leg + row gate (golden 3,082:
    // replay 3,135, page-1 members all present). NUMERIC upper
    // bounds (cn<100 19,483, cn<=1 452) stay on the w6 default-only
    // model — the replay did not validate them and gating their
    // hidden-set low prints regressed cn<100 19,310→18,507.
    // Eq/Ne keep the w5 twin model untouched (cn=12a 387/cn=1 445).
    let lower = matches!(op, Cmp::Gt | Cmp::Ge);
    let range = lower || (alpha && matches!(op, Cmp::Lt | Cmp::Le));
    let side = ix.side.loaded && (alpha || range);
    let ix2 = ix;
    let own_ok = move |c: &Card| -> bool {
        if range {
            !crate::index::is_pool_hidden_set(&ix2.strings[c.set as usize])
                && !crate::index::is_hidden_set_type(&ix2.strings[c.set_type as usize])
                && print_ok(c)
        } else {
            // alpha Eq/Ne: w5 model — no extra own-row gate.
            print_ok(c)
        }
    };
    scan(ix, move |i| {
        let c = &ix.cards[i as usize];
        let own = own_ok(c);
        if !side {
            return own;
        }
        if alpha && op == Cmp::Eq {
            // cn=12a: keep the w5 exact-string OR bare-numeric-twin
            // model (387 vs golden 290, DRIFT either way). w6a
            // experiment note: all_cards holds only 8 literal '12a'
            // rows (variants ride †/★/letter sheets elsewhere), so
            // requiring a side exact-match collapsed 387->3 — the
            // side index adds NOTHING for suffixed equality.
            return own;
        }
        own || prints::recs(ix, i).iter().any(|p| {
            let pass = if range {
                // w7 replay row gate (see above): hidden set codes
                // and hidden set_types are the only exclusions.
                p.flags & (prints::SR_HIDSET | prints::SR_HIDST) == 0
            } else {
                // alpha Ne keeps the w6a pool gate.
                p.flags
                    & (prints::SR_PROMO
                        | prints::SR_VARIATION
                        | prints::SR_TOKEN
                        | prints::SR_NONEN)
                    == 0
            };
            pass && cn_match(
                op,
                num,
                full.as_deref(),
                &ix.side.strings[p.cn as usize],
                p.cn_val,
            )
        })
    })
}

pub(super) fn eval_has_field(kind: &u8, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    let k = *kind;
    scan(ix, move |i| {
        let c = &ix.cards[i as usize];
        // Parity w6a: finish predicates are ∃-over-printings —
        // etched/foil variants live only in the all_cards bulk; fx
        // is the oracle's OR-ed finishes across ALL printings.
        let fx = if ix.side.loaded {
            ix.side.fin_or[ix.card_oracle[i as usize] as usize]
        } else {
            0
        };
        match k {
            HAS_WATERMARK => c.flags & F_HAS_WM != 0,
            HAS_INDICATOR => c.flags & F_HAS_IND != 0,
            HAS_FOIL => c.finishes & FIN_FOIL != 0 || fx & FIN_FOIL != 0,
            HAS_ETCHED => c.finishes & FIN_ETCHED != 0 || fx & FIN_ETCHED != 0,
            HAS_NONFOIL => c.finishes & FIN_NONFOIL != 0,
            HAS_HIRES => c.flags & F_HIRES != 0,
            HAS_VIDEO => false,
            HAS_BOOSTER => c.flags & F_BOOSTER_FLAG != 0,
            HAS_SPOTLIGHT => c.flags & F_SPOTLIGHT != 0,
            HAS_TEXT => c.flags & F_HAS_TEXT != 0,
            HAS_FLAVOR => !ix.strings[c.flavor as usize].is_empty(),
            HAS_ALCHEMY => &ix.strings[c.set_type as usize] == "alchemy",
            // parity w5 §4 (borrow-plan): these arms previously fell
            // through to a catch-all binding (the HAS_* constants
            // were never imported — the arms compiled as wildcard
            // patterns, making every one of them return the reprint
            // bitmap: the flat 17,602 for has:artist/textless/…).
            // Rules now follow the validated print-attribute spec.
            HAS_REPRINT => c.reprint,
            HAS_UNIQUE => {
                // has:unique == is:unique: visible oracle never
                // flagged reprint (mirrors the is:unique arm).
                let r = ix.card_oracle[i as usize] as usize;
                let st = &ix.oracle_stats[r];
                st.visible && !st.reprint && c.flags2 & F2_HIDDEN == 0
            }
            HAS_ARTIST => !ix.strings[c.artist as usize].is_empty(),
            HAS_PROMO => c.flags & F_PROMO != 0,
            HAS_ARTSERIES => {
                // Parity w6a: upstream has:artseries returns the
                // art-series prints themselves (golden 2,352 = the
                // default dump's own double-sided art rows; the is:
                // term path validated that exact number behind the
                // NAME_SLASH condition — art rows ARE hidden-flagged
                // so the F2_HIDDEN guard may not apply to them).
                // The old oracle_stats.has_artseries route never
                // fired: art prints carry their OWN oracle_id.
                let r = ix.card_oracle[i as usize] as usize;
                if &ix.strings[c.layout as usize] == "art_series" {
                    return c.flags2 & F2_NAME_SLASH != 0;
                }
                ix.side.art_or.get(r).copied().unwrap_or(0) != 0 && c.flags2 & F2_HIDDEN == 0
            }
            HAS_TEXTLESS => c.flags & F_TEXTLESS != 0,
            HAS_FULLART => c.flags & F_FULLART != 0,
            HAS_EXTART => {
                c.ffx
                    & (1u32
                        << crate::index::FFX_LIST
                            .iter()
                            .position(|x| *x == "extendedart")
                            // INFALLIBLE: "extendedart" is a member of the constant FFX_LIST.
                            .expect("extendedart in FFX_LIST"))
                    != 0
            }
            _ => false,
        }
    })
}

pub(super) fn eval_price_exists(kind: &u8, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    let k = *kind as usize;
    let sk = *kind;
    let side = ix.side.loaded;
    scan(ix, move |i| {
        // kind 5 = usd_etched: the slim dump has no such price slot
        // — presence resolves exclusively over the side index.
        let own = k < 5 && {
            let p = ix.cards[i as usize].prices[k];
            !p.is_nan() && p > 0.0
        };
        if own {
            return true;
        }
        // Parity w6a: presence of a price on ANY printing counts for
        // usd_etched only (no own slot exists); other kinds keep the
        // w5 own-row semantics behind SCRYFALL_SIDE_PRICES=1 (side
        // rescue inflated usd: to 32922 vs upstream 21259).
        (sk == 5 || prints::side_prices_enabled()) && side_price_any(ix, i, sk, |y| y > 0.0)
    })
}

pub(super) fn eval_layout(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    ix.layout_idx.get(v.as_str()).cloned().unwrap_or_else(|| {
        w.push(format!("unknown layout: {v}"));
        RoaringBitmap::new()
    })
}

pub(super) fn eval_watermark(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    let q = v.clone();
    scan(ix, move |i| {
        let c = &ix.cards[i as usize];
        &ix.strings[c.watermark as usize] == q.as_str()
    })
}

pub(super) fn eval_produces(kind: &u8, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    let k = *kind;
    if k & 128 != 0 {
        // exact colour set (produces=wu): those colours and no others,
        // colourless production ignored.
        let kk = k & 31;
        return scan(ix, move |i| {
            let pr = ix.cards[i as usize].produced & 31;
            pr == kk
        });
    }
    if k & 64 != 0 {
        return scan(ix, |i| ix.cards[i as usize].produced != 0);
    }
    if k & 32 != 0 {
        return scan(ix, |i| ix.cards[i as usize].produced & 32 != 0);
    }
    scan(ix, move |i| {
        let pr = ix.cards[i as usize].produced;
        pr & k == k
    })
}

pub(super) fn eval_cmc_parity(parity: CmcParity, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    let e = parity == CmcParity::Even;
    scan(ix, move |i| {
        let cmc = ix.cards[i as usize].cmc;
        !cmc.is_nan() && cmc.fract() == 0.0 && ((cmc as u32) % 2 == 0) == e
    })
}

pub(super) fn eval_not_value(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    match v.as_str() {
        "reprint" | "reprints" => {
            // upstream not:reprint is a PER-PRINT predicate: the
            // query's AND must land on the same printing (golden:
            // 'frame:2015 not:reprint' 19792 vs 25197 when the two
            // terms are evaluated per-oracle separately; 'not:reprint
            // game:paper' 33127 vs oracle-complement 15491). A card
            // matches when it has >=1 non-token/non-hidden/non-aux
            // printing WITHOUT the bulk reprint flag.
            scan(ix, |i| {
                let c = &ix.cards[i as usize];
                !c.reprint
                    && c.flags2 & (F2_TOKEN | F2_HIDDEN) == 0
                    && !crate::index::is_aux_layout(&ix.strings[c.layout as usize])
                    && !crate::index::is_aux_set_type(&ix.strings[c.set_type as usize])
            })
        }
        "universesbeyond" | "universes_beyond" | "beyond" => scan(ix, |i| {
            ix.strings[ix.cards[i as usize].ptypes as usize]
                .split(',')
                .all(|t| t != "universesbeyond")
        }),
        other => {
            w.push(format!("unknown not: value '{other}' (ignored)"));
            ix.universe.clone()
        }
    }
}

pub(super) fn eval_new_kind(mask: &u8, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    let m = *mask;
    scan(ix, move |i| ix.cards[i as usize].new_flags & m == m)
}

/// Dispatch for the filter variants handled by this module.
pub(super) fn eval(f: &Filter, ix: &Index, w: &mut Vec<String>) -> Option<RoaringBitmap> {
    match f {
        Filter::CnCmp { op, num, full } => Some(eval_collector_number(op, num, full, ix, w)),
        Filter::HasField(kind) => Some(eval_has_field(kind, ix, w)),
        Filter::PriceExists(kind) => Some(eval_price_exists(kind, ix, w)),
        Filter::Layout(v) => Some(eval_layout(v, ix, w)),
        Filter::Watermark(v) => Some(eval_watermark(v, ix, w)),
        Filter::Produces(kind) => Some(eval_produces(kind, ix, w)),
        Filter::Parity(even) => Some(eval_cmc_parity(CmcParity::of(*even), ix, w)),
        Filter::NotVal(v) => Some(eval_not_value(v, ix, w)),
        Filter::NewKind(mask) => Some(eval_new_kind(mask, ix, w)),
        _ => None,
    }
}
