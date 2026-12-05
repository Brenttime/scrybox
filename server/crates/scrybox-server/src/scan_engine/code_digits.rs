//! Set-code digits are not collector numbers (#230): the server port of the
//! client's #179 B1 answer filter (`shared/clientScan/text.mjs`
//! `setCodeSpans` / `scopeDigitCodes` / `overlapCodes` / `blankCodes`,
//! `pipeline.mjs` `proofCodes` / `codeDigitFilter` / `retroProvable`).
//!
//! A footer read such as `M21·EN` spells a set code; the plain parser reads
//! it as #21 and, with the code itself, proves M21 #21 for any title printed
//! there. The footer cascade keeps the plain parse wherever it VETOES
//! (`strong_conflict`, held retro numbers); only its ANSWER is checked here:
//! a group is kept only if the same group is proved with every number token
//! inside a set-code span left out. Otherwise the caller stops unresolved,
//! so identical reads give main's answer or nothing, never another printing.
//!
//! Positions are char indices into the LOWERCASED read; the text itself is
//! never rewritten for the span test, so tokens keep their boundaries.

use super::printings::{
    finditer_not_after, is_digit, normalize_collector, padded_readings, retro_line_number,
    retro_line_number_at, Pid, Printings, NUM_COMPACT, NUM_SLASH, PADDED, RUN5,
};
use std::collections::HashSet;

/// `[start, end)` in chars of the lowercased read.
type Span = (usize, usize);

fn alnum(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit()
}

fn overlaps(spans: &[Span], s: usize, e: usize) -> bool {
    spans.iter().any(|&(a, b)| s < b && e > a)
}

/// `raw` lowercased, with the whitespace that JavaScript `\s` and Rust
/// regex `\s` disagree on mapped to the client's reading (U+FEFF is a
/// space, U+0085 is not). Char positions are unchanged.
fn js_lower(raw: &str) -> String {
    raw.to_lowercase()
        .chars()
        .map(|c| match c {
            '\u{feff}' => ' ',
            '\u{85}' => '\u{1}',
            c => c,
        })
        .collect()
}

/// Char index of byte offset `b` in `s`.
fn ci(s: &str, b: usize) -> usize {
    s[..b].chars().count()
}

fn text_of(cs: &[char]) -> String {
    cs.iter().collect()
}

/// A whole run that IS one of `codes`, with at most a 2-letter tail
/// (`m21`, `m21en`, a clipped `m21e`).
fn is_set_code_run(codes: &[String], run: &str) -> bool {
    codes.iter().any(|c| {
        run.strip_prefix(c.as_str())
            .is_some_and(|t| t.len() <= 2 && t.chars().all(|x| x.is_ascii_lowercase()))
    })
}

/// The `[a-z0-9]` characters of `low` and their positions.
fn compact_of(low: &[char]) -> (Vec<char>, Vec<usize>) {
    let at: Vec<usize> = (0..low.len()).filter(|&i| alnum(low[i])).collect();
    (at.iter().map(|&i| low[i]).collect(), at)
}

/// Every (overlapping) start of `code` in `compact`.
fn occurrences(compact: &[char], code: &str) -> Vec<usize> {
    let c: Vec<char> = code.chars().collect();
    if c.is_empty() || c.len() > compact.len() {
        return vec![];
    }
    (0..=compact.len() - c.len())
        .filter(|&p| compact[p..p + c.len()] == c[..])
        .collect()
}

/// Bounds of the alphanumeric run around position `i` (`[start, end)`).
fn run_start(low: &[char], mut i: usize) -> usize {
    while i > 0 && alnum(low[i - 1]) {
        i -= 1;
    }
    i
}

fn run_end(low: &[char], mut j: usize) -> usize {
    while j < low.len() && alnum(low[j]) {
        j += 1;
    }
    j
}

/// Same physical group, ignoring order.
fn same_group(a: Option<&[Pid]>, b: &[Pid]) -> bool {
    a.is_some_and(|a| a.len() == b.len() && a.iter().all(|x| b.contains(x)))
}

