//! cardscan `norm_name` / `load_oracle` / `find_card_by_ocr` (`RapidFuzz`
//! branch: `process.extract(q, NORM_LIST, scorer=fuzz.ratio,
//! score_cutoff=60, limit=2)`), over the sidecar's own data files
//! (`oracle_titles.json` + `oracle_index.meta.json`).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use unicode_normalization::char::canonical_combining_class;
use unicode_normalization::UnicodeNormalization;

/// Minimum normalised ratio for a card name to be recognised at all
/// (cardscan scan.py `NAME_MATCH_MIN`).
pub const NAME_MATCH_MIN: f64 = 0.90;

pub fn norm_name(s: &str) -> String {
    let lowered = s.to_lowercase().replace('\u{2019}', "'");
    let folded: String = lowered
        .nfkd()
        .filter(|&c| canonical_combining_class(c) == 0)
        .collect();
    let mut out = String::with_capacity(folded.len());
    let mut gap = false;
    for c in folded.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.push(c);
        } else {
            gap = true;
        }
    }
    out
}

/// `oracle_index.meta.json`'s `excluded_titles`, norm-folded; a missing or
/// unparseable meta file means "nothing excluded", matching the sidecar.
fn read_excluded_titles(meta: &Path) -> HashSet<String> {
    let mut excluded = HashSet::new();
    let Ok(raw) = std::fs::read(meta) else {
        return excluded;
    };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&raw) else {
        return excluded;
    };
    for n in v
        .get("excluded_titles")
        .and_then(|x| x.as_array())
        .into_iter()
        .flatten()
    {
        if let Some(s) = n.as_str() {
            excluded.insert(norm_name(s));
        }
    }
    excluded
}

pub struct Oracle {
    /// Fuzzy candidate list, `norm_name`-folded (`RapidFuzz` `choices`).
    pub norm_list: Vec<String>,
    /// Same strings pre-split to `Vec<char>` (the fuzz kernel's hot input).
    pub norm_chars: Vec<Box<[char]>>,
    /// normalised form -> canonical title.
    pub norm_map: HashMap<String, String>,
    /// normalised titles rejected outright (`oracle_index.meta.json`).
    pub excluded: HashSet<String>,
    /// Python `ORACLE`: the exact searchable titles.
    pub names: HashSet<String>,
    /// [`fold_confusions`] form -> every (normalised name, title) folding to
    /// it. Kept in step with `norm_map` by `from_names`/`push`; exclusion is
    /// checked at lookup time because loaders edit `excluded` afterwards.
    /// Public like its siblings; extend it only through `push`.
    pub fold_map: HashMap<String, Vec<(String, String)>>,
}

/// Shortest normalised read the confusion rescue considers (issue #177).
const CONFUSION_MIN_CHARS: usize = 6;

/// Fold ONLY the recognizer's known title-glyph confusions (issue #177):
/// `l` -> `i` (title-case `I` read as `l`) and `e` -> `c` (`c` read as `e`).
/// Mirrors `foldConfusions` in `shared/clientScan/text.mjs`.
fn fold_confusions(q: &str) -> String {
    q.chars()
        .map(|c| match c {
            'l' => 'i',
            'e' => 'c',
            other => other,
        })
        .collect()
}

/// Record `(normalized, title)` under the folded form of `normalized`.
fn fold_insert(fold: &mut HashMap<String, Vec<(String, String)>>, normalized: &str, title: &str) {
    fold.entry(fold_confusions(normalized))
        .or_default()
        .push((normalized.to_string(), title.to_string()));
}

/// `RapidFuzz` `process.extract(..., scorer=fuzz.ratio, score_cutoff=60)`
/// cutoff (module header).
const FUZZ_CUTOFF: f64 = 60.0;
/// Python ranks the drop-lead noisy queries slightly below the raw query.
const NOISY_QUERY_PENALTY: f64 = 0.99;
/// Python's long-query acceptance gate: `len(q) >= 12 and best_r >= 0.86
/// and best_margin >= 0.12`.
const LONG_QUERY_MIN_CHARS: usize = 12;
const LONG_QUERY_ACCEPT: f64 = 0.86;
const LONG_QUERY_MARGIN: f64 = 0.12;

