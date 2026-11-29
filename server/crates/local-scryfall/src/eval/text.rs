//! Name, oracle, type, keyword and other text-matching filters.

use super::fold_artist;
use super::nodes::prefix_union;
use super::scan;
use crate::index::Index;
use crate::prints;
use crate::query::Filter;
use rayon::iter::IntoParallelRefIterator;
use rayon::iter::ParallelIterator;
use roaring::RoaringBitmap;
pub(super) fn eval_filter_name(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    if !v.contains(' ') {
        let mut bm = RoaringBitmap::new();
        if let Some(b) = ix.name_tokens.get(v.as_str()) {
            bm |= b;
        }
        if !bm.is_empty() {
            return bm;
        }
    }
    let q = v.clone();
    scan(ix, |i| ix.name_lc(i).contains(&q))
}

pub(super) fn eval_filter_name_exact(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    let q = v.clone();
    scan(ix, |i| ix.name_lc(i) == q.as_str())
}

pub(super) fn eval_filter_name_text(q: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    // Parity w7 (borrow A2): bare pow*/tou* — substring over the
    // folded name ∪ flavor_name haystack; NO oracle text, NO type
    // line. Pool-gated by the api layer (replay ∩ vis = 94/85).
    let q = q.clone();
    scan(ix, |i| ix.s(ix.name_text[i as usize]).contains(q.as_str()))
}

pub(super) fn eval_filter_oracle(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    if v.contains(' ') {
        // phrases: contiguous substring on reminder-stripped oracle
        // text (whitespace-normalised). Golden: o:"forest walk" = 0
        // (cards print "forestwalk" as ONE word) — exact phrase, not
        // an AND of words.
        let q: String = v.split_whitespace().collect::<Vec<_>>().join(" ");
        scan(ix, |i| {
            let t: String = ix
                .otext_lc(i)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            t.contains(q.as_str())
        })
    } else {
        // Upstream o: matches the word as a SUBSTRING of oracle words
        // (tap -> taps/tapped/untap; angel -> archangel), on text with
        // (…) reminder stripped. Golden: oracle:tap ours(tokens)=1029
        // vs upstream 3770; substring scan lands ~3.7k.
        let mut bm = RoaringBitmap::new();
        if v.len() >= 2 {
            if let Some(b) = ix.otext_tokens.get(v.as_str()) {
                bm |= b;
            }
        }
        let q = v.clone();
        let mut hits: Vec<u32> = ix
            .otext_lc
            .par_iter()
            .enumerate()
            .filter(|(_, &off)| ix.s(off).contains(q.as_str()))
            .map(|(i, _)| i as u32)
            .collect();
        bm.extend(hits.drain(..));
        bm
    }
}

pub(super) fn eval_filter_full_oracle(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    let q = v.clone();
    scan(ix, move |i| ix.oracle_lc(i).contains(q.as_str()))
}

pub(super) fn eval_filter_flavor_text(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    let q = v.clone();
    scan(ix, move |i| {
        let c = &ix.cards[i as usize];
        ix.strings[c.flavor as usize].contains(q.as_str())
    })
}

pub(super) fn eval_filter_type(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    if v.contains(' ') {
        let q = v.replace(' ', "");
        scan(ix, |i| ix.type_lc(i).replace(' ', "").contains(&q))
    } else {
        let mut bm = RoaringBitmap::new();
        if let Some(b) = ix.type_tokens.get(v.as_str()) {
            bm |= b;
        }
        // Scryfall treats t:legend as t:legendary (supertype alias).
        if v == "legend" || v == "legendar" {
            if let Some(b) = ix.type_tokens.get("legendary") {
                bm |= b;
            }
        }
        if bm.is_empty() {
            bm = prefix_union(ix, &ix.type_tokens, v, 8192);
        }
        if bm.is_empty() {
            let q = v.clone();
            bm = scan(ix, |i| ix.type_lc(i).contains(&q));
        }
        bm
    }
}