/// The digit-bearing set codes as the answer filter sees them for one title
/// (`scopeDigitCodes`): `full` decides whole code fields on any card; codes
/// found INSIDE other tokens count only if the title is printed under them.
pub struct CodeScope<'a> {
    p: &'a Printings,
    /// Reprint-sheet original codes the index does not hold as sets
    /// (plst `ME4-102`); the client adds them to its footer lookup.
    sheet: &'a [String],
    full: Vec<String>,
    scoped: Vec<String>,
}

/// `text.mjs` `sheetOnly`: plst numbers `<CODE>-<n>` whose code is not a set.
fn sheet_only_codes(p: &Printings) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for pr in p.list.iter().filter(|pr| pr.set.as_deref() == Some("plst")) {
        let Some((code, rest)) = pr.num.as_deref().and_then(|n| n.split_once('-')) else {
            continue;
        };
        let code = code.to_lowercase();
        let first_letter = code.chars().next().is_some_and(|c| c.is_ascii_lowercase());
        let shaped = (2..=6).contains(&code.len()) && code.chars().all(alnum) && first_letter;
        let numbered = rest.chars().next().is_some_and(|c| c.is_ascii_digit());
        if shaped && numbered && !p.set_lookup.contains(&code) && !out.contains(&code) {
            out.push(code);
        }
    }
    out
}

impl<'a> CodeScope<'a> {
    pub fn new(p: &'a Printings, t: &str) -> Self {
        let sheet = p.sheet_only.get_or_init(|| sheet_only_codes(p)).as_slice();
        let full: Vec<String> = p
            .set_codes
            .iter()
            .chain(sheet)
            .filter(|c| {
                c.chars().any(|x| x.is_ascii_digit()) && c.chars().any(|x| x.is_ascii_lowercase())
            })
            .cloned()
            .collect();
        let mut own: HashSet<String> = HashSet::new();
        for &id in p.by_title.get(t).map_or(&[][..], Vec::as_slice) {
            let pr = &p.list[id as usize];
            own.extend(pr.set.as_deref().map(str::to_lowercase));
            own.extend(pr.phys.as_ref().map(|(s, _)| s.to_lowercase()));
            // The original code of a reprint-sheet number (plst `C17-53`).
            if let Some((orig, _)) = pr.num.as_deref().and_then(|n| n.split_once('-')) {
                if !orig.is_empty() && orig.chars().all(|c| c.is_ascii_alphanumeric()) {
                    own.insert(orig.to_lowercase());
                }
            }
        }
        let scoped = full.iter().filter(|c| own.contains(*c)).cloned().collect();
        CodeScope {
            p,
            sheet,
            full,
            scoped,
        }
    }

    /// A code of the client's footer lookup (sets plus sheet-only codes).
    fn known(&self, s: &str) -> bool {
        self.p.set_lookup.contains(s) || self.sheet.iter().any(|c| c == s)
    }

    /// `setCodeSpans(ix, raw)` on the lowercased read.
    fn spans(&self, low: &[char]) -> Vec<Span> {
        let mut spans = vec![];
        let mut i = 0;
        while i < low.len() {
            if !alnum(low[i]) {
                i += 1;
                continue;
            }
            let j = run_end(low, i);
            if is_set_code_run(&self.full, &text_of(&low[i..j])) {
                spans.push((i, j));
            }
            i = j;
        }
        if self.scoped.is_empty() {
            return spans;
        }
        let (compact, at) = compact_of(low);
        for code in &self.scoped {
            for p in occurrences(&compact, code) {
                spans.extend(self.occurrence_span(low, (&compact, &at), p, code));
            }
        }
        spans.extend(self.leading_code_span(&compact, &at));
        spans
    }

