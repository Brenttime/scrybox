use super::{eval_filter, scan};
use crate::index::Index;
use crate::query::{Filter, Node};
use rayon::iter::IntoParallelIterator;
use rayon::iter::ParallelIterator;
use roaring::RoaringBitmap;
pub(super) fn eval_node(node: &Node, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    match node {
        Node::All => ix.universe.clone(),
        Node::And(parts) => {
            let mut bm: Vec<RoaringBitmap> = parts.iter().map(|p| eval_node(p, ix, w)).collect();
            bm.sort_by_key(RoaringBitmap::len);
            let mut it = bm.into_iter();
            match it.next() {
                None => ix.universe.clone(),
                Some(mut acc) => {
                    for p in it {
                        acc &= &p;
                    }
                    acc
                }
            }
        }
        Node::Or(parts) => {
            let mut acc = RoaringBitmap::new();
            for p in parts {
                acc |= &eval_node(p, ix, w);
            }
            acc
        }
        Node::Not(inner) => {
            // Parity w7 (borrow A4): a BARE layout-negative query answers in
            // PRINT-COUNT mode: upstream subtracts oracles carrying the
            // layout anywhere in the UNGATED all-printings table — -is:mdfc
            // = distinct oracles with zero modal_dfc printings anywhere
            // (replay 38,878 vs cached golden 38,899 → CLOSE; the pool-
            // deduped w5 model gave 33,810 = DRIFT). api.rs skips the pool
            // gate for exactly this AST shape (uses_print_mode). Promo-attr
            // negatives (-is:fnm / -is:judge_gift) keep the w5 pool model —
            // this arm covers LAYOUT tags only.
            if let Node::Filter(Filter::Is(t)) = &**inner {
                if t == "mdfc" && ix.side.loaded {
                    let mdfc = scan(ix, |i| {
                        ix.side.mdfc_or[ix.card_oracle[i as usize] as usize] & 1 != 0
                    });
                    let mut r = ix.universe.clone();
                    r -= &mdfc;
                    return r;
                }
            }
            let a = eval_node(inner, ix, w);
            let mut r = ix.universe.clone();
            r -= &a;
            r
        }
        Node::Text(word) => eval_text(word, ix),
        Node::TextKw(word) => eval_text_kw(word, ix),
        Node::Phrase(phrase) => eval_phrase(phrase, ix),
        Node::Filter(f) => eval_filter(f, ix, w),
        // surface atoms only exist in parse_syntax output (never searched)
        Node::Atom(_) => RoaringBitmap::new(),
    }
}

/// Free-text single word: Scryfall's bare-word search matches NAMES only
/// (probed: "power" == name~power; oracle/type matches are key: filters).
fn eval_text(word: &str, ix: &Index) -> RoaringBitmap {
    // token maps key on for_each_token output, which drops apostrophes
    // ("doctor's" -> key "doctor"); the raw query token still carries them,
    // so fold apostrophes before any map lookup (upstream text search
    // matches Doctor's-companion cards for the bare words).
    let stripped: String;
    let word = if word.contains('\'') {
        stripped = word.replace('\'', "");
        stripped.as_str()
    } else {
        word
    };
    let mut bm = RoaringBitmap::new();
    if word.len() >= 2 {
        if let Some(b) = ix.name_tokens.get(word) {
            bm |= b;
        }
        if bm.len() < 2048 {
            let pfx = ix.prefix_hits(word, 2048);
            bm |= &pfx;
        }
        // Scryfall-like fuzzy matching as a FALLBACK only: plain-word tokens
        // with no solid exact/prefix hit ("lotsu" -> lotus, "lite" -> lightning,
        // "planezwalker" -> planeswalker). Exact/prefix hits always win.
        if bm.len() < 24 && word.len() >= 3 {
            bm |= &ix.fuzzy_name_cards(word);
        }
        // Upstream bare-word text is a NAME-SUBSTRING match, not token-only
        // (golden keyword-family residues: 'Up' after keyword:Level drop =
        // 333 names containing "up" incl. Abrupt Decay; 'strike' = 93 incl.
        // Sunstriker; 'night' = 332 incl. Nightmare). Union the substring
        // scan on top of exact/prefix instead of early-returning.
        bm |= &scan(ix, |i| ix.name_lc(i).contains(word));
        if !bm.is_empty() {
            return bm;
        }
    }
    // fallback: substring on name
    let q = word.to_string();
    scan(ix, |i| ix.name_lc(i).contains(&q))
}