impl Oracle {
    /// Read the sidecar's `oracle_titles.json` (+ the excluded-title list
    /// from `oracle_index.meta.json` when present) out of `dir`.
    ///
    /// # Errors
    /// `oracle_titles.json` missing/unreadable or not a JSON array of
    /// strings.
    pub fn load(dir: &Path) -> Result<Oracle, String> {
        let titles = dir.join("oracle_titles.json");
        let raw = std::fs::read(&titles).map_err(|e| format!("{}: {e}", titles.display()))?;
        let names: Vec<serde_json::Value> =
            serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        let excluded = read_excluded_titles(&dir.join("oracle_index.meta.json"));
        let mut seen = HashSet::new();
        let names: Vec<String> = names
            .into_iter()
            .filter_map(|v| match v {
                serde_json::Value::String(s) if !s.is_empty() => Some(s),
                _ => None,
            })
            .filter(|s| seen.insert(s.clone()))
            .collect();
        Ok(Oracle::from_names(names, excluded))
    }

    /// Python builds `NORM_LIST` by iterating a `set` (hash-seed order); here
    /// the file order is kept, which is deterministic.
    pub fn from_names(names: Vec<String>, excluded: HashSet<String>) -> Oracle {
        let mut norm_list = Vec::with_capacity(names.len());
        let mut norm_map = HashMap::with_capacity(names.len());
        let mut fold_map = HashMap::with_capacity(names.len());
        let set: HashSet<String> = names.iter().cloned().collect();
        for n in names {
            let k = norm_name(&n);
            norm_list.push(k.clone());
            // Record fold ownership BEFORE norm_map dedupes: two raw titles
            // with one normalised form must still read as a collision.
            fold_insert(&mut fold_map, &k, &n);
            norm_map.insert(k, n);
        }
        let norm_chars = norm_list
            .iter()
            .map(|s: &String| s.chars().collect())
            .collect();
        Oracle {
            norm_list,
            norm_chars,
            norm_map,
            excluded,
            names: set,
            fold_map,
        }
    }

    /// Append one searchable normalized title (`NORM_MAP`/`NORM_LIST` push).
    pub fn push(&mut self, normalized: String, exact: String) {
        self.norm_chars.push(normalized.chars().collect());
        self.norm_list.push(normalized.clone());
        fold_insert(&mut self.fold_map, &normalized, &exact);
        self.norm_map.insert(normalized, exact);
    }

    /// Issue #177: `(title, score)` for the one title whose
    /// [`fold_confusions`] form equals the read's, or `None` when the read is
    /// short, matches no title, the folded form is shared (ambiguous /
    /// excluded), or the folded read occurs anywhere inside the folded form
    /// of any OTHER title or excluded name (crops: `recali` of Recalibrate
    /// is not Recall, `rcbound` of Arcbound Bruiser is not Rebound). Only
    /// consulted after the ordinary fuzzy match abstained, so it never
    /// changes an accepted title. Mirrors
    /// `confusionMatch` in `shared/clientScan/text.mjs`.
    fn confusion_match(&self, q: &str) -> Option<(&str, f64)> {
        if q.chars().count() < CONFUSION_MIN_CHARS {
            return None;
        }
        let key = fold_confusions(q);
        let entries = self.fold_map.get(&key)?;
        let (_, title) = entries.first()?;
        let unique = entries.iter().all(|(n, t)| {
            t == title && !self.excluded.contains(n) && self.norm_map.get(n) == Some(t)
        });
        if !unique {
            return None;
        }
        // A crop of a longer spelling owned by another title (or excluded)
        // is ambiguous: 'rcbound' of Arcbound Bruiser is not Rebound.
        let inside = |f: &str| f.len() > key.len() && f.contains(key.as_str());
        let other_owner = self.fold_map.iter().any(|(f, owners)| {
            inside(f)
                && owners
                    .iter()
                    .any(|(n, t)| t != title || self.excluded.contains(n))
        });
        if other_owner
            || self.excluded.iter().any(|e| {
                let f = fold_confusions(e);
                f == key || inside(&f)
            })
        {
            return None;
        }
        let qc: Vec<char> = q.chars().collect();
        let score = entries
            .iter()
            .map(|(n, _)| ratio(&qc, &n.chars().collect::<Vec<_>>()) * 0.01)
            .fold(0.0, f64::max);
        Some((title.as_str(), score))
    }