    /// One separator-free occurrence of `code` at compact position `p`, kept
    /// unless it crosses a set-code or number boundary (`2xm 21`, `cm21`,
    /// `rna 250`, `c 1 3ed`, `044 bbd`).
    fn occurrence_span(
        &self,
        low: &[char],
        (compact, at): (&[char], &[usize]),
        p: usize,
        code: &str,
    ) -> Option<Span> {
        let len = code.chars().count();
        let (start, end) = (at[p], at[p + len - 1] + 1);
        if self.splits_field(low, (compact, at), p, len) {
            return None;
        }
        // The code starts inside a token that is itself a set code.
        let host = run_start(low, start)..run_end(low, start);
        if host.start < start && self.known(&text_of(&low[host])) {
            return None;
        }
        // Number digits running into a set code after it ('c 1 3ed').
        let tail = run_start(low, end - 1)..run_end(low, end);
        let digits_before = low[tail.start..end].iter().all(char::is_ascii_digit);
        if tail.end > end && digits_before && self.known(&text_of(&low[tail])) {
            return None;
        }
        let ends_digit = code.chars().next_back().is_some_and(|c| c.is_ascii_digit());
        if ends_digit && low.get(end).is_some_and(char::is_ascii_digit) {
            return None;
        }
        Some((start, end))
    }

    /// A code starting inside a number that jumps a separator into a word
    /// that is itself a set code is two fields (`044 bbd` is not `4bb`).
    fn splits_field(
        &self,
        low: &[char],
        (compact, at): (&[char], &[usize]),
        p: usize,
        len: usize,
    ) -> bool {
        (p..p + len - 1).any(|q| {
            let glued = at[q + 1] == at[q] + 1;
            let after_digit = at[q] > 0 && low[at[q] - 1].is_ascii_digit();
            if !compact[q].is_ascii_digit()
                || !compact[q + 1].is_ascii_lowercase()
                || glued
                || !after_digit
            {
                return false;
            }
            let word: String = low[at[q + 1]..]
                .iter()
                .copied()
                .take_while(char::is_ascii_lowercase)
                .collect();
            self.known(&word)
                || is_set_code_run(&self.scoped, &word)
                || (self.p.set_lookup.iter().chain(self.sheet))
                    .any(|k| k.len() > 1 && word.starts_with(k.as_str()))
        })
    }

    /// `footerCodeAt`: the code the client's footer reader takes from the
    /// first 3 compact positions, sheet-only codes ranked after every set,
    /// with its compact position and length.
    fn leading_code(&self, compact: &[char]) -> Option<(String, usize, usize)> {
        let p = self.p;
        let rank = |c: &str| {
            p.set_rank.get(c).copied().or_else(|| {
                let i = self.sheet.iter().position(|x| x == c)?;
                Some(p.set_codes.len() + i)
            })
        };
        let mut lens: Vec<usize> = p.set_lengths.clone();
        lens.extend(self.sheet.iter().map(String::len));
        lens.sort_unstable_by(|a, b| b.cmp(a));
        lens.dedup();
        (0..compact.len().min(3))
            .flat_map(|pos| lens.iter().map(move |&l| (pos, l)))
            .filter(|&(pos, l)| pos + l <= compact.len())
            .filter_map(|(pos, l)| {
                let code = text_of(&compact[pos..pos + l]);
                Some((rank(&code)?, code, pos, l))
            })
            .min_by_key(|(r, _, _, _)| *r)
            .map(|(_, code, pos, l)| (code, pos, l))
    }

    /// The span `leading_code` reads, when it is one of the title's
    /// digit-bearing codes (`M 21 EN` -> m21, `ME40/165` -> me4).
    fn leading_code_span(&self, compact: &[char], at: &[usize]) -> Option<Span> {
        let (code, pos, l) = self.leading_code(compact)?;
        self.scoped
            .contains(&code)
            .then(|| (at[pos], at[pos + l - 1] + 1))
    }