pub(super) fn eval_filter_keyword(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    // EXACT keyword-phrase semantics (golden: keyword:Double = 138
    // "Double" keyword, not 288 word-token union; keyword:Companion
    // = 10, keyword:Void = 15). Hit on the full-phrase index wins
    // unconditionally; the word/prefix/fuzzy chain below is only the
    // legacy path for offline parse() callers without the enum.
    if let Some(b) = ix.keyword_phrase.get(v.as_str()) {
        return b.clone();
    }
    let mut bm = RoaringBitmap::new();
    if let Some(b) = ix.keyword_tokens.get(v.as_str()) {
        bm |= b;
    }
    if bm.is_empty() {
        bm = prefix_union(ix, &ix.keyword_tokens, v, 4096);
    }
    if bm.is_empty() {
        let q = v.clone();
        bm = scan(ix, |i| ix.s(ix.cards[i as usize].keywords).contains(&q));
    }
    if bm.is_empty() {
        // Hyphen/apostrophe keyword enums (Jump-start, Doctor's
        // companion, Hero's Reward, Power-up, Web-slinging,
        // Council's dilemma) are valid upstream (live-probed
        // 200/13, 200/25, 200/37, ...) but the raw value never
        // matches the word-keyed token maps — the tokenizer keeps
        // the hyphen/apostrophe while the maps split on them. Last
        // resort: normalized-phrase scan over oracle text, type
        // line and the keywords blob ('' and '-' fold to spaces so
        // "Doctor's companion" matches the reminder text).
        let norm_kw = |s: &str| -> String {
            s.to_lowercase()
                .chars()
                .map(|c| if c.is_alphanumeric() { c } else { ' ' })
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        let target = norm_kw(&v);
        if !target.is_empty() && target.contains(' ') {
            bm = scan(ix, |i| {
                let c = &ix.cards[i as usize];
                norm_kw(&ix.s(c.oracle_text)).contains(&target)
                    || norm_kw(&ix.s(c.type_line)).contains(&target)
                    || norm_kw(&ix.s(c.keywords)).contains(&target)
            });
            if !bm.is_empty() {
                return bm;
            }
        }
        if !v.contains(' ') {
            // single unknown word: before rejecting, allow the
            // reminder-text fallback — apostrophe/hyphen keywords
            // (Doctor's companion, Jump-start) arrive word-broken
            // from the tokenizer but ARE valid upstream enums.
            let in_text =
                ix.text_tokens.contains_key(v.as_str()) || ix.type_tokens.contains_key(v.as_str());
            if !in_text {
                // upstream 400s unknown single-word keyword enums
                // (k:destroy / keyword:angel) — mirror
                w.push(format!("\u{1}\"{v}\" is not a valid keyword"));
                return bm;
            }
        }
        // bulk `keywords` coverage is sparse; fall back to keyword
        // words appearing in oracle text / type line (reminder text)
        if let Some(b) = ix.text_tokens.get(v.as_str()) {
            bm |= b;
        }
        if let Some(b) = ix.type_tokens.get(v.as_str()) {
            bm |= b;
        }
    }
    bm
}

pub(super) fn eval_filter_mana(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    let q = v.replace(['{', '}'], "").to_lowercase();
    scan(ix, |i| ix.mana_norm(i).contains(&q))
}

pub(super) fn eval_filter_artist(v: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    // Parity w6a: artist: is ∃-over-printings AND accent-insensitive
    // (upstream artist:"volkan baga" = 255 incl. the 'Volkan Baǵa'
    // prints that only exist outside the default dump). Query is
    // folded, side strings are stored folded; the per-card mirror is
    // folded on the fly (µs-scale table map).
    let q = crate::eval::fold_artist(&v.to_lowercase());
    let side = ix.side.loaded;
    scan(ix, |i| {
        fold_artist(ix.artist_lc(i)).contains(&q)
            || (side
                && prints::recs(ix, i)
                    .iter()
                    .any(|p| ix.side.strings[p.artist as usize].contains(&q)))
    })
}

pub(super) fn eval_filter_regex(
    field: &u8,
    pat: &str,
    ix: &Index,
    w: &mut Vec<String>,
) -> RoaringBitmap {
    // Mana symbols in patterns ({T}, {W}) are literal braces; a raw
    // regex parse fails on them, so retry with braces escaped.
    let re = match regex::Regex::new(&format!("(?i){pat}")).or_else(|_| {
        let esc = pat.replace('{', "\\{").replace('}', "\\}");
        regex::Regex::new(&format!("(?i){esc}"))
    }) {
        Ok(r) => r,
        Err(e) => {
            w.push(format!("invalid regex: {e}"));
            return RoaringBitmap::new();
        }
    };
    let f = *field;
    scan(ix, |i| match f {
        0 => re.is_match(&ix.name_lc(i)),
        1 => re.is_match(&ix.oracle_lc(i)),
        _ => re.is_match(&ix.type_lc(i)),
    })
}

/// Dispatch for the filter variants handled by this module.
pub(super) fn eval(f: &Filter, ix: &Index, w: &mut Vec<String>) -> Option<RoaringBitmap> {
    match f {
        Filter::Name(v) => Some(eval_filter_name(v, ix, w)),
        Filter::NameExact(v) => Some(eval_filter_name_exact(v, ix, w)),
        Filter::NameText(q) => Some(eval_filter_name_text(q, ix, w)),
        Filter::Oracle(v) => Some(eval_filter_oracle(v, ix, w)),
        Filter::FullOracle(v) => Some(eval_filter_full_oracle(v, ix, w)),
        Filter::FlavorText(v) => Some(eval_filter_flavor_text(v, ix, w)),
        Filter::Type(v) => Some(eval_filter_type(v, ix, w)),
        Filter::Keyword(v) => Some(eval_filter_keyword(v, ix, w)),
        Filter::Mana(v) => Some(eval_filter_mana(v, ix, w)),
        Filter::Artist(v) => Some(eval_filter_artist(v, ix, w)),
        Filter::Regex { field, pat } => Some(eval_filter_regex(field, pat, ix, w)),
        _ => None,
    }
}
