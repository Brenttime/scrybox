//! Oracle-tag side table: `otag:` tag hierarchy, `id:` unique-pool bitmaps
//! and the bulk language map (`la:`), all loaded after the main build.

use super::helpers::str_of;
use super::text::for_each_token;
use super::types::OTag;
use super::vocab::normalize_otag_value;
use super::Index;
use flate2::read::GzDecoder;
use rayon::iter::IntoParallelRefIterator;
use rayon::iter::ParallelIterator;
use roaring::RoaringBitmap;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::time::Instant;

impl Index {
    /// Wave-5 item 3: load the language side-table
    /// ({oracle_id: [lang codes...]} gzipped JSON, from the FULL
    /// all-cards bulk — default-cards is English-slimmed) and build
    /// oracle_lang_idx: lang -> all printings of oracles with >=1 print
    /// in that lang. `en` is skipped: the print-level lang_idx built from
    /// the dump already answers lang:en (33,909 vs upstream 33,827,
    /// CLOSE). Codes kept verbatim (zhs/zht); `zh` aliases to zhs in the
    /// evaluator. ~1 MB resident (31.8k entries). Returns false when the
    /// file is absent (offline deployments keep the slimmed-dump behavior).
    pub fn load_langs(&mut self, path: &Path) -> bool {
        let file = match File::open(path) {
            Ok(f) => f,
            Err(_) => return false,
        };
        let raw: HashMap<String, Vec<String>> =
            match serde_json::from_reader(BufReader::new(GzDecoder::new(file))) {
                Ok(r) => r,
                Err(_) => return false,
            };
        // lang -> oracle rows that have that language
        let mut by_lang: HashMap<Box<str>, Vec<u32>> = HashMap::new();
        for (oid, langs) in &raw {
            let row = match self.oracle_intern.get(oid.as_str()) {
                Some(&r) => r,
                None => continue, // oracle not in the searchable dump
            };
            for l in langs {
                if l == "en" {
                    continue;
                }
                by_lang.entry(l.clone().into()).or_default().push(row);
            }
        }
        for (lang, rows) in by_lang {
            let mut rowbm = RoaringBitmap::new();
            for r in rows {
                rowbm.insert(r);
            }
            // in:<lang> = ever printed in that language. in_langs stores
            // ORACLE ROW ids (InVal spreads them via oracle_prints).
            self.in_langs.insert(lang.clone(), rowbm.clone());
            let mut bm = RoaringBitmap::new();
            for r in rowbm.iter() {
                if let Some(p) = self.oracle_prints.get(r as usize) {
                    bm |= p;
                }
            }
            self.oracle_lang_idx.insert(lang, bm);
        }
        true
    }

    pub fn load_tags(&mut self, path: &Path) -> bool {
        let file = match File::open(path) {
            Ok(f) => f,
            Err(_) => return false,
        };
        let dec = GzDecoder::new(file);
        let mut reader = BufReader::with_capacity(1 << 20, dec);
        struct RawT {
            id: String,
            slug: String,
            aliases: Vec<String>,
            children: Vec<String>,
            oracles: Vec<String>,
        }
        let mut raws: Vec<RawT> = Vec::with_capacity(5_000);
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
                        let t = line.trim_end();
                        if !t.is_empty() {
                            lines.push(line);
                        }
                    }
                    Err(e) => {
                        eprintln!("tag file read error: {e}");
                        return false;
                    }
                }
            }
            for l in &lines {
                let v: Value = match serde_json::from_str(l) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                let id = str_of(&v, "id").to_string();
                if id.is_empty() || str_of(&v, "type") != "oracle" {
                    continue;
                }
                let mut aliases = Vec::new();
                if let Some(a) = v.get("aliases").and_then(|x| x.as_array()) {
                    aliases = a
                        .iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect();
                }
                let mut children = Vec::new();
                if let Some(a) = v.get("child_ids").and_then(|x| x.as_array()) {
                    children = a
                        .iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect();
                }
                let mut oracles = Vec::new();
                if let Some(a) = v.get("taggings").and_then(|x| x.as_array()) {
                    for g in a {
                        if let Some(o) = g.get("oracle_id").and_then(|x| x.as_str()) {
                            oracles.push(o.to_string());
                        }
                    }
                }
                raws.push(RawT {
                    id,
                    slug: str_of(&v, "slug").to_string(),
                    aliases,
                    children,
                    oracles,
                });
            }
            if eof {
                break;
            }
        }

        // pass 1: tag id -> index
        let mut idx_by_id: HashMap<String, u32> = HashMap::with_capacity(raws.len());
        for (i, r) in raws.iter().enumerate() {
            idx_by_id.insert(r.id.clone(), i as u32);
        }
        // pass 2: build tags + lookup maps (slug/alias stored normalized)
        self.otags.clear();
        self.otag_slug.clear();
        self.otag_alias.clear();
        for r in &raws {
            let mut children: Vec<u32> = Vec::with_capacity(r.children.len());
            for c in &r.children {
                if let Some(&i) = idx_by_id.get(c) {
                    children.push(i);
                }
            }
            let mut oracles: Vec<u32> = Vec::with_capacity(r.oracles.len());
            for o in &r.oracles {
                // keep only oracles present in the card pool
                if let Some(&row) = self.oracle_intern.get(o.as_str()) {
                    oracles.push(row);
                }
            }
            oracles.sort_unstable();
            oracles.dedup();
            let slug = normalize_otag_value(&r.slug);
            let ti = self.otags.len() as u32;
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
        self.otag_ready = !self.otags.is_empty();
        self.otag_ready
    }
    /// Resolve an otag: value to the set of card printings tagged with it
    /// (transitively via children) that are visible in default search.
    /// Unknown values => warning + empty bitmap (never falls back to text).
    pub fn otag_bitmap(&self, value: &str, w: &mut Vec<String>) -> RoaringBitmap {
        if !self.otag_ready {
            w.push("oracle tag data not loaded (oracle-tags.jsonl.gz missing?) — otag: returns no results".into());
            return RoaringBitmap::new();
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
            return RoaringBitmap::new();
        }
        // DFS over tag hierarchy (cycle-safe), union of taggings
        let mut seen = vec![false; self.otags.len()];
        let mut rows: Vec<u32> = Vec::new();
        let mut stack = roots;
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
        let rowset: std::collections::HashSet<u32> = rows.into_iter().collect();
        let vis = &self.oracle_vis;
        let co = &self.card_oracle;
        let hits: Vec<u32> = (0..self.cards.len() as u32)
            .into_par_iter()
            .filter(|&i| vis[co[i as usize] as usize] && rowset.contains(&co[i as usize]))
            .collect();
        RoaringBitmap::from_iter(hits)
    }

    /// `id:` — Scryfall's "card name abbreviation" operator. Proven semantics
    /// (live full-set diffs, see the ID_EXTRA_HIDDEN_* notes): a card matches
    /// iff its ORACLE-level color_identity is a subset of the value's colour
    /// letters; value "c" matches colorless identities only. Restricted to the
    /// unique-card pool (oracle_id_vis). Result counts must be taken over
    /// DISTINCT ORACLES to match Scryfall's total_cards.
    pub fn id_bitmap(&self, mask: u8) -> RoaringBitmap {
        let mut hits: Vec<u32> = Vec::with_capacity(4096);
        for (i, &row) in self.card_oracle.iter().enumerate() {
            let r = row as usize;
            if self.oracle_id_vis[r] && self.oracle_ci[r] & !mask == 0 {
                hits.push(i as u32);
            }
        }
        RoaringBitmap::from_iter(hits)
    }
}