    /// The title [`Self::confusion_match`] would name, if any (tests).
    #[cfg(test)]
    fn confusion_title(&self, q: &str) -> Option<&str> {
        self.confusion_match(q).map(|(t, _)| t)
    }

    /// Returns (name, score) like Python `(name or None, float)`.
    pub fn find_card_by_ocr(&self, ocr: &str, threshold: f64) -> (Option<String>, f64) {
        if ocr.is_empty() {
            return (None, 0.0);
        }
        let q = norm_name(ocr);
        if q.is_empty() || self.excluded.contains(&q) {
            return (None, 0.0);
        }
        if let Some(n) = self.norm_map.get(&q) {
            return (Some(n.clone()), 1.0);
        }
        let mut queries = vec![q.clone()];
        let parts: Vec<&str> = q.split(' ').collect();
        for (drop, max_noise) in [(1usize, 4usize), (2, 7)] {
            if parts.len() > drop {
                let dropped: String = parts[..drop].concat();
                let tail = parts[drop..].join(" ");
                if dropped.chars().count() <= max_noise
                    && tail.chars().count() >= 4
                    && !queries.contains(&tail)
                {
                    queries.push(tail);
                }
            }
        }
        let (mut best, mut best_r, mut best_margin): (Option<usize>, f64, f64) = (None, 0.0, 0.0);
        let (mut best_query, mut best_tied) = (0usize, false);
        for (qi, query) in queries.iter().enumerate() {
            let found = self.extract2(query, FUZZ_CUTOFF);
            let Some((cand, score)) = found[0] else {
                continue;
            };
            let penalty = if qi == 0 { 1.0 } else { NOISY_QUERY_PENALTY };
            let ratio = score * 0.01 * penalty;
            let runner = match found[1] {
                Some((_, s)) => s * 0.01 * penalty,
                None => 0.0,
            };
            if ratio > best_r {
                best_r = ratio;
                best = Some(cand);
                best_margin = ratio - runner;
                best_query = qi;
                best_tied = found[1].is_some_and(|(_, s)| s >= score);
            }
        }
        let accepted = best_r >= threshold
            || (q.chars().count() >= LONG_QUERY_MIN_CHARS
                && best_r >= LONG_QUERY_ACCEPT
                && best_margin >= LONG_QUERY_MARGIN);
        // Issue #210: a read tying a DIFFERENT title within the winning
        // query names neither (catalog order must not pick); aliases of one
        // title are not rivals. Only a tied runner-up needs the full scan.
        // Ties ACROSS the drop-lead queries are out of scope (query order).
        let accepted = accepted
            && !(best_tied && best.is_some_and(|i| self.has_tied_rival(&queries[best_query], i)));
        match best {
            Some(i) if accepted => (self.norm_map.get(&self.norm_list[i]).cloned(), best_r),
            _ => match self.confusion_match(&q) {
                Some((title, score)) => (Some(title.to_string()), score),
                None => (None, best_r),
            },
        }
    }

