//! Prefix search + token fuzzy matching (Damerau-Levenshtein over a query's
//! first-2-bytes candidate bucket).

use super::Index;
use roaring::RoaringBitmap;
use std::collections::HashMap;

impl Index {
    /// set codes whose lowercased set name contains `q` (for `in:`/`s:` by name).
    pub fn set_name_matches(&self, q: &str) -> Vec<String> {
        let mut out = Vec::new();
        if q.len() < 3 {
            return out;
        }
        for e in &self.sets {
            let name = self.s(e.name);
            if name.to_lowercase().contains(q) {
                out.push(self.s(e.code).to_lowercase());
            }
        }
        out
    }

    /// Cards whose NAME tokens fuzzy-match `q` (see [`prefix_edit_dist`]).
    /// Candidates come from the query's first-2-byte token bucket, so a word
    /// scan never touches the full 21k-token vocabulary; verification is exact.
    pub fn fuzzy_name_cards(&self, q: &str) -> RoaringBitmap {
        fuzzy_tok_cards(
            q,
            &self.name_tok_list,
            &self.name_tok_buckets,
            &self.name_tokens,
        )
    }

    /// Cards whose TYPE tokens fuzzy-match `q` — typo'd type words
    /// ("planezwalker" -> "planeswalker") still find the right cards.
    pub fn fuzzy_type_cards(&self, q: &str) -> RoaringBitmap {
        fuzzy_tok_cards(
            q,
            &self.type_tok_list,
            &self.type_tok_buckets,
            &self.type_tokens,
        )
    }

    /// Binary-search the sorted prefix table for `q`, return card ids whose lowercased
    /// name starts with q, up to `cap` (then truncates).
    pub fn prefix_hits(&self, q: &str, cap: usize) -> RoaringBitmap {
        let mut bm = RoaringBitmap::new();
        if q.is_empty() {
            return bm;
        }
        let start = self
            .prefix
            .binary_search_by(|&(off, _)| self.s(off).cmp(q))
            .unwrap_or_else(|p| p);
        let mut count = 0;
        for &(off, i) in &self.prefix[start..] {
            if !self.s(off).starts_with(q) {
                break;
            }
            bm.insert(i);
            count += 1;
            if count >= cap {
                break;
            }
        }
        bm
    }
}

/// Shared fuzzy engine: candidate tokens come from the query's first-2-byte
/// bucket; verification via [`prefix_edit_dist`] is exact. (Free function: it
/// never touches `Index` state beyond the passed tables.)
fn fuzzy_tok_cards(
    q: &str,
    list: &[Box<str>],
    buckets: &HashMap<u16, Vec<u32>>,
    map: &HashMap<String, RoaringBitmap>,
) -> RoaringBitmap {
    let mut bm = RoaringBitmap::new();
    let qb = q.as_bytes();
    if qb.len() < 3 {
        return bm;
    }
    let key = (u16::from(qb[0]) << 8) | u16::from(qb[1]);
    let Some(ids) = buckets.get(&key) else {
        return bm;
    };
    for &tid in ids {
        let tok = &list[tid as usize];
        if prefix_edit_dist(q, tok).is_some() {
            if let Some(cards) = map.get(&**tok) {
                bm |= cards;
            }
        }
    }
    bm
}