    /// `footerNumbers(raws, ix)`: number tokens whose digits lie in a
    /// set-code span are skipped; a token whose only overlap is its letter
    /// suffix (`44m21`: `44m`) keeps its digits.
    pub fn footer_numbers(&self, raws: &[String]) -> Vec<String> {
        let mut out: Vec<String> = vec![];
        let mut push = |n: String| {
            if !n.is_empty() && !out.contains(&n) {
                out.push(n);
            }
        };
        for raw in raws {
            let lows = js_lower(raw);
            let spans = self.spans(&lows.chars().collect::<Vec<_>>());
            for m in RUN5.find_iter(&lows) {
                if !overlaps(&spans, ci(&lows, m.start()), ci(&lows, m.end())) {
                    let cs: Vec<char> = m.as_str().chars().collect();
                    push(normalize_collector(&text_of(&cs[cs.len() - 4..])));
                }
            }
            for token in Self::tokens(&lows, &spans) {
                let digits: String = token.chars().filter(char::is_ascii_digit).collect();
                push(normalize_collector(&token));
                push(normalize_collector(&digits));
            }
        }
        out
    }

    fn tokens(lows: &str, spans: &[Span]) -> Vec<String> {
        let all = finditer_not_after(&NUM_SLASH, lows, &is_digit);
        if all.is_empty() {
            let compact: String = lows.chars().filter(|&c| alnum(c)).collect();
            return NUM_COMPACT
                .captures_iter(&compact)
                .map(|c| c[1].to_string())
                .collect();
        }
        all.iter()
            .filter_map(|c| c.get(1))
            .filter_map(|g| {
                let tok = g.as_str();
                let d = tok
                    .strip_suffix(|c: char| c.is_ascii_lowercase())
                    .unwrap_or(tok);
                let (s0, e0) = (ci(lows, g.start()), ci(lows, g.end()));
                if overlaps(spans, s0, s0 + d.chars().count()) {
                    None
                } else if overlaps(spans, s0, e0) {
                    Some(d.to_string())
                } else {
                    Some(tok.to_string())
                }
            })
            .collect()
    }

    /// `footerNumbersPadded(raws, ix)`.
    pub fn footer_numbers_padded(&self, raws: &[String]) -> Vec<String> {
        let mut out = self.footer_numbers(raws);
        for raw in raws {
            let lows = js_lower(raw);
            let spans = self.spans(&lows.chars().collect::<Vec<_>>());
            let readings = PADDED
                .captures_iter(&lows)
                .filter_map(|c| c.get(1))
                .filter(|g| !overlaps(&spans, ci(&lows, g.start()), ci(&lows, g.end())))
                .flat_map(|g| padded_readings(g.as_str()));
            for n in readings {
                if n != "0" && !out.contains(&n) {
                    out.push(n);
                }
            }
        }
        out
    }

    /// `overlapCodes`: title digit codes that, separators removed, cover a
    /// digit of a BARE token whose value is in `want` (`044 cm2 1 en` spells
    /// m21, so its `1` is no proof of #1). An occurrence that also covers an
    /// `N/T` numerator reads into a real printed number and is not counted.
    fn overlap_codes(&self, low: &[char], want: &HashSet<String>) -> Vec<String> {
        let (mut hot, mut nt) = (HashSet::new(), HashSet::new());
        let mut i = 0;
        while i < low.len() {
            if !low[i].is_ascii_digit() {
                i += 1;
                continue;
            }
            let mut j = i;
            while j < low.len() && low[j].is_ascii_digit() {
                j += 1;
            }
            let run = text_of(&low[i..j]);
            let slash = j - i <= 4 && followed_by_total(low, j);
            let key = if j - i <= 4 {
                run.clone()
            } else {
                run[run.len() - 4..].to_string()
            };
            if !slash && want.contains(&normalize_collector(&key)) {
                hot.extend(i..j);
            }
            if slash {
                nt.extend(i..j);
            }
            i = j;
        }
        if hot.is_empty() {
            return vec![];
        }
        let (compact, at) = compact_of(low);
        let mut out = vec![];
        for code in &self.scoped {
            for p in occurrences(&compact, code) {
                let cover = &at[p..p + code.chars().count()];
                if cover.iter().any(|q| nt.contains(q)) {
                    continue;
                }
                if cover.iter().any(|q| hot.contains(q)) {
                    out.push(code.clone());
                    break;
                }
            }
        }
        out
    }