    /// Every title owning the normalised spelling `n` (two raw titles can
    /// share one, e.g. `Rampant Growth` / `Rampant, Growth`; `norm_map`
    /// keeps only the last).
    fn owners<'a>(&'a self, n: &'a str) -> impl Iterator<Item = &'a String> + 'a {
        self.fold_map
            .get(&fold_confusions(n))
            .into_iter()
            .flatten()
            .filter(move |(k, _)| k == n)
            .map(|(_, t)| t)
    }

    /// Whether the entries scoring exactly what `norm_list[best]` scores
    /// against `query` belong to more than one title. Mirrors `hasTiedRival`
    /// in `shared/clientScan/text.mjs`.
    fn has_tied_rival(&self, query: &str, best: usize) -> bool {
        let qb: Vec<char> = query.chars().collect();
        let (Some(best_chars), Some(best_norm)) =
            (self.norm_chars.get(best), self.norm_list.get(best))
        else {
            return false;
        };
        let top = ratio(&qb, best_chars);
        let mut titles: HashSet<&String> = self.owners(best_norm).collect();
        if titles.len() > 1 {
            return true;
        }
        for (i, cand) in self.norm_chars.iter().enumerate() {
            if i == best || ratio_upper_bound(qb.len(), cand.len()) < top || ratio(&qb, cand) < top
            {
                continue;
            }
            titles.extend(self.owners(&self.norm_list[i]));
            if titles.len() > 1 {
                return true;
            }
        }
        false
    }

    /// Top-2 by `fuzz.ratio` >= cutoff; ties keep list order (`RapidFuzz`).
    fn extract2(&self, query: &str, cutoff: f64) -> [Option<(usize, f64)>; 2] {
        let qb: Vec<char> = query.chars().collect();
        let mut top: [Option<(usize, f64)>; 2] = [None, None];
        for (i, cand) in self.norm_chars.iter().enumerate() {
            // Upper bound: ratio <= 2*min/lensum; skip hopeless ones fast.
            let ub = ratio_upper_bound(qb.len(), cand.len());
            if ub < cutoff || top[1].is_some_and(|(_, s)| ub < s) {
                continue;
            }
            let s = ratio(&qb, cand);
            if s < cutoff {
                continue;
            }
            match top[0] {
                Some((_, s0)) if s <= s0 => match top[1] {
                    Some((_, s1)) if s <= s1 => {}
                    _ => top[1] = Some((i, s)),
                },
                _ => {
                    top[1] = top[0];
                    top[0] = Some((i, s));
                }
            }
        }
        top
    }
}

/// `RapidFuzz` `fuzz.ratio` (normalized Indel similarity * 100).
pub fn ratio(a: &[char], b: &[char]) -> f64 {
    ratio_from_lcs(lcs_len(a, b), a.len() + b.len())
}

/// The highest [`ratio`] two strings of these lengths can reach, computed
/// with `ratio`'s own arithmetic so a tie is never pruned by rounding
/// (issue #210: `ust elemental` vs Dust/Rust Elemental).
fn ratio_upper_bound(a: usize, b: usize) -> f64 {
    ratio_from_lcs(a.min(b), a + b)
}

fn ratio_from_lcs(lcs: usize, lensum: usize) -> f64 {
    if lensum == 0 {
        return 100.0;
    }
    let dist = lensum - 2 * lcs;
    let nd = dist as f64 / lensum as f64;
    (1.0 - nd) * 100.0
}

fn lcs_len(pattern: &[char], text: &[char]) -> usize {
    // Hyyrö bit-parallel LCS (RapidFuzz's kernel) for short ASCII patterns.
    if pattern.len() <= 64 && pattern.iter().all(char::is_ascii) {
        let mut pm = [0u64; 128];
        for (i, &ch) in pattern.iter().enumerate() {
            pm[ch as usize] |= 1u64 << i;
        }
        let mut state: u64 = !0;
        for &ch in text {
            let hits = if ch.is_ascii() { pm[ch as usize] } else { 0 };
            let carry_in = state & hits;
            state = state.wrapping_add(carry_in) | (state.wrapping_sub(carry_in));
        }
        let mask = if pattern.len() == 64 {
            !0
        } else {
            (1u64 << pattern.len()) - 1
        };
        return (!state & mask).count_ones() as usize;
    }
    lcs_dp(pattern, text)
}