/// Min Damerau-Levenshtein distance between `q` and any *prefix* of token `t`
/// (i.e. the query word may be a typo'd, possibly truncated copy of the token).
/// Some(d) when d is within tolerance: 2 edits for words of 4+ chars, 1 edit
/// for 3-char words (below that fuzzy is pure noise). None otherwise.
pub fn prefix_edit_dist(q: &str, t: &str) -> Option<u8> {
    let query: Vec<char> = q.chars().collect();
    let qlen = query.len();
    if qlen < 3 {
        return None;
    }
    let tolerance: usize = usize::from(qlen >= 4) + 1;
    let token: Vec<char> = t.chars().take(qlen + tolerance).collect();
    let tlen = token.len();
    if tlen + tolerance < qlen {
        return None; // token too short to reach q within tolerance
    }
    let jmax = tlen.min(qlen + tolerance);
    // rolling DP rows: dp[i][j] = edit distance q[..i] -> t[..j]; the answer is
    // min dp[n][j] over prefix lengths j, so we never require consuming all of t.
    let mut prev2 = vec![0u16; jmax + 1]; // dp[i-2]
    let mut prev = vec![0u16; jmax + 1]; // dp[i-1]
    let mut cur = vec![0u16; jmax + 1]; // dp[i]
    for (j, cell) in prev.iter_mut().enumerate() {
        *cell = u16::try_from(j).unwrap_or(u16::MAX); // dp[0][j] = j insertions
    }
    for i in 1..=qlen {
        cur[0] = u16::try_from(i).unwrap_or(u16::MAX); // dp[i][0] = i deletions
        for j in 1..=jmax {
            let cost = u16::from(query[i - 1] != token[j - 1]);
            let mut d = prev[j] + 1; // delete from q
            d = d.min(cur[j - 1] + 1); // insert into q
            d = d.min(prev[j - 1] + cost); // substitute / match
            if i >= 2 && j >= 2 && query[i - 1] == token[j - 2] && query[i - 2] == token[j - 1] {
                d = d.min(prev2[j - 2] + 1); // adjacent transposition
            }
            cur[j] = d;
        }
        std::mem::swap(&mut prev2, &mut prev);
        std::mem::swap(&mut prev, &mut cur);
    }
    // Invariant for the slicing below: the `tlen + tolerance < qlen` early
    // return above guarantees qlen - tolerance <= tlen, and jmax <= tlen, so
    // start = qlen.saturating_sub(tolerance) <= jmax always holds here —
    // the range is never empty-reversed (mirrors the old n-maxd..=jmax loop,
    // which degenerated to None instead of panicking).
    let best = prev[qlen.saturating_sub(tolerance)..=jmax]
        .iter()
        .copied()
        .min()
        .unwrap_or(u16::MAX);
    usize::from(best).le(&tolerance).then_some(best as u8)
}
#[cfg(test)]
mod tests {
    use super::prefix_edit_dist;

    #[test]
    fn prefix_edit_dist_fuzzy_cases() {
        // the five regression words vs their intended tokens
        assert_eq!(prefix_edit_dist("lotsu", "lotus"), Some(1)); // transposition
        assert_eq!(prefix_edit_dist("lite", "lightning"), Some(2)); // prefix "ligh"
        assert_eq!(prefix_edit_dist("rital", "ritual"), Some(1)); // insert
        assert_eq!(prefix_edit_dist("planezwalker", "planeswalker"), Some(1)); // sub
        assert_eq!(prefix_edit_dist("tasigur", "tasigur"), Some(0));
        // exact prefix is free
        assert_eq!(prefix_edit_dist("dark", "darkness"), Some(0));
        // 3-char words stay at 1 edit; note the comparison is against any
        // PREFIX of the token: "drc" -> "dr" (prefix of druid) is 1 deletion,
        // while "drc" -> "dar"/"dark" needs 2 edits (n=3 caps tolerance at 1).
        assert_eq!(prefix_edit_dist("drc", "druid"), Some(1));
        assert_eq!(prefix_edit_dist("drc", "dark"), None);
        // bare type words must fuzzy-match the type-line vocabulary too
        assert_eq!(prefix_edit_dist("instantt", "instant"), Some(1));
        assert_eq!(prefix_edit_dist("enchanment", "enchantment"), Some(1));
    }

    #[test]
    fn prefix_edit_dist_rejects_far_words() {
        assert_eq!(prefix_edit_dist("mountain", "swamp"), None);
        assert_eq!(prefix_edit_dist("goblin", "elves"), None);
        assert_eq!(prefix_edit_dist("ab", "anything"), None); // q too short for fuzzy
        assert_eq!(prefix_edit_dist("bolt", "lightning"), None); // >2 edits
    }
}