    /// `proofCodes`: the title's digit codes whose digits are no proof of
    /// `group` on `raws` (codes the reads name, the group's own sets, and
    /// codes overlapping a bare token of the group's own number).
    fn proof_codes(&self, raws: &[String], group: &[Pid]) -> Vec<String> {
        let p = self.p;
        let mut want: HashSet<String> = HashSet::new();
        let mut codes: Vec<String> = p.footer_codes(raws);
        for &id in group {
            let pr = &p.list[id as usize];
            want.extend(pr.phys.as_ref().map(|(_, n)| normalize_collector(n)));
            want.extend(pr.num.as_deref().map(normalize_collector));
            codes.extend(pr.phys.as_ref().map(|(s, _)| s.clone()));
            codes.extend(pr.set.clone());
        }
        for raw in raws {
            let low: Vec<char> = raw.to_lowercase().chars().collect();
            let (compact, _) = compact_of(&low);
            codes.extend(self.leading_code(&compact).map(|(c, _, _)| c));
            codes.extend(self.overlap_codes(&low, &want));
        }
        let mut out: Vec<String> = vec![];
        for c in codes {
            if self.scoped.contains(&c) && !out.contains(&c) {
                out.push(c);
            }
        }
        out
    }

    /// `retroProvable`: the copyright-line token the parser selected lies
    /// outside every set-code span of the line (`2020 wizards m21`).
    fn retro_provable(&self, text: &str) -> bool {
        let Some((_, r)) = retro_line_number_at(text) else {
            return false;
        };
        let lo = |b: usize| text[..b].to_lowercase().chars().count();
        let low: Vec<char> = text.to_lowercase().chars().collect();
        !overlaps(&self.spans(&low), lo(r.start), lo(r.end))
    }
}

/// `\s*/\s*\d` right after position `j`.
fn followed_by_total(low: &[char], mut j: usize) -> bool {
    while j < low.len() && js_space(low[j]) {
        j += 1;
    }
    if low.get(j) != Some(&'/') {
        return false;
    }
    j += 1;
    while j < low.len() && js_space(low[j]) {
        j += 1;
    }
    low.get(j).is_some_and(char::is_ascii_digit)
}

/// `blankCodes`: `raw` lowercased with every occurrence of each of `codes`
/// blanked (separators ignored), plus a `/T` total right after one, read
/// from the unblanked text.
fn blank_codes(raw: &str, codes: &[String]) -> String {
    let src: Vec<char> = raw.to_lowercase().chars().collect();
    let mut a = src.clone();
    let (compact, at) = compact_of(&src);
    for code in codes {
        for p in occurrences(&compact, code) {
            let last = at[p + code.chars().count() - 1];
            for &q in &at[p..p + code.chars().count()] {
                a[q] = ' ';
            }
            if let Some(end) = total_tail(&src, last + 1) {
                a[last + 1..end].fill(' ');
            }
        }
    }
    text_of(&a)
}

/// JavaScript `\s` (the client's patterns): Unicode `White_Space` without
/// `U+0085`, plus `U+FEFF`.
fn js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}

/// End of `^\s*/\s*\d{1,4}` at `k`, if present.
fn total_tail(a: &[char], mut k: usize) -> Option<usize> {
    while k < a.len() && js_space(a[k]) {
        k += 1;
    }
    if a.get(k) != Some(&'/') {
        return None;
    }
    k += 1;
    while k < a.len() && js_space(a[k]) {
        k += 1;
    }
    let s = k;
    while k < a.len() && k - s < 4 && a[k].is_ascii_digit() {
        k += 1;
    }
    (k > s).then_some(k)
}