fn lcs_dp(a: &[char], b: &[char]) -> usize {
    let mut prev = vec![0usize; b.len() + 1];
    let mut cur = vec![0usize; b.len() + 1];
    for &ca in a {
        for (j, &cb) in b.iter().enumerate() {
            cur[j + 1] = if ca == cb {
                prev[j] + 1
            } else {
                cur[j].max(prev[j + 1])
            };
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oracle() -> Oracle {
        let names = [
            "Syr Gwyn, Hero of Ashvale",
            "Relic Axe",
            "Cryogen Relic",
            "Nazgûl",
            "Fling",
            "Sentinel",
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        Oracle::from_names(
            names,
            ["goblin token"].iter().map(ToString::to_string).collect(),
        )
    }

    #[test]
    fn fuzzy_tie_between_distinct_titles_abstains_in_any_order() {
        let mut names = vec![
            "Hulldrifter".to_string(),
            "Mulldrifter".to_string(),
            "Nulldrifter".to_string(),
        ];
        for _ in 0..2 {
            let o = Oracle::from_names(names.clone(), HashSet::new());
            assert_eq!(o.find_card_by_ocr("bulldrifter", 0.88).0, None);
            assert_eq!(
                o.find_card_by_ocr("Mulldrifter", 0.88).0.as_deref(),
                Some("Mulldrifter")
            );
            names.reverse();
        }
    }

    #[test]
    fn fuzzy_tie_survives_bound_rounding_and_shared_spelling() {
        for names in [
            ["Dust Elemental", "Rust Elemental"],
            ["Rust Elemental", "Dust Elemental"],
        ] {
            let o = Oracle::from_names(
                names.iter().map(ToString::to_string).collect(),
                HashSet::new(),
            );
            assert_eq!(o.find_card_by_ocr("ust elemental", 0.88).0, None);
        }
        for names in [
            ["Rampant Growth", "Rampant, Growth"],
            ["Rampant, Growth", "Rampant Growth"],
        ] {
            let o = Oracle::from_names(
                names.iter().map(ToString::to_string).collect(),
                HashSet::new(),
            );
            assert_eq!(o.find_card_by_ocr("rampant growtx", 0.88).0, None);
        }
    }

    #[test]
    fn fuzzy_tie_hidden_behind_an_alias_runner_up_abstains() {
        let mut o = Oracle::from_names(
            vec!["Mulldrifter".to_string(), "Mulldriftey".to_string()],
            HashSet::new(),
        );
        // Alias of Mulldrifter listed first: the top two are both
        // Mulldrifter and the tied third title only a full scan finds.
        o.norm_list.insert(0, "mulldriftex".to_string());
        o.norm_chars.insert(0, "mulldriftex".chars().collect());
        o.fold_map
            .entry(fold_confusions("mulldriftex"))
            .or_default()
            .push(("mulldriftex".to_string(), "Mulldrifter".to_string()));
        o.norm_map
            .insert("mulldriftex".to_string(), "Mulldrifter".to_string());
        assert_eq!(o.find_card_by_ocr("mulldriftez", 0.88).0, None);
    }

    #[test]
    fn fuzzy_tie_between_aliases_of_one_title_still_matches() {
        let mut o = Oracle::from_names(vec!["Mulldrifter".to_string()], HashSet::new());
        o.push("mulldriftex".to_string(), "Mulldrifter".to_string());
        assert_eq!(
            o.find_card_by_ocr("mulldriftez", 0.88).0.as_deref(),
            Some("Mulldrifter")
        );
    }

    #[test]
    fn norm_name_folds_like_python() {
        assert_eq!(norm_name("Nazgûl"), "nazgul");
        assert_eq!(
            norm_name("  Hunter\u{2019}s  Insight!! "),
            "hunter s insight"
        );
        assert_eq!(norm_name("Æther Vial"), " ther vial".trim());
    }

    #[test]
    fn ratio_matches_rapidfuzz() {
        let a: Vec<char> = "this is a test".chars().collect();
        let b: Vec<char> = "this is a test!".chars().collect();
        assert!((ratio(&a, &b) - 96.551_724_137_931_03).abs() < 1e-9);
    }

    #[test]
    fn bitparallel_lcs_equals_dp() {
        let words = [
            "",
            "a",
            "syr gwyn hero of ashvale",
            "syrgwyn her0 of ashva1e",
            "relic axe",
            "cryogen relic",
            "aaaa",
            "abab",
        ];
        for x in words {
            for y in words {
                let (a, b): (Vec<char>, Vec<char>) = (x.chars().collect(), y.chars().collect());
                assert_eq!(lcs_len(&a, &b), lcs_dp(&a, &b), "{x} / {y}");
            }
        }
    }

    #[test]
    fn exact_fuzzy_and_excluded() {
        let o = oracle();
        assert_eq!(
            o.find_card_by_ocr("Nazgul", 0.9),
            (Some("Nazgûl".into()), 1.0)
        );
        assert_eq!(o.find_card_by_ocr("Goblin Token", 0.9), (None, 0.0));
        let (n, s) = o.find_card_by_ocr("Flinq", 0.9);
        assert_eq!(n, None);
        assert!((s - 0.8).abs() < 1e-12);
        // leading debris drop: "xx relic axe" -> tail "relic axe" at 0.99 penalty
        let (n, s) = o.find_card_by_ocr("xx Relic Axe", 0.9);
        assert_eq!(n.as_deref(), Some("Relic Axe"));
        assert!((s - 0.99).abs() < 1e-12);
    }

    fn reception_oracle(extra: &[&str], excluded: &[&str]) -> Oracle {
        let mut names: Vec<String> = ["Icy Reception", "Deception", "Grief"]
            .iter()
            .map(ToString::to_string)
            .collect();
        names.extend(extra.iter().map(ToString::to_string));
        Oracle::from_names(names, excluded.iter().map(ToString::to_string).collect())
    }

    #[test]
    fn confusion_rescue_reads_ley_reception_as_icy_reception() {
        // Issue #177 (telemetry c8jizyck-1568/1571): 'ley Reception' scores
        // below every fuzzy gate; folding only I/l and c/e names Icy
        // Reception exactly, never Deception.
        let o = reception_oracle(&[], &[]);
        for read in [
            "ley Reception",
            "lcy Reception",
            "Icy Rcccption",
            "ley Reeeption",
        ] {
            let (n, s) = o.find_card_by_ocr(read, NAME_MATCH_MIN);
            assert_eq!(n.as_deref(), Some("Icy Reception"), "{read}");
            assert!(s < 1.0, "{read}: a rescue is never an exact score ({s})");
        }
        // Other glyph errors are NOT folded: still abstains.
        assert_eq!(
            o.find_card_by_ocr("lcy Rcception x", NAME_MATCH_MIN).0,
            None
        );
        assert_eq!(o.find_card_by_ocr("Lley Reception", NAME_MATCH_MIN).0, None);
        // A normal accepted match is untouched.
        assert_eq!(
            o.find_card_by_ocr("Deception", NAME_MATCH_MIN),
            (Some("Deception".into()), 1.0)
        );
    }

    #[test]
    fn confusion_rescue_abstains_on_collisions_excluded_and_short_reads() {
        // Two titles with the same folded form: abstain.
        let o = reception_oracle(&["Alpha Elm", "Alpha Eim"], &[]);
        assert_eq!(o.find_card_by_ocr("aipha clm", NAME_MATCH_MIN).0, None);
        assert_eq!(o.confusion_title("aipha cim"), None);
        // An excluded name sharing the folded form: abstain.
        let o = reception_oracle(&[], &["icy rcception"]);
        assert_eq!(o.find_card_by_ocr("ley Reception", NAME_MATCH_MIN).0, None);
        // An alias pushed later that collides with a different title: abstain.
        let mut o = reception_oracle(&[], &[]);
        o.push("icy rcccption".into(), "Grief".into());
        assert_eq!(o.find_card_by_ocr("ley Reception", NAME_MATCH_MIN).0, None);
        // An alias of the SAME title stays unambiguous.
        let mut o = reception_oracle(&[], &[]);
        o.push("icy reccption".into(), "Icy Reception".into());
        assert_eq!(
            o.find_card_by_ocr("ley Reception", NAME_MATCH_MIN)
                .0
                .as_deref(),
            Some("Icy Reception")
        );
        // A loader that un-excludes a title later (add_paper_titles) makes it
        // rescuable again: exclusion is read at lookup time.
        let mut o = reception_oracle(&[], &["icy reception"]);
        assert_eq!(o.find_card_by_ocr("ley Reception", NAME_MATCH_MIN).0, None);
        o.excluded.remove("icy reception");
        assert_eq!(
            o.find_card_by_ocr("ley Reception", NAME_MATCH_MIN)
                .0
                .as_deref(),
            Some("Icy Reception")
        );
        // Below CONFUSION_MIN_CHARS: never rescued ('clicc' folds to
        // Elice's key, so only the length floor rejects it).
        let o = reception_oracle(&["Elice"], &[]);
        assert_eq!(fold_confusions("clicc"), fold_confusions("elice"));
        assert_eq!(o.confusion_title("clicc"), None);
        assert_eq!(o.find_card_by_ocr("clicc", NAME_MATCH_MIN).0, None);
        // Two raw titles with one normalised form collide (recorded before
        // norm_map dedupes them).
        let o = reception_oracle(&["Icy-Reception"], &[]);
        assert_eq!(o.find_card_by_ocr("ley Reception", NAME_MATCH_MIN).0, None);
        assert_eq!(fold_confusions("ley reception"), "icy rcccption");
    }

    #[test]
    fn confusion_rescue_abstains_on_title_fragments() {
        // Astra R1: a clean crop of a longer title must not be folded into a
        // different short title (recali / Recalibrate -> Recall).
        let o = Oracle::from_names(
            [
                "Recall",
                "Recalibrate",
                "Recoil",
                "Recollect",
                "Castle",
                "Bashful Beastie",
                "Rebound",
                "Arcbound Bruiser",
            ]
            .iter()
            .map(ToString::to_string)
            .collect(),
            HashSet::new(),
        );
        for read in ["recali", "recoll", "eastie", "rcbound"] {
            assert_eq!(o.find_card_by_ocr(read, NAME_MATCH_MIN).0, None, "{read}");
        }
        // The veto reads every recorded owner, not norm_map's last one: an
        // alias push that re-owns 'arcbound bruiser' to Rebound must not hide
        // Arcbound Bruiser (Astra R2/R3).
        let mut o = Oracle::from_names(
            vec!["Rebound".to_string(), "Arcbound Bruiser".to_string()],
            HashSet::new(),
        );
        o.push("arcbound bruiser".into(), "Rebound".into());
        assert_eq!(o.find_card_by_ocr("rcbound", NAME_MATCH_MIN).0, None);
        // An excluded longer name vetoes the same way.
        let o = Oracle::from_names(
            vec!["Recall".to_string()],
            ["recalibrate"].iter().map(ToString::to_string).collect(),
        );
        assert_eq!(o.find_card_by_ocr("recali", NAME_MATCH_MIN).0, None);
        // The score is the rescued title's own ratio, not the losing fuzzy one.
        let o = reception_oracle(&[], &[]);
        let (_, s) = o.find_card_by_ocr("ley Reception", NAME_MATCH_MIN);
        let (qc, tc): (Vec<char>, Vec<char>) = (
            "ley reception".chars().collect(),
            "icy reception".chars().collect(),
        );
        assert!((s - ratio(&qc, &tc) * 0.01).abs() < 1e-12);
    }
}
