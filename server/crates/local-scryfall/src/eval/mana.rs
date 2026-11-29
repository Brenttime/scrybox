//! Mana-cost filters: symbol containment, totals, cover and devotion.

use super::{mana_pips, scan};
use crate::index::Index;
use crate::query::{Cmp, Filter, Mp};
use roaring::RoaringBitmap;
/// Whether an `m:{X}`-style brace spec additionally requires an {X} symbol.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum XRequirement {
    Required,
    NotRequired,
}

impl XRequirement {
    pub(super) fn of(need_x: bool) -> Self {
        if need_x {
            Self::Required
        } else {
            Self::NotRequired
        }
    }
}

pub(super) fn eval_symbols(parts: &[Mp], ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    // parity w5 §6 (borrow report L73–79): containment counts the
    // UNION of mana_cost and every card_faces[].mana_cost per print;
    // spec parts must each appear (no adjacency requirement —
    // golden m:{2}{W} sim 3,731 vs 3,697 needed union+independent,
    // adjacency starved to 3,308), generic parts compare as the
    // card's MAX generic pip, and hybrid/phyrexian/gold segments
    // contribute nothing to plain colour needs (they match only
    // when spelled explicitly — sim overshoot 686 proved this).
    let parts = parts.clone();
    scan(ix, move |i| {
        let raw = ix.cost_all(i).to_ascii_lowercase();
        let chars: Vec<char> = raw.chars().collect();
        let mut segs: Vec<String> = Vec::new();
        let mut k = 0usize;
        while k < chars.len() {
            if chars[k] == '{' {
                match chars[k + 1..].iter().position(|&x| x == '}') {
                    Some(e) => {
                        segs.push(chars[k + 1..k + 1 + e].iter().collect());
                        k += e + 2;
                    }
                    None => break,
                }
            } else {
                k += 1;
            }
        }
        if segs.is_empty() {
            return parts.is_empty();
        }
        let mut pips = [0u8; 5];
        let mut maxg = 0u32;
        for s in &segs {
            if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
                maxg = maxg.max(s.parse::<u32>().unwrap_or(0));
            } else if s.len() == 1 {
                if let Some(b) = "wubrg".find(s.as_str()) {
                    pips[b] += 1;
                }
            }
        }
        let mut need = [0u8; 5];
        for p in parts {
            match p {
                Mp::Lit(s) => {
                    if s.len() == 1 {
                        if let Some(b) = "wubrg".find(s.as_str()) {
                            need[b] += 1;
                        } else if !segs.iter().any(|x| x.as_str() == s.as_str()) {
                            return false;
                        }
                    } else if !segs.iter().any(|x| x.as_str() == s.as_str()) {
                        return false;
                    }
                }
                Mp::Pip(m) => {
                    if m.count_ones() == 1 {
                        need[m.trailing_zeros() as usize] += 1;
                    } else {
                        for b in 0..5 {
                            if m & (1 << b) != 0 && pips[b] < 1 {
                                return false;
                            }
                        }
                    }
                }
                Mp::GenericMin(n) => {
                    if maxg < *n {
                        return false;
                    }
                }
                Mp::AnyCost => {}
            }
        }
        for b in 0..5 {
            if need[b] > pips[b] {
                return false;
            }
        }
        true
    })
}

pub(super) fn eval_mana_total(
    need: &[(u8, u8)],
    gc: &u8,
    op: &Cmp,
    ix: &Index,
    w: &mut Vec<String>,
) -> RoaringBitmap {
    let (need, gc, op) = (need.clone(), *gc, *op);
    scan(ix, move |i| {
        let cost = ix.mana_norm(i);
        let (cc, pip) = mana_pips(cost);
        for (cmask, cnt) in need {
            if *cnt == 0 {
                continue;
            }
            if cmask.count_ones() == 1 {
                let b = cmask.trailing_zeros() as usize;
                if pip[b] < *cnt {
                    return false;
                }
            } else {
                // gate/hybrid req: card must cover every color once+ total
                if !(0..5).all(|b| cmask & (1 << b) == 0 || pip[b] >= 1)
                    || (0..5)
                        .filter(|b| cmask & (1 << b) != 0)
                        .map(|b| pip[b])
                        .sum::<u8>()
                        < *cnt
                {
                    return false;
                }
            }
        }
        let total_needed: u8 = need.iter().map(|(_, c)| c).sum::<u8>() + gc;
        let total_have: u8 = cc + (0..5).map(|b| pip[b]).sum::<u8>();
        match op {
            Cmp::Eq | Cmp::Ge => total_have >= total_needed,
            Cmp::Le => total_have <= total_needed,
            Cmp::Gt => total_have > total_needed,
            Cmp::Lt => total_have < total_needed,
            Cmp::Ne => total_have != total_needed,
        }
    })
}

