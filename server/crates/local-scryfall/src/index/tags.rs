//! Oracle-tag side table: `otag:` tag hierarchy, `id:` unique-pool bitmaps
//! and the bulk language map (`la:`), all loaded after the main build.

use super::helpers::str_of;
use super::load::log_line;
use super::types::OTag;
use super::vocab::normalize_otag_value;
use super::Index;
use flate2::read::GzDecoder;
use rayon::iter::IntoParallelIterator;
use rayon::iter::ParallelIterator;
use roaring::RoaringBitmap;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

/// One raw oracle-tag row from the tags bulk (string ids, pre-resolution).
struct RawTag {
    id: String,
    slug: String,
    aliases: Vec<String>,
    children: Vec<String>,
    oracles: Vec<String>,
}

impl Index {
    /// Wave-5 item 3: load the language side-table
    /// (`{oracle_id: [lang codes...]}` gzipped JSON, from the FULL
    /// all-cards bulk — default-cards is English-slimmed) and build
    /// `oracle_lang_idx`: lang -> all printings of oracles with >=1 print
    /// in that lang. `en` is skipped: the print-level `lang_idx` built from
    /// the dump already answers lang:en (33,909 vs upstream 33,827,
    /// CLOSE). Codes kept verbatim (zhs/zht); `zh` aliases to zhs in the
    /// evaluator. ~1 MB resident (31.8k entries). Returns false when the
    /// file is absent (offline deployments keep the slimmed-dump behavior).
    pub fn load_langs(&mut self, path: &Path) -> bool {
        let Some(raw) = read_gz_json_object::<HashMap<String, Vec<String>>>(path) else {
            return false;
        };
        // lang -> oracle rows that have that language
        let mut by_lang: HashMap<Box<str>, Vec<u32>> = HashMap::new();
        for (oid, langs) in &raw {
            let Some(&row) = self.oracle_intern.get(oid.as_str()) else {
                continue; // oracle not in the searchable dump
            };
            for l in langs.iter().filter(|l| l.as_str() != "en") {
                by_lang.entry(l.clone().into()).or_default().push(row);
            }
        }
        for (lang, rows) in by_lang {
            let rowbm = RoaringBitmap::from_iter(rows);
            // in:<lang> = ever printed in that language. in_langs stores
            // ORACLE ROW ids (InVal spreads them via oracle_prints).
            self.in_langs.insert(lang.clone(), rowbm.clone());
            let bm = printings_of_rows(self, &rowbm);
            self.oracle_lang_idx.insert(lang, bm);
        }
        true
    }

    /// Load oracle-tags.jsonl.gz and build the tag hierarchy + lookup maps.
    /// Returns false when the file is missing or unreadable.
    pub fn load_tags(&mut self, path: &Path) -> bool {
        let Some(raws) = read_tag_rows(path) else {
            return false;
        };
        self.build_tag_tables(&raws);
        self.otag_ready = !self.otags.is_empty();
        self.otag_ready
    }

    /// pass 1: tag id -> index; pass 2: build tags + lookup maps (slug and
    /// aliases stored normalized).
    fn build_tag_tables(&mut self, raws: &[RawTag]) {
        let mut idx_by_id: HashMap<String, u32> = HashMap::with_capacity(raws.len());
        for (i, r) in raws.iter().enumerate() {
            idx_by_id.insert(r.id.clone(), u32::try_from(i).unwrap_or(u32::MAX));
        }
        self.otags.clear();
        self.otag_slug.clear();
        self.otag_alias.clear();
        for r in raws {
            let children: Vec<u32> = r
                .children
                .iter()
                .filter_map(|c| idx_by_id.get(c).copied())
                .collect();
            // keep only oracles present in the card pool
            let mut oracles: Vec<u32> = r
                .oracles
                .iter()
                .filter_map(|o| self.oracle_intern.get(o.as_str()).copied())
                .collect();
            oracles.sort_unstable();
            oracles.dedup();
            let slug = normalize_otag_value(&r.slug);
            let ti = u32::try_from(self.otags.len()).unwrap_or(u32::MAX);
            self.otags.push(OTag {
                slug: slug.clone().into_boxed_str(),
                children,
                oracles,
            });
            self.otag_slug.entry(slug.into_boxed_str()).or_insert(ti);
            for a in &r.aliases {
                let na = normalize_otag_value(a);
                if na.is_empty() {
                    continue;
                }
                self.otag_alias
                    .entry(na.into_boxed_str())
                    .or_default()
                    .push(ti);
            }
        }
    }

    /// Resolve an otag: value to the set of card printings tagged with it
    /// (transitively via children) that are visible in default search.
    /// Unknown values => warning + empty bitmap (never falls back to text).
    pub fn otag_bitmap(&self, value: &str, w: &mut Vec<String>) -> RoaringBitmap {
        let Some(roots) = self.otag_roots(value, w) else {
            return RoaringBitmap::new();
        };
        let rowset: HashSet<u32> = self.otag_rows(&roots).into_iter().collect();
        let vis = &self.oracle_vis;
        let co = &self.card_oracle;
        let hits: Vec<u32> = (0..self.cards.len() as u32)
            .into_par_iter()
            .filter(|&i| vis[co[i as usize] as usize] && rowset.contains(&co[i as usize]))
            .collect();
        RoaringBitmap::from_iter(hits)
    }