impl Printings {
    /// `codeDigitFilter`, footer kind: `group` (resolved from `raws` by the
    /// plain parse) stands only if the same group is proved with set-code
    /// digits left out.
    pub fn footer_proved_without_code_digits(
        &self,
        t: &str,
        raws: &[String],
        group: &[Pid],
    ) -> bool {
        let sc = CodeScope::new(self, t);
        let codes = sc.proof_codes(raws, group);
        let blanked: Vec<String> = raws.iter().map(|r| blank_codes(r, &codes)).collect();
        let g = self.resolve_footer_group(
            t,
            &self.footer_codes(raws),
            &sc.footer_numbers_padded(&blanked),
        );
        same_group(g.as_deref(), group)
    }

    /// `codeDigitFilter`, retro kind: copyright-line numbers prove `group`
    /// only if they parse the same with the code spans hidden. `lines` are
    /// the retro reads that yielded a number.
    pub fn retro_proved_without_code_digits(
        &self,
        t: &str,
        lines: &[String],
        group: &[Pid],
    ) -> bool {
        let sc = CodeScope::new(self, t);
        let codes = sc.proof_codes(lines, group);
        let mut numbers: Vec<String> = vec![];
        for line in lines {
            let b = blank_codes(line, &codes);
            let orig = retro_line_number(line).map(|n| normalize_collector(&n));
            let now = retro_line_number(&b).map(|n| normalize_collector(&n));
            let same = now.filter(|n| Some(n) == orig.as_ref() && sc.retro_provable(&b));
            let Some(n) = same else { continue };
            if !numbers.contains(&n) {
                numbers.push(n);
            }
        }
        if numbers.is_empty() {
            return false;
        }
        same_group(
            self.resolve_footer_group(t, &[], &numbers).as_deref(),
            group,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan_engine::printings::{footer_numbers, footer_numbers_padded};
    use crate::scan_ocr::names::Oracle;

    fn v(xs: &[&str]) -> Vec<String> {
        xs.iter().map(ToString::to_string).collect()
    }

    /// The client's #179 fixture (`scanCollector179.test.js` `ix()`).
    fn index(idx: &str, meta_codes: &[&str]) -> (tempfile::TempDir, Printings) {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("oracle_titles.json"),
            r#"["Shock","Grief","Fury"]"#,
        )
        .unwrap();
        std::fs::write(d.path().join("printing_index.json"), idx).unwrap();
        let meta = serde_json::json!({ "set_codes": meta_codes });
        std::fs::write(d.path().join("printing_index.meta.json"), meta.to_string()).unwrap();
        let mut oracle = Oracle::load(d.path()).unwrap();
        let p = Printings::load(d.path(), &mut oracle).unwrap();
        (d, p)
    }

    fn shock() -> (tempfile::TempDir, Printings) {
        index(
            r#"{"m21:21":{"id":"m21-21","name":"Shock","set":"m21","num":"21"},
                "sta:44":{"id":"sta-44","name":"Shock","set":"sta","num":"44"},
                "2x2:2":{"id":"2x2-2","name":"Shock","set":"2x2","num":"2"},
                "mh2:87":{"id":"grief","name":"Grief","set":"mh2","num":"87"},
                "mh2:126":{"id":"fury","name":"Fury","set":"mh2","num":"126"},
                "m21:274":{"id":"m21-274","name":"Shock","set":"m21","num":"274"}}"#,
            &["m21", "2x2", "sta", "mh2"],
        )
    }

    fn id_of(p: &Printings, g: &[Pid]) -> Vec<String> {
        g.iter()
            .filter_map(|&i| p.list[i as usize].id.clone())
            .collect()
    }

    /// Plain parse + the answer filter, like `pipeline.mjs` `footerGroup`.
    fn proved(p: &Printings, raws: &[String]) -> Option<Vec<String>> {
        let g =
            p.resolve_footer_group("shock", &p.footer_codes(raws), &footer_numbers_padded(raws))?;
        p.footer_proved_without_code_digits("shock", raws, &g)
            .then(|| id_of(p, &g))
    }