/// STRICT free-word path (keyword-split residuals and `not:legal:X` trailing
/// words). Empirically calibrated against cached theirs (w6b): the upstream
/// answer for these trailing words is plain name-substring — adding the
/// exact-oracle-token OR (parent's original spec) overshoots every small
/// total (gigas 3 vs theirs 2, agenda 16 vs 1), so it is left out.
fn eval_text_kw(word: &str, ix: &Index) -> RoaringBitmap {
    let q = word.to_string();
    scan(ix, |i| ix.name_lc(i).contains(q.as_str()))
}

fn eval_phrase(phrase: &str, ix: &Index) -> RoaringBitmap {
    let q = phrase.to_string();
    let words: Vec<&str> = crate::index::tokenize(phrase);
    if !words.is_empty() {
        // candidate AND per name tokens: a phrase inside a name implies every
        // word is a name token.
        let and_field =
            |map: &std::collections::HashMap<String, RoaringBitmap>| -> Option<RoaringBitmap> {
                let mut acc: Option<RoaringBitmap> = None;
                for w in &words {
                    let b = map.get(*w)?;
                    acc = Some(match acc {
                        None => b.clone(),
                        Some(mut a) => {
                            a &= b;
                            a
                        }
                    });
                    if acc.as_ref().is_some_and(RoaringBitmap::is_empty) {
                        return Some(RoaringBitmap::new());
                    }
                }
                acc
            };
        let cand = match and_field(&ix.name_tokens) {
            Some(b) => b,
            None => RoaringBitmap::new(),
        };
        if !cand.is_empty() {
            let ids: Vec<u32> = cand.iter().collect();
            let kept: Vec<u32> = ids
                .into_par_iter()
                .filter(|&i| ix.name_lc(i).contains(&q))
                .collect();
            if !kept.is_empty() {
                return RoaringBitmap::from_iter(kept);
            }
        }
        // Name miss: quoted phrases also search the rules text / type line
        // (tests.sh contract: "deals 3 damage" -> Lightning Bolt). Live
        // Scryfall is stricter (names only) — this is a deliberate legacy
        // superset, documented in README.
        if let Some(c) = and_field(&ix.text_tokens) {
            if !c.is_empty() {
                let ids: Vec<u32> = c.iter().collect();
                let kept: Vec<u32> = ids
                    .into_par_iter()
                    .filter(|&i| ix.oracle_lc(i).contains(&q) || ix.type_lc(i).contains(&q))
                    .collect();
                return RoaringBitmap::from_iter(kept);
            }
        }
        return RoaringBitmap::new();
    }
    scan(ix, |i| {
        ix.name_lc(i).contains(&q) || ix.oracle_lc(i).contains(&q)
    })
}

pub(super) fn prefix_union(
    _ix: &Index,
    map: &std::collections::HashMap<String, RoaringBitmap>,
    w: &str,
    cap: usize,
) -> RoaringBitmap {
    // words sorted? HashMap — iterate keys with starts_with (small maps, fine at ms scale)
    let mut bm = RoaringBitmap::new();
    if w.len() < 2 {
        return bm;
    }
    let mut count = 0u64;
    for (k, v) in map {
        if k.len() > w.len() && k.starts_with(w) {
            bm |= v;
            count += v.len();
            if count > cap as u64 {
                break;
            }
        }
    }
    bm
}