    /// Root tag indices for a value (slug + alias lookup). Pushes a warning
    /// and returns None for unloaded data / unknown values.
    fn otag_roots(&self, value: &str, w: &mut Vec<String>) -> Option<Vec<u32>> {
        if !self.otag_ready {
            w.push("oracle tag data not loaded (oracle-tags.jsonl.gz missing?) — otag: returns no results".into());
            return None;
        }
        let norm = normalize_otag_value(value);
        let mut roots: Vec<u32> = Vec::new();
        if let Some(&i) = self.otag_slug.get(norm.as_str()) {
            roots.push(i);
        }
        if let Some(list) = self.otag_alias.get(norm.as_str()) {
            roots.extend(list.iter().copied());
        }
        roots.sort_unstable();
        roots.dedup();
        if roots.is_empty() {
            w.push(format!(
                "unknown otag \"{value}\" — no oracle tag slug/alias \"{norm}\"; 0 results (otag: never falls back to text search)"
            ));
            return None;
        }
        Some(roots)
    }

    /// DFS over the tag hierarchy (cycle-safe), union of taggings.
    fn otag_rows(&self, roots: &[u32]) -> Vec<u32> {
        let mut seen = vec![false; self.otags.len()];
        let mut rows: Vec<u32> = Vec::new();
        let mut stack = roots.to_vec();
        while let Some(t) = stack.pop() {
            if seen[t as usize] {
                continue;
            }
            seen[t as usize] = true;
            let tag = &self.otags[t as usize];
            rows.extend_from_slice(&tag.oracles);
            stack.extend_from_slice(&tag.children);
        }
        rows.sort_unstable();
        rows.dedup();
        rows
    }

    /// `id:` — Scryfall's "card name abbreviation" operator. Proven semantics
    /// (live full-set diffs, see the `ID_EXTRA_HIDDEN_*` notes): a card matches
    /// iff its ORACLE-level `color_identity` is a subset of the value's colour
    /// letters; value "c" matches colorless identities only. Restricted to the
    /// unique-card pool (`oracle_id_vis`). Result counts must be taken over
    /// DISTINCT ORACLES to match Scryfall's `total_cards`.
    pub fn id_bitmap(&self, mask: u8) -> RoaringBitmap {
        let mut hits: Vec<u32> = Vec::with_capacity(4096);
        for (i, &row) in self.card_oracle.iter().enumerate() {
            let r = row as usize;
            if self.oracle_id_vis[r] && self.oracle_ci[r] & !mask == 0 {
                hits.push(u32::try_from(i).unwrap_or(u32::MAX));
            }
        }
        RoaringBitmap::from_iter(hits)
    }
}

/// Union of the printing bitmaps over a set of oracle rows.
fn printings_of_rows(ix: &Index, rows: &RoaringBitmap) -> RoaringBitmap {
    let mut bm = RoaringBitmap::new();
    for r in rows {
        if let Some(p) = ix.oracle_prints.get(r as usize) {
            bm |= p;
        }
    }
    bm
}

/// Open a gzipped JSON object file; None when missing or malformed.
fn read_gz_json_object<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let file = File::open(path).ok()?;
    serde_json::from_reader(BufReader::new(GzDecoder::new(file))).ok()
}

/// Stream oracle-tags.jsonl.gz into raw rows.
fn read_tag_rows(path: &Path) -> Option<Vec<RawTag>> {
    let file = File::open(path).ok()?;
    let dec = GzDecoder::new(file);
    let mut reader = BufReader::with_capacity(1 << 20, dec);
    let mut raws: Vec<RawTag> = Vec::with_capacity(5_000);
    loop {
        let mut lines: Vec<String> = Vec::with_capacity(512);
        let mut eof = false;
        for _ in 0..512 {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(_) => {
                    if !line.trim_end().is_empty() {
                        lines.push(line);
                    }
                }
                Err(e) => {
                    log_line(format_args!("tag file read error: {e}"));
                    return None;
                }
            }
        }
        for l in &lines {
            if let Some(r) = parse_tag_row(l) {
                raws.push(r);
            }
        }
        if eof {
            break;
        }
    }
    Some(raws)
}

/// Parse one tag row; None when it is not an oracle-type tagged row.
fn parse_tag_row(line: &str) -> Option<RawTag> {
    let v: Value = serde_json::from_str(line).ok()?;
    let id = str_of(&v, "id").to_string();
    if id.is_empty() || str_of(&v, "type") != "oracle" {
        return None;
    }
    Some(RawTag {
        id,
        slug: str_of(&v, "slug").to_string(),
        aliases: string_array(&v, "aliases"),
        children: string_array(&v, "child_ids"),
        oracles: v
            .get("taggings")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|g| g.get("oracle_id").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// JSON string-array field as an owned Vec (empty when absent).
fn string_array(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}