    #[test]
    fn digits_inside_a_set_code_are_never_collector_numbers() {
        let (_d, p) = shock();
        let sc = CodeScope::new(&p, "shock");
        let none: Vec<String> = vec![];
        assert!(
            footer_numbers(&v(&["M21·EN"])).contains(&"21".into()),
            "premise"
        );
        for raw in [
            "M21·EN",
            "M21 EN",
            "M21EN",
            "2X2 • EN",
            "M 21 EN",
            "M21E",
            "M21/274",
        ] {
            assert_eq!(sc.footer_numbers(&v(&[raw])), none, "{raw}");
        }
        assert_eq!(sc.footer_numbers_padded(&v(&["M21·EN"])), none);
        assert_eq!(sc.footer_numbers_padded(&v(&["C M21 OOSI"])), none);
        assert_eq!(sc.footer_numbers(&v(&["0021 M", "M21·EN"])), v(&["21"]));
        assert_eq!(sc.footer_numbers(&v(&["044/281 C", "M21·EN"])), v(&["44"]));
        // Not a set code: left alone.
        assert_eq!(
            sc.footer_numbers(&v(&["R0264"])),
            footer_numbers(&v(&["R0264"]))
        );
        assert_eq!(
            p.footer_codes(&v(&["M21·EN"])),
            v(&["m21"]),
            "the code itself is still read"
        );
    }

    #[test]
    fn set_code_digits_never_prove_a_footer_group_but_real_numbers_do() {
        let (_d, p) = shock();
        let raws = v(&["M21·EN", "M21·EN"]);
        // Old parse: code m21 + "number" 21 = M21 #21.
        let g = p.resolve_footer_group(
            "shock",
            &p.footer_codes(&raws),
            &footer_numbers_padded(&raws),
        );
        assert_eq!(g.map(|g| id_of(&p, &g)), Some(v(&["m21-21"])), "premise");
        assert_eq!(proved(&p, &raws), None);
        assert_eq!(proved(&p, &v(&["M 21 EN"])), None);
        assert_eq!(proved(&p, &v(&["M21E"])), None);
        assert_eq!(
            proved(&p, &v(&["M21/274"])),
            None,
            "the total after a code is not #274"
        );
        assert_eq!(
            proved(&p, &v(&["STA·EN", "044/281 C"])),
            Some(v(&["sta-44"]))
        );
        // The code's digits still veto: the old parse was ambiguous here.
        assert_eq!(proved(&p, &v(&["M21·EN", "274/274 R"])), None);
    }