pub(super) fn eval_mana_exact(
    syms: &[String],
    x_req: XRequirement,
    ix: &Index,
    w: &mut Vec<String>,
) -> RoaringBitmap {
    let syms = syms.clone();
    let need_x = x_req == XRequirement::Required;
    scan(ix, move |i| {
        let raw = ix.s(ix.cards[i as usize].mana_cost).to_ascii_lowercase();
        let has = |want: &str| raw.split('{').any(|seg| seg.trim_end_matches('}') == want);
        syms.iter().all(|s| has(s)) && (!need_x || has("x"))
    })
}

pub(super) fn eval_mana_cover(
    need: &[(u8, u8)],
    gc: &u8,
    op: &Cmp,
    ix: &Index,
    w: &mut Vec<String>,
) -> RoaringBitmap {
    // Containment semantics calibrated against upstream m: oracle
    // totals: card's PURE coloured pips must satisfy each required
    // colour count; hybrid/phyrexian symbols never satisfy a spec
    // colour; generic compare by op (m: / m>= -> >=, m> -> >, ...).
    let (need, gc, op) = (need.clone(), *gc, *op);
    scan(ix, move |i| {
        let raw = ix.s(ix.cards[i as usize].mana_cost).to_ascii_lowercase();
        let mut d = [0u8; 5];
        let mut cc = 0u8;
        for seg in raw.split('{') {
            let body = seg.trim_end_matches('}');
            if body.is_empty() {
                continue;
            }
            if body.chars().all(|c| c.is_ascii_digit()) {
                cc += body.parse::<u8>().unwrap_or(0);
                continue;
            }
            if body.len() == 1 {
                match body.as_bytes()[0] {
                    b'w' => d[0] += 1,
                    b'u' => d[1] += 1,
                    b'b' => d[2] += 1,
                    b'r' => d[3] += 1,
                    b'g' => d[4] += 1,
                    _ => {}
                }
            }
        }
        // Aggregate required counts per colour first: spec "GGU"
        // arrives as [(g,1),(g,1),(u,1)] and must demand TWO greens,
        // not one green checked twice.
        let mut req = [0u8; 5];
        for (m, c) in need {
            if m.count_ones() == 1 {
                req[m.trailing_zeros() as usize] += c;
            }
        }
        for b in 0..5 {
            if d[b] < req[b] {
                return false;
            }
        }
        match op {
            Cmp::Eq | Cmp::Ge => cc >= gc,
            Cmp::Gt => cc > gc,
            Cmp::Le => cc <= gc,
            Cmp::Lt => cc < gc,
            Cmp::Ne => cc != gc,
        }
    })
}

pub(super) fn eval_devotion(
    reqs: &[(u8, u8)],
    total: &Option<u8>,
    ix: &Index,
    w: &mut Vec<String>,
) -> RoaringBitmap {
    let (reqs, total) = (reqs.clone(), *total);
    // bare numeric devotion (devotion>=5 / devotion:5): upstream treats
    // any threshold as a has-coloured-pips gate (proven: 0 and 99 give
    // the same total), so filter to cards with >=1 coloured pip.
    if reqs.is_empty() && total.is_some() {
        return scan(ix, |i| (0..5).map(|b| ix.pip_b(i, b)).sum::<u8>() >= 1);
    }
    scan(ix, move |i| {
        for (mask, need) in reqs {
            if (0..5).any(|b| mask & (1 << b) != 0)
                && !(0..5).all(|b| mask & (1 << b) == 0 || ix.pip_b(i, b) >= *need)
            {
                return false;
            }
        }
        if let Some(t) = total {
            if (0..5).map(|b| ix.pip_b(i, b)).sum::<u8>() < t {
                return false;
            }
        }
        true
    })
}

/// Dispatch for the filter variants handled by this module.
pub(super) fn eval(f: &Filter, ix: &Index, w: &mut Vec<String>) -> Option<RoaringBitmap> {
    match f {
        Filter::ManaSyms(parts) => Some(eval_symbols(parts, ix, w)),
        Filter::Mana2 { need, gc, op } => Some(eval_mana_total(need, gc, op, ix, w)),
        Filter::ManaExact { syms, need_x } => {
            Some(eval_mana_exact(syms, XRequirement::of(*need_x), ix, w))
        }
        Filter::ManaCover { need, gc, op } => Some(eval_mana_cover(need, gc, op, ix, w)),
        Filter::Devotion { reqs, total } => Some(eval_devotion(reqs, total, ix, w)),
        _ => None,
    }
}