    #[test]
    fn retro_number_inside_a_set_code_is_no_proof() {
        let (_d, p) = index(
            r#"{"m21:21":{"id":"21","name":"Shock","set":"m21","num":"21"},
                "m21:217":{"id":"217","name":"Shock","set":"m21","num":"217"},
                "m21:300":{"id":"max","name":"Shock","set":"m21","num":"300"},
                "sta:44":{"id":"44","name":"Shock","set":"sta","num":"44"}}"#,
            &["m21", "sta"],
        );
        let sc = CodeScope::new(&p, "shock");
        assert!(!sc.retro_provable("2020 wizards m21"));
        assert!(sc.retro_provable("  Wizards of the Coast 274"));
        for line in ["m21/274", "2020 Wizards M21", "wizards m21/21"] {
            let n = retro_line_number(line).expect("premise: main reads a number");
            let g = p
                .resolve_footer_group("shock", &[], &[normalize_collector(&n)])
                .expect("premise: main proves a printing from it");
            assert!(
                !p.retro_proved_without_code_digits("shock", &v(&[line]), &g),
                "{line}"
            );
        }
        let g = p.resolve_footer_group("shock", &[], &v(&["44"])).unwrap();
        assert!(p.retro_proved_without_code_digits("shock", &v(&["Wizards of the Coast 44"]), &g));
    }

    #[test]
    fn digit_codes_inside_tokens_are_scoped_to_the_title() {
        // 'c19 en' is a code field for every title; a code glued inside another
        // token counts only for titles printed under it.
        let (_d, p) = index(
            r#"{"ulg:19":{"id":"u19","name":"Shock","set":"ulg","num":"19"},
                "sta:44":{"id":"s44","name":"Shock","set":"sta","num":"44"},
                "c19:1":{"id":"c1","name":"Grief","set":"c19","num":"1"}}"#,
            &["c19", "ulg", "sta"],
        );
        let sc = CodeScope::new(&p, "shock");
        assert!(
            sc.footer_numbers(&v(&["c19 en"])).is_empty(),
            "a standalone code field"
        );
        assert_eq!(
            sc.footer_numbers(&v(&["0c19"])),
            footer_numbers(&v(&["0c19"]))
        );
    }

    #[test]
    fn blanking_reads_the_total_from_the_original_text() {
        // Review R1: blanking 2x2 first must not expose '44' as m21's total.
        assert_eq!(blank_codes("m21/2x2 44", &v(&["2x2", "m21"])).trim(), "44");
        // JS \s includes U+FEFF: the total after a code is blanked too.
        assert!(
            blank_codes("m21/\u{feff}274", &v(&["m21"]))
                .trim()
                .is_empty(),
            "the total after a code is blanked"
        );
    }

    #[test]
    fn sheet_only_codes_are_code_fields() {
        // plst 'ME4-102' names a set the index does not hold; 'ME4·EN' is
        // still that code (the client adds it to its footer lookup).
        let (_d, p) = index(
            r#"{"plst:ME4-102":{"id":"l","name":"Grief","set":"plst","num":"ME4-102"},
                "sta:4":{"id":"s4","name":"Shock","set":"sta","num":"4"},
                "sta:44":{"id":"s44","name":"Shock","set":"sta","num":"44"}}"#,
            &["plst", "sta"],
        );
        let sc = CodeScope::new(&p, "shock");
        assert!(
            footer_numbers(&v(&["ME4·EN"])).contains(&"4".into()),
            "premise"
        );
        assert!(
            sc.footer_numbers(&v(&["ME4·EN"])).is_empty(),
            "ME4 is a code field"
        );
    }

    #[test]
    fn a_leading_sheet_only_code_is_no_number() {
        // Review R2: False Summoning plst 'ME4-49' + P02 #40. 'ME40/165' is
        // the code me4 glued to a misread; with 'P02·EN' main proved P02 #40.
        let (_d, p) = index(
            r#"{"plst:ME4-49":{"id":"l49","name":"Grief","set":"plst","num":"ME4-49"},
                "p02:40":{"id":"p40","name":"Grief","set":"p02","num":"40"}}"#,
            &["plst", "p02"],
        );
        let raws = v(&["ME40/165", "P02·EN"]);
        let g = p
            .resolve_footer_group(
                "grief",
                &p.footer_codes(&raws),
                &footer_numbers_padded(&raws),
            )
            .expect("premise: main proves P02 #40");
        assert!(
            !p.footer_proved_without_code_digits("grief", &raws, &g),
            "me4's digit is no proof"
        );
    }

    #[test]
    fn a_js_space_after_the_slash_keeps_the_total_a_total() {
        // Review R2: no M21 printing; 'M21/<U+FEFF>274' must not prove #274.
        let (_d, p) = index(
            r#"{"sta:274":{"id":"s274","name":"Shock","set":"sta","num":"274"},
                "sta:44":{"id":"s44","name":"Shock","set":"sta","num":"44"}}"#,
            &["m21", "sta"],
        );
        let raws = v(&["M21/\u{feff}274"]);
        let g = p
            .resolve_footer_group(
                "shock",
                &p.footer_codes(&raws),
                &footer_numbers_padded(&raws),
            )
            .expect("premise: main proves STA #274");
        assert!(
            !p.footer_proved_without_code_digits("shock", &raws, &g),
            "a set total is no number"
        );
    }
}
