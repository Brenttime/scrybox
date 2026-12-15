//! Streaming bulk build: gz JSONL -> chunked parallel parse -> interned,
//! indexed [`Index`] (single-threaded apply phase, rayon for the parse).
//!
//! [`Index::try_load`] is the orchestrator; each phase (intern+append, oracle
//! table, oracle aggregates, token indexes, prefix/fuzzy pools, membership
//! bitmaps, sort orders, set rows) is an extracted function so the build
//! reads as a table of contents.

use super::flags::{
    BORDER_NAMES, F2_HIDDEN, F2_TOKEN, FFX_LIST, FORMATS, FRAME_NAMES, F_GAMECHANGER, F_PREVIEW,
    G_ARENA, G_MTGO, G_PAPER, L_BANNED, L_LEGAL, L_RESTRICTED, NEW_ART, NEW_ARTIST, NEW_FLAVOR, NEW_FRAME,
    NEW_LANGUAGE, NEW_PREVIEW, NEW_RARITY, NFORMATS, STAMP_NAMES, ST_NONE,
};
use super::helpers::{fmt_f32, push_json_str, str_of_rarity, STAR};
use super::parse::{parse_line, RawC};
use super::text::{for_each_token, pip_pack, strip_paren_text};
use super::types::{Card, OracleStats, Orders, SetEntry};
use super::vocab::{
    id_good_layout, id_good_set_type, is_aux_layout, is_aux_set_type, otag_good_layout,
    otag_good_set_code, otag_good_set_type, set_type_code, ID_BLOCKED_ORACLES,
    OTAG_BLOCKED_ORACLES,
};
use super::{Index, CARD_CAP_GUESS};
use flate2::read::GzDecoder;
use rayon::iter::IntoParallelRefIterator;
use rayon::iter::ParallelIterator;
use rayon::iter::{IndexedParallelIterator, IntoParallelIterator};
use roaring::RoaringBitmap;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::mem::size_of;
use std::path::Path;
use std::time::{Duration, Instant};

/// `Orders` is a plain bag of `Vec<u32>`; a `Default` impl (kept here since
/// `types.rs` belongs to another lane) lets `Index` derive its own `Default`
/// so `blank()` can be composed instead of spelled field-by-field.
impl Default for Orders {
    fn default() -> Self {
        Self {
            name: Vec::new(),
            cmc: Vec::new(),
            rarity: Vec::new(),
            set: Vec::new(),
            released: Vec::new(),
        }
    }
}

/// Strings the token pass reads back from the interned arena.
struct TokSrc<'a> {
    name: &'a str,
    type_line: &'a str,
    oracle_text: &'a str,
    keywords_joined: &'a str,
}

/// Chunk of raw JSONL lines read from the bulk stream plus the EOF marker.
struct Chunk {
    lines: Vec<String>,
    bytes: u64,
    eof: bool,
}

/// All token inverted indexes built in one parallel pass.
struct TokenIndexes {
    name: HashMap<String, RoaringBitmap>,
    text: HashMap<String, RoaringBitmap>,
    otext: HashMap<String, RoaringBitmap>,
    r#type: HashMap<String, RoaringBitmap>,
    keyword: HashMap<String, RoaringBitmap>,
    keyword_phrase: HashMap<Box<str>, RoaringBitmap>,
}

impl Index {
    /// Streaming build proper; `Err` carries the open/gzip/stream IO failure
    /// for the caller to decide how to fail (`boot::load_index` logs it and
    /// returns None so a rebuild keeps serving the previous index).
    pub fn try_load(path: &Path) -> Result<Index, std::io::Error> {
        let t0 = Instant::now();
        let file = File::open(path)?;
        let dec = GzDecoder::new(file);
        let mut reader = BufReader::with_capacity(1 << 20, dec);

        let mut ix = Index::blank();
        let parse_dur = stream_parse_and_append(&mut ix, &mut reader)?;
        let parse_ms = parse_dur.as_millis();
        // capacities above were a size guess (the card count is unknown
        // until the stream ends): release the slack. The parse intermediates
        // were the build's largest transient (~250 MB): freed per chunk.
        ix.shrink_build_capacity();

        ix.build_oracle_table();
        ix.build_oracle_aggregates();
        ix.adopt_token_indexes();
        ix.build_prefix_table();
        ix.build_fuzzy_buckets();
        ix.build_membership_bitmaps();
        ix.build_sort_orders();
        ix.build_set_rows();

        ix.card_oracle.shrink_to_fit();
        ix.prefix.shrink_to_fit();
        ix.build_ms = t0.elapsed().as_millis() - parse_ms;
        log_line(format_args!(
            "index: {} cards | parse {}ms | build {}ms | strings {} | ~{} MB",
            ix.cards.len(),
            parse_ms,
            ix.build_ms,
            ix.strings.len(),
            ix.estimate_mb()
        ));
        Ok(ix)
    }

    /// 3. token inverted indexes (parallel build) + the closed keyword enum.
    fn adopt_token_indexes(&mut self) {
        let toks = build_token_indexes(&self.cards, &self.strings);
        self.name_tokens = toks.name;
        self.text_tokens = toks.text;
        self.otext_tokens = toks.otext;
        self.type_tokens = toks.r#type;
        self.keyword_tokens = toks.keyword;
        self.keyword_phrase = toks.keyword_phrase;
        self.kw_enum = self
            .keyword_phrase
            .keys()
            .map(ToString::to_string)
            .collect();
    }

    pub fn estimate_mb(&self) -> usize {
        let jsons: usize = self.jsons.heap_bytes();
        let strs: usize = self.strings.heap_bytes();
        let toks: usize = self
            .name_tokens
            .iter()
            .chain(self.text_tokens.iter())
            .chain(self.type_tokens.iter())
            .chain(self.keyword_tokens.iter())
            .map(|(k, v)| k.len() + 48 + v.serialized_size())
            .sum();
        (jsons + strs + toks + size_of::<Card>() * self.cards.len()) / (1 << 20)
    }
}

/// Emit one build-progress line to stderr, matching the sidecar's `main.rs`
/// output byte-for-byte. Deliberately not `tracing`: this crate's Cargo.toml
/// sits outside the lane's editable set (an out-of-lane sweep reverted the
/// tracing dep once and broke the build), and the standalone bin has no
/// subscriber, so `tracing::info!` would render nothing there.
pub(crate) fn log_line(args: std::fmt::Arguments<'_>) {
    use std::io::Write;
    // Best-effort: a failed stderr write during boot must not abort startup.
    std::io::stderr()
        .lock()
        .write_all(format!("{args}\n").as_bytes())
        .ok();
}

/// Read up to 2048 non-empty lines from the bulk stream. `Err` propagates a
/// gzip/IO read error (e.g. a truncated or corrupt download): a normal
/// runtime failure the caller must handle, never a panic.
fn read_chunk(reader: &mut BufReader<GzDecoder<File>>) -> std::io::Result<Chunk> {
    let mut lines = Vec::with_capacity(2048);
    let mut bytes = 0u64;
    let mut eof = false;
    for _ in 0..2048 {
        let mut line = String::new();
        match reader.read_line(&mut line)? {
            0 => {
                eof = true;
                break;
            }
            n => {
                bytes += u64::try_from(n).unwrap_or(u64::MAX);
                if !line.trim_end().is_empty() {
                    lines.push(line);
                }
            }
        }
    }
    Ok(Chunk { lines, bytes, eof })
}

/// Read the bulk stream chunk-by-chunk: parse each chunk in parallel, then
/// intern + append it immediately so the build never holds more than one
/// chunk of parse intermediates (streaming build). Returns the accumulated
/// parse time and records `source_bytes` on `ix`.
fn stream_parse_and_append(
    ix: &mut Index,
    reader: &mut BufReader<GzDecoder<File>>,
) -> std::io::Result<Duration> {
    let mut intern_table: HashMap<Box<str>, u32> = HashMap::with_capacity(300_000);
    let mut parse_dur = Duration::ZERO;
    let mut source_bytes = 0u64;
    loop {
        let chunk = read_chunk(reader)?;
        source_bytes += chunk.bytes;
        let tp = Instant::now();
        let parsed: Vec<RawC> = chunk
            .lines
            .par_iter()
            .map(String::as_str)
            .filter_map(parse_line)
            .collect();
        parse_dur += tp.elapsed();
        append_parsed_chunk(ix, &mut intern_table, &parsed);
        drop(parsed);
        if chunk.eof {
            break;
        }
    }
    ix.source_bytes = source_bytes;
    Ok(parse_dur)
}

/// The per-card side tables `append_card` interns into: disjoint mutable
/// borrows of the corresponding `Index` fields, bundled so the append call
/// stays a small parameter list (SB010).
struct AppendTargets<'a> {
    cards: &'a mut Vec<Card>,
    jsons: &'a mut crate::store::JsonStore,
    id_map: &'a mut crate::store::IdMap,
    name_lc: &'a mut Vec<u32>,
    name_text: &'a mut Vec<u32>,
    type_lc: &'a mut Vec<u32>,
    oracle_lc: &'a mut Vec<u32>,
    otext_lc: &'a mut Vec<u32>,
    cost_all: &'a mut Vec<u32>,
    artist_lc: &'a mut Vec<u32>,
    set_name_lc: &'a mut Vec<u32>,
    mana_norm: &'a mut Vec<u32>,
    pip: &'a mut Vec<u32>,
    intern_table: &'a mut HashMap<Box<str>, u32>,
    arena: &'a mut crate::store::StrArena,
}

/// Intern + append one parsed chunk's cards onto `ix`.
fn append_parsed_chunk(ix: &mut Index, intern_table: &mut HashMap<Box<str>, u32>, parsed: &[RawC]) {
    let mut t = AppendTargets {
        cards: &mut ix.cards,
        jsons: &mut ix.jsons,
        id_map: &mut ix.id_map,
        name_lc: &mut ix.name_lc,
        name_text: &mut ix.name_text,
        type_lc: &mut ix.type_lc,
        oracle_lc: &mut ix.oracle_lc,
        otext_lc: &mut ix.otext_lc,
        cost_all: &mut ix.cost_all,
        artist_lc: &mut ix.artist_lc,
        set_name_lc: &mut ix.set_name_lc,
        mana_norm: &mut ix.mana_norm,
        pip: &mut ix.pip,
        intern_table,
        arena: &mut ix.strings,
    };
    for r in parsed {
        let idx = t.cards.len() as u32;
        let (c, j) = append_card(idx, &mut t, r);
        t.cards.push(c);
        t.jsons.push(j);
    }
}

/// Today as YYYYMMDD (for released:>now / date>now), captured at load.
fn today_ymd() -> u32 {
    let days = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(20_000, |d| d.as_secs() / 86_400);
    // civil-from-days (Howard Hinnant) -> YYYYMMDD
    let z = days as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    let day = doy - (153 * mp + 2) / 5 + 1;
    // civil-from-days yields 1970..≈2150 and 1..12 / 1..31 for any sane
    // epoch-based `days`; the try_from fallbacks keep the maths cast-free.
    u32::try_from(year).unwrap_or(1970) * 10_000
        + u32::try_from(month).unwrap_or(1) * 100
        + u32::try_from(day).unwrap_or(1)
}

/// Fresh index with build-size capacity guesses; everything zeroed/empty.
impl Index {
    fn blank() -> Index {
        let mut ix = Index::default();
        ix.alloc_build_buffers();
        ix
    }

    /// Allocate the count-sized build buffers on a fresh (zeroed) index.
    /// Capacity numbers are size guesses for ~120k rows; `shrink_build_capacity`
    /// releases the slack once the true size is known.
    fn alloc_build_buffers(&mut self) {
        self.cards = Vec::with_capacity(CARD_CAP_GUESS);
        self.strings = crate::store::StrArena::with_capacity(900_000, 64 << 20);
        self.jsons = crate::store::JsonStore::with_capacity(CARD_CAP_GUESS);
        for v in [
            &mut self.name_lc,
            &mut self.name_text,
            &mut self.type_lc,
            &mut self.oracle_lc,
            &mut self.otext_lc,
            &mut self.cost_all,
            &mut self.artist_lc,
            &mut self.set_name_lc,
            &mut self.mana_norm,
            &mut self.pip,
            &mut self.card_oracle,
        ] {
            *v = Vec::with_capacity(CARD_CAP_GUESS);
        }
        self.prefix = Vec::with_capacity(CARD_CAP_GUESS);
        self.oracle_id_off = Vec::with_capacity(40_000);
        self.oracle_vis = Vec::with_capacity(40_000);
        self.oracle_intern = HashMap::with_capacity(40_000);
        self.today = today_ymd();
    }

    /// Release the `CARD_CAP_GUESS` slack once the true size is known.
    fn shrink_build_capacity(&mut self) {
        self.cards.shrink_to_fit();
        self.id_map.finish();
        for v in [
            &mut self.name_lc,
            &mut self.name_text,
            &mut self.type_lc,
            &mut self.oracle_lc,
            &mut self.otext_lc,
            &mut self.cost_all,
            &mut self.artist_lc,
            &mut self.set_name_lc,
            &mut self.mana_norm,
            &mut self.pip,
        ] {
            v.shrink_to_fit();
        }
        self.jsons.finish();
    }

    /// 2.5 oracle table: intern `oracle_ids` to dense rows, compute
    /// default-search visibility (per the calibrated rule — each condition
    /// checked INDEPENDENTLY across the oracle's printings), and map each
    /// card to its oracle row (otag: filtering + oracle-level dedup).
    fn build_oracle_table(&mut self) {
        // Snapshot the string offsets first so field-level borrows stay disjoint.
        let card_keys: Vec<(u32, u32, u32, u32)> = self
            .cards
            .iter()
            .map(|c| (c.oracle_id, c.set_type, c.layout, c.set))
            .collect();
        // flags bits: 1=has printing w/ good set_type, 2=has good layout,
        // 4=has good set code; bits 8/16: id:/unique-pool visibility
        // (independent conditions, same shape as otag but with the
        // ID_EXTRA_HIDDEN_* lists added).
        let mut oracle_flags: Vec<u8> = Vec::with_capacity(self.oracle_vis.len());
        for (oid, st, lay, set) in card_keys {
            let row = if let Some(&r) = self.oracle_intern.get(&self.strings[oid as usize]) {
                r
            } else {
                let r = self.oracle_id_off.len() as u32;
                self.oracle_id_off.push(oid);
                self.oracle_intern
                    .insert(Box::<str>::from(&self.strings[oid as usize]), r);
                oracle_flags.push(0);
                r
            };
            oracle_flags[row as usize] |= self.oracle_flag_bits(st, lay, set);
            self.card_oracle.push(row);
        }
        self.oracle_vis = oracle_flags.iter().map(|f| f & 0x7 == 0x7).collect();
        for b in OTAG_BLOCKED_ORACLES {
            if let Some(&r) = self.oracle_intern.get(*b) {
                self.oracle_vis[r as usize] = false;
            }
        }
        // id:/unique-card pool: oracle-level color_identity union (id: matches
        // the whole oracle, not one printing's face) + extended visibility.
        self.oracle_ci = vec![0u8; self.oracle_id_off.len()];
        for (i, &row) in self.card_oracle.iter().enumerate() {
            self.oracle_ci[row as usize] |= self.cards[i].ci;
        }
        self.oracle_id_vis = oracle_flags
            .iter()
            .map(|f| f & 0x7 == 0x7 && f & 0x18 == 0x18)
            .collect();
        for b in ID_BLOCKED_ORACLES {
            if let Some(&r) = self.oracle_intern.get(*b) {
                self.oracle_id_vis[r as usize] = false;
            }
        }
        let mut idb = RoaringBitmap::new();
        for (i, &row) in self.card_oracle.iter().enumerate() {
            if self.oracle_id_vis[row as usize] {
                idb.insert(i as u32);
            }
        }
        self.id_vis_bits = idb;
    }

    /// Which oracle-visibility flag bits one printing contributes, given the
    /// string offsets of its `set_type` / layout / set. Bits 1/2/4 feed
    /// `oracle_vis` (otag side); bits 8/16 feed the `id:`/unique-card pool.
    /// Pure lookups, so the lazy `*f & bit == 0 &&` skips of the original
    /// per-bit accumulation can be dropped: OR-ing the returned mask once
    /// yields the same final flags.
    fn oracle_flag_bits(&self, st: u32, lay: u32, set: u32) -> u8 {
        let mut bits = 0u8;
        if otag_good_set_type(&self.strings[st as usize]) {
            bits |= 0x01;
        }
        if otag_good_layout(&self.strings[lay as usize]) {
            bits |= 0x02;
        }
        if otag_good_set_code(&self.strings[set as usize]) {
            bits |= 0x04;
        }
        if id_good_set_type(&self.strings[st as usize]) {
            bits |= 0x08;
        }
        if id_good_layout(&self.strings[lay as usize]) {
            bits |= 0x10;
        }
        bits
    }

    /// 2.6 oracle aggregates + "ever printed in" oracle-row indexes (in:,
    /// prints=, sets=, artists>, new:…) — all built once at load.
    fn build_oracle_aggregates(&mut self) {
        let n_or = self.oracle_id_off.len();
        self.oracle_prints = vec![RoaringBitmap::new(); n_or];
        self.oracle_stats = vec![OracleStats::default(); n_or];
        let mut set_seen: Vec<HashSet<u32>> = vec![HashSet::default(); n_or];
        let mut pset_seen: Vec<HashSet<u32>> = vec![HashSet::default(); n_or];
        let mut artist_seen: Vec<HashSet<u32>> = vec![HashSet::default(); n_or];
        let mut illus_seen: Vec<HashSet<u32>> = vec![HashSet::default(); n_or];
        // parity w5 (borrow-plan §8): prints:N counts ALL bulk rows per
        // oracle (Scryfall's prints_search_uri size incl. foil twins and
        // promo/variant prints — gated/(set,cn) dedup over-counted
        // prints=1 by ~260 oracles: 13,579 vs 13,395 golden). Paper
        // prints keep the (set, cn_key) twin-merge below.
        let mut pprint_seen: Vec<HashSet<(u32, u32)>> = vec![HashSet::default(); n_or];
        let mut tok_cnt: Vec<u32> = vec![0; n_or];
        let mut vis: Vec<bool> = vec![false; n_or];
        for (i, c) in self.cards.iter().enumerate() {
            let r = self.card_oracle[i] as usize;
            let i32 = i as u32;
            self.oracle_prints[r].insert(i32);
            let st = &mut self.oracle_stats[r];
            if !vis[r] && is_counted_print(&self.strings, c) {
                vis[r] = true;
            }
            st.n_prints = st.n_prints.saturating_add(1);
            if c.flags2 & F2_TOKEN == 0 {
                if c.reprint {
                    st.reprint = true;
                } else {
                    st.nrp = true;
                }
            } else {
                tok_cnt[r] += 1;
            }
            if &self.strings[c.layout as usize] == "art_series" {
                st.has_artseries = true;
            }
            st.games |= c.games;
            if c.games & G_PAPER != 0 {
                if pprint_seen[r].insert((c.set, c.cn_key)) {
                    st.n_paper = st.n_paper.saturating_add(1);
                }
                pset_seen[r].insert(c.set);
            }
            set_seen[r].insert(c.set);
            artist_seen[r].insert(self.artist_lc[i]);
            illus_seen[r].insert(c.illustration);
        }
        let mut m = OracleMembership {
            in_sets: &mut self.in_sets,
            in_set_types: &mut self.in_set_types,
            in_langs: &mut self.in_langs,
            in_rarities: &mut self.in_rarities,
            in_games: &mut self.in_games,
        };
        index_membership_rows(&self.strings, &self.cards, &self.card_oracle, &mut m);
        for r in 0..n_or {
            let st = &mut self.oracle_stats[r];
            // Per-oracle printing counts could in principle exceed u16;
            // saturate instead of wrapping (card counts stay far below).
            st.n_sets = u16::try_from(set_seen[r].len()).unwrap_or(u16::MAX);
            st.n_paper_sets = u16::try_from(pset_seen[r].len()).unwrap_or(u16::MAX);
            st.n_artists = u16::try_from(artist_seen[r].len()).unwrap_or(u16::MAX);
            st.n_illus = u16::try_from(illus_seen[r].len()).unwrap_or(u16::MAX);
            st.tok_oracle = u64::from(tok_cnt[r]) == self.oracle_prints[r].len();
            st.visible = vis[r];
        }
        self.assign_new_flags();
    }

    /// `new:` flags — earliest print wins each (artist, illustration,
    /// flavor, frame, rarity, language); ties broken by file order.
    fn assign_new_flags(&mut self) {
        let n_or = self.oracle_id_off.len();
        for r in 0..n_or {
            let mut rows: Vec<u32> = self.oracle_prints[r].iter().collect();
            if rows.len() <= 1 {
                self.assign_singleton_preview_flag(rows.first().copied());
                continue;
            }
            rows.sort_unstable_by_key(|&i| (self.cards[i as usize].released, i));
            let mut seen_artist: HashSet<u32> = HashSet::default();
            let mut seen_illus: HashSet<u32> = HashSet::default();
            let mut seen_flavor: HashSet<u32> = HashSet::default();
            let mut seen_frame: HashSet<u8> = HashSet::default();
            let mut seen_rarity: HashSet<u8> = HashSet::default();
            let mut seen_lang: HashSet<u32> = HashSet::default();
            for i in rows {
                let c = &mut self.cards[i as usize];
                let mut nf = 0u8;
                if seen_artist.insert(self.artist_lc[i as usize]) {
                    nf |= NEW_ARTIST;
                }
                if seen_illus.insert(c.illustration) {
                    nf |= NEW_ART;
                }
                if seen_flavor.insert(c.flavor) {
                    nf |= NEW_FLAVOR;
                }
                if seen_frame.insert(c.frame) {
                    nf |= NEW_FRAME;
                }
                if seen_rarity.insert(c.rarity) {
                    nf |= NEW_RARITY;
                }
                if seen_lang.insert(c.lang) {
                    nf |= NEW_LANGUAGE;
                }
                if c.flags & F_PREVIEW != 0 {
                    nf |= NEW_PREVIEW;
                }
                c.new_flags = nf;
            }
        }
    }

    /// A single-printing oracle keeps the other `new:` bits at 0 but still
    /// earns `NEW_PREVIEW` when it is a preview print.
    fn assign_singleton_preview_flag(&mut self, card: Option<u32>) {
        if let Some(i) = card.filter(|&i| self.cards[i as usize].flags & F_PREVIEW != 0) {
            self.cards[i as usize].new_flags |= NEW_PREVIEW;
        }
    }

    /// Prefix table sorted by lowercased name.
    fn build_prefix_table(&mut self) {
        let n = self.cards.len();
        self.prefix = (0..n as u32)
            .map(|i| (self.name_lc[i as usize], i))
            .collect();
        self.prefix
            .sort_unstable_by_key(|&(off, _)| &self.strings[off as usize]);
    }

    /// Fuzzy word-scan: token lists + first-2-byte candidate buckets.
    /// Tokens shorter than 3 bytes can never sit within 2 edits of a
    /// >=3-char query, so they are left out of the pools.
    fn build_fuzzy_buckets(&mut self) {
        build_tok_bucket(
            &self.name_tokens,
            &mut self.name_tok_list,
            &mut self.name_tok_buckets,
        );
        build_tok_bucket(
            &self.type_tokens,
            &mut self.type_tok_list,
            &mut self.type_tok_buckets,
        );
    }

    /// 4. membership bitmaps (colours, rarity, enums, formats).
    fn build_membership_bitmaps(&mut self) {
        // index loop: the helpers need &mut self, so the card is copied out
        // (Card is #[repr(C)] POD / Copy) instead of borrowed from self.cards.
        for i in 0..self.cards.len() {
            let c = self.cards[i];
            let i = u32::try_from(i).unwrap_or(u32::MAX);
            self.universe.insert(i);
            insert_colour_buckets(self, i, &c);
            insert_enum_indexes(self, i, &c);
            insert_format_indexes(self, i, &c);
        }
    }

    /// 5. sort orders.
    fn build_sort_orders(&mut self) {
        let n = self.cards.len();
        let mut by_name: Vec<u32> = (0..n as u32).collect();
        by_name.sort_unstable_by_key(|&i| {
            let c = &self.cards[i as usize];
            (
                self.strings[c.name as usize].to_lowercase(),
                self.strings[c.set as usize].to_string(),
                c.cn_val,
            )
        });
        let mut by_cmc: Vec<u32> = (0..n as u32).collect();
        by_cmc.sort_unstable_by(|&a, &b| {
            let (x, y) = (self.cards[a as usize].cmc, self.cards[b as usize].cmc);
            x.partial_cmp(&y).unwrap_or(Ordering::Equal).then_with(|| {
                self.strings[self.cards[a as usize].name as usize]
                    .cmp(&self.strings[self.cards[b as usize].name as usize])
            })
        });
        let mut by_rarity: Vec<u32> = (0..n as u32).collect();
        // Scryfall "rarity" sort: mythic -> rare -> uncommon -> common
        by_rarity.sort_unstable_by_key(|&i| {
            let c = &self.cards[i as usize];
            (
                255u16 - u16::from(c.rarity),
                &self.strings[c.set as usize],
                c.cn_val,
            )
        });
        let mut by_set: Vec<u32> = (0..n as u32).collect();
        by_set.sort_unstable_by_key(|&i| {
            let c = &self.cards[i as usize];
            (&self.strings[c.set as usize], c.cn_val)
        });
        let mut by_released: Vec<u32> = (0..n as u32).collect();
        by_released.sort_unstable_by(|&a, &b| {
            self.cards[b as usize]
                .released
                .cmp(&self.cards[a as usize].released)
                .then_with(|| {
                    self.strings[self.cards[a as usize].name as usize]
                        .cmp(&self.strings[self.cards[b as usize].name as usize])
                })
        });
        self.orders = Orders {
            name: by_name,
            cmc: by_cmc,
            rarity: by_rarity,
            set: by_set,
            released: by_released,
        };
    }

    /// 7. per-set aggregation for `/api/sets` — computed ONCE at startup,
    ///    cached. Scryfall's /sets default view includes token sets (its type
    ///    dropdown lists Token and /sets?type=token is a subset of the 1072
    ///    shown), while asset / stock / gallery sets are hidden entirely.
    fn build_set_rows(&mut self) {
        let mut map: HashMap<u32, usize> = HashMap::with_capacity(1200);
        let mut sets: Vec<SetEntry> = Vec::with_capacity(1200);
        for c in &self.cards {
            if self.strings[c.set as usize].is_empty() {
                continue;
            }
            if matches!(
                &self.strings[c.set_type as usize],
                "asset" | "stock" | "gallery"
            ) {
                continue;
            }
            let idx = if let Some(&i) = map.get(&c.set) {
                i
            } else {
                sets.push(SetEntry {
                    code: c.set,
                    name: c.set_name,
                    set_type: c.set_type,
                    released: c.released,
                    card_count: 0,
                    sample_image: u32::MAX,
                    best_cn: u32::MAX,
                    block: u32::MAX,
                    block_rank: u32::MAX,
                    parent_set: u32::MAX,
                    icon: u32::MAX,
                    printed_size: u32::MAX,
                    digital: false,
                    foil_only: false,
                    nonfoil_only: false,
                    n_creatures: 0,
                    n_noncreatures: 0,
                    n_lands: 0,
                });
                let i = sets.len() - 1;
                map.insert(c.set, i);
                i
            };
            self.accumulate_set_row(&mut sets[idx], c);
        }
        sets.sort_unstable_by(|a, b| {
            b.released
                .cmp(&a.released)
                .then_with(|| self.strings[a.name as usize].cmp(&self.strings[b.name as usize]))
        });
        self.sets = sets;
    }

    /// Fold one printing into its set row (counts, type breakdown, sample art).
    fn accumulate_set_row(&self, e: &mut SetEntry, c: &Card) {
        e.card_count += 1;
        // type breakdown over printings: Creature wins over Land
        // (e.g. Crevasse Creature), matching how Scryfall's creature:
        // operator treats the super types.
        let tl = &self.strings[c.type_line as usize];
        let tl_main = tl.split("//").next().unwrap_or(tl);
        if tl_main.contains("Creature") {
            e.n_creatures += 1;
        } else if tl_main.contains("Land") {
            e.n_lands += 1;
        } else {
            e.n_noncreatures += 1;
        }
        if c.released > e.released {
            e.released = c.released;
        }
        // sample tile art: the lowest-collector-number card that has an image
        if c.image_small != u32::MAX
            && !self.strings[c.image_small as usize].is_empty()
            && c.cn_val < e.best_cn
        {
            e.best_cn = c.cn_val;
            e.sample_image = c.image_small;
        }
    }
}

/// Intern + append one printing: the `Card` row, its pre-serialized compact
/// JSON (served verbatim), and every lowercased mirror offset it owns. The
/// caller pushes the results; print index == mirror index by construction.
fn append_card(idx: u32, t: &mut AppendTargets<'_>, r: &RawC) -> (Card, String) {
    let mut it = Interner {
        arena: t.arena,
        table: t.intern_table,
    };
    let c = card_row(&mut it, r);
    t.id_map.insert(r.id.as_str(), idx);
    push_mirror_offsets(t, r);
    let j = card_json(r);
    (c, j)
}

/// Intern all of one printing's lowercased/normalised mirror strings.
fn push_mirror_offsets(t: &mut AppendTargets<'_>, r: &RawC) {
    let AppendTargets {
        name_lc,
        name_text,
        type_lc,
        oracle_lc,
        otext_lc,
        cost_all,
        artist_lc,
        set_name_lc,
        mana_norm,
        pip,
        intern_table,
        arena,
        ..
    } = t;
    let mut it = Interner {
        arena,
        table: intern_table,
    };
    name_lc.push(it.intern(&r.name.to_lowercase()));
    name_text.push(it.intern(&r.name_text));
    type_lc.push(it.intern(&r.type_line.to_lowercase()));
    oracle_lc.push(it.intern(&r.oracle_text.to_lowercase()));
    otext_lc.push(it.intern(&strip_paren_text(&r.oracle_text).to_lowercase()));
    cost_all.push(it.intern(&r.mana_cost_all));
    artist_lc.push(it.intern(&r.artist.to_lowercase()));
    set_name_lc.push(it.intern(&r.set_name.to_lowercase()));
    mana_norm.push(it.intern(&r.mana_cost.replace(['{', '}'], "").to_lowercase()));
    pip.push(pip_pack(&r.mana_cost));
}

/// Interner over the shared string arena + offset table (one instance per
/// printing chunk so `s()` stays one named operation across the row builders).
struct Interner<'a> {
    arena: &'a mut crate::store::StrArena,
    table: &'a mut HashMap<Box<str>, u32>,
}

impl Interner<'_> {
    fn intern(&mut self, v: &str) -> u32 {
        if let Some(&o) = self.table.get(v) {
            return o;
        }
        let off = self.arena.push(v);
        self.table.insert(v.into(), off);
        off
    }
}

/// The interned text offsets of a `Card` row (the `s()` block of the
/// constructor), built by their own helper to keep `card_row` scannable.
struct CardCoreText {
    id: u32,
    oracle_id: u32,
    name: u32,
    set: u32,
    set_name: u32,
    set_type: u32,
    collector_number: u32,
    cn_key: u32,
    type_line: u32,
    mana_cost: u32,
    oracle_text: u32,
    artist: u32,
    keywords: u32,
    layout: u32,
    image_small: u32,
}

/// Intern the 15 text fields every `Card` row references.
fn card_core_text(it: &mut Interner<'_>, r: &RawC) -> CardCoreText {
    CardCoreText {
        id: it.intern(&r.id),
        oracle_id: it.intern(&r.oracle_id),
        name: it.intern(&r.name),
        set: it.intern(&r.set),
        set_name: it.intern(&r.set_name),
        set_type: it.intern(&r.set_type),
        collector_number: it.intern(&r.collector_number),
        cn_key: it.intern(&r.cn_key),
        type_line: it.intern(&r.type_line),
        mana_cost: it.intern(&r.mana_cost),
        oracle_text: it.intern(&r.oracle_text),
        artist: it.intern(&r.artist),
        keywords: it.intern(&r.keywords_joined),
        layout: it.intern(&r.layout),
        image_small: it.intern(&r.img_small),
    }
}

/// Intern every string one `Card` row references and build the row.
fn card_row(it: &mut Interner<'_>, r: &RawC) -> Card {
    let t = card_core_text(it, r);
    Card {
        id: t.id,
        oracle_id: t.oracle_id,
        name: t.name,
        set: t.set,
        set_name: t.set_name,
        set_type: t.set_type,
        collector_number: t.collector_number,
        cn_key: t.cn_key,
        type_line: t.type_line,
        mana_cost: t.mana_cost,
        oracle_text: t.oracle_text,
        artist: t.artist,
        keywords: t.keywords,
        layout: t.layout,
        image_small: t.image_small,
        cmc: r.cmc,
        power: r.power,
        toughness: r.toughness,
        loyalty: r.loyalty,
        defense: r.def,
        colors: r.colors,
        ci: r.ci,
        face_pack: r.face_pack,
        rarity: r.rarity,
        set_type_code: set_type_code(&r.set_type),
        legal: r.legal,
        flags: r.flags,
        flags2: r.flags2,
        reprint: r.reprint,
        atypical: r.atypical,
        masterpiece: r.masterpiece,
        face_pow: r.face_pow,
        face_tou: r.face_tou,
        face_loy: r.face_loy,
        face_def: r.face_def,
        cn_val: r.cn_val,
        released: r.released,
        prices: r.prices,
        edhrec: r.edhrec,
        lang: it.intern(&r.lang),
        flavor: it.intern(&r.flavor),
        watermark: it.intern(&r.watermark),
        illustration: it.intern(&r.illustration),
        ptypes: it.intern(&r.ptypes),
        stamp: r.stamp,
        border: r.border,
        frame: r.frame,
        games: r.games,
        finishes: r.finishes,
        produced: r.produced,
        ffx: r.ffx,
        new_flags: 0,
    }
}

/// The five oracle-row membership maps `index_oracle_membership` writes into
/// (disjoint borrows of the corresponding `Index` fields, SB010).
#[expect(clippy::struct_field_names, reason = "mirrors the in_* Index fields")]
struct OracleMembership<'a> {
    in_sets: &'a mut HashMap<Box<str>, RoaringBitmap>,
    in_set_types: &'a mut HashMap<Box<str>, RoaringBitmap>,
    in_langs: &'a mut HashMap<Box<str>, RoaringBitmap>,
    in_rarities: &'a mut HashMap<Box<str>, RoaringBitmap>,
    in_games: &'a mut HashMap<Box<str>, RoaringBitmap>,
}

/// Fold every printing into its oracle row's "ever in:" maps.
fn index_membership_rows(
    strings: &crate::store::StrArena,
    cards: &[Card],
    card_oracle: &[u32],
    m: &mut OracleMembership<'_>,
) {
    for (i, c) in cards.iter().enumerate() {
        index_oracle_membership(strings, c, card_oracle[i], m);
    }
}

/// Oracle-row "ever in:" membership indexes for one printing.
fn index_oracle_membership(
    strings: &crate::store::StrArena,
    c: &Card,
    row: u32,
    m: &mut OracleMembership<'_>,
) {
    m.in_sets
        .entry(strings[c.set as usize].into())
        .or_default()
        .insert(row);
    m.in_set_types
        .entry(strings[c.set_type as usize].into())
        .or_default()
        .insert(row);
    m.in_langs
        .entry(strings[c.lang as usize].into())
        .or_default()
        .insert(row);
    m.in_rarities
        .entry(str_of_rarity(c.rarity).into())
        .or_default()
        .insert(row);
    for (bit, name) in [(G_PAPER, "paper"), (G_MTGO, "mtgo"), (G_ARENA, "arena")] {
        if c.games & bit != 0 {
            m.in_games.entry(name.into()).or_default().insert(row);
        }
    }
}

/// Upstream keyword-matching gate: non-token, non-hidden, non-aux print.
fn is_counted_print(strings: &crate::store::StrArena, c: &Card) -> bool {
    c.flags2 & (F2_TOKEN | F2_HIDDEN) == 0
        && !is_aux_layout(&strings[c.layout as usize])
        && !is_aux_set_type(&strings[c.set_type as usize])
}

/// 3. token inverted indexes (parallel, per-thread maps merged).
fn build_token_indexes(cards: &[Card], strings: &crate::store::StrArena) -> TokenIndexes {
    let raws: Vec<TokSrc<'_>> = cards
        .iter()
        .map(|c| TokSrc {
            name: &strings[c.name as usize],
            type_line: &strings[c.type_line as usize],
            oracle_text: &strings[c.oracle_text as usize],
            keywords_joined: &strings[c.keywords as usize],
        })
        .collect();
    let mk = |get: fn(&TokSrc<'_>) -> String| -> HashMap<String, RoaringBitmap> {
        raws.par_iter()
            .enumerate()
            .fold(HashMap::<String, RoaringBitmap>::new, |mut m, (i, r)| {
                let lc = get(r).to_lowercase();
                for_each_token(&lc, 2, &mut |t| {
                    m.entry(t.to_string()).or_default().insert(i as u32);
                });
                m
            })
            .reduce(HashMap::<String, RoaringBitmap>::new, merge_tokens)
    };
    let name = raws
        .par_iter()
        .enumerate()
        .fold(HashMap::<String, RoaringBitmap>::new, |mut m, (i, r)| {
            let lc = r.name.to_lowercase();
            for_each_token(&lc, 1, &mut |t| {
                m.entry(t.to_string()).or_default().insert(i as u32);
            });
            m
        })
        .reduce(HashMap::new, merge_tokens);
    let text = mk(|r| format!("{} {}", r.type_line, r.oracle_text));
    let otext = build_otext_tokens(&raws);
    let r#type = mk(|r| r.type_line.to_string());
    let keyword = mk(|r| r.keywords_joined.to_string());
    let keyword_phrase = build_keyword_phrase(cards, strings);
    TokenIndexes {
        name,
        text,
        otext,
        r#type,
        keyword,
        keyword_phrase,
    }
}

/// Merge two per-thread token maps (rayon fold/reduce combinator).
fn merge_tokens(
    mut a: HashMap<String, RoaringBitmap>,
    b: HashMap<String, RoaringBitmap>,
) -> HashMap<String, RoaringBitmap> {
    for (k, v) in b {
        a.entry(k).and_modify(|e| *e |= &v).or_insert(v);
    }
    a
}

/// oracle-text token index: reminder-stripped, lowercased, light stemming
/// (draws/drawn→draw) + compound-keyword fold (landcycling⇒cycling).
fn build_otext_tokens(raws: &[TokSrc<'_>]) -> HashMap<String, RoaringBitmap> {
    raws.par_iter()
        .enumerate()
        .fold(HashMap::<String, RoaringBitmap>::new, |mut m, (i, r)| {
            let stripped = strip_paren_text(r.oracle_text);
            let lc = stripped.to_lowercase();
            let bit = i as u32;
            for_each_token(&lc, 1, &mut |t| {
                m.entry(t.to_string()).or_default().insert(bit);
                insert_stems(&mut m, t, bit);
                // compound keyword: landcycling/vaultcycling ⇒ cycling
                if t.len() > 7 && t.ends_with("cycling") {
                    m.entry("cycling".to_string()).or_default().insert(bit);
                }
            });
            m
        })
        .reduce(HashMap::new, merge_tokens)
}

/// Light stemming for one >4-char oracle-text token.
fn insert_stems(m: &mut HashMap<String, RoaringBitmap>, t: &str, bit: u32) {
    if t.len() <= 4 {
        return;
    }
    // draws/drawn/drawing/… → draw
    if let Some(b) = t.strip_suffix("es") {
        m.entry(b.to_string()).or_default().insert(bit);
        m.entry(format!("{b}e")).or_default().insert(bit);
    } else if let Some(b) = t.strip_suffix('s') {
        m.entry(b.to_string()).or_default().insert(bit);
    }
    if let Some(b) = t.strip_suffix("ing") {
        m.entry(b.to_string()).or_default().insert(bit);
        m.entry(format!("{b}e")).or_default().insert(bit);
    }
    if let Some(b) = t.strip_suffix("ed") {
        m.entry(b.to_string()).or_default().insert(bit);
        m.entry(format!("{b}e")).or_default().insert(bit);
    }
    if let Some(b) = t.strip_suffix("wn") {
        m.entry(b.to_string()).or_default().insert(bit);
    }
}

/// Exact keyword-phrase index: gate to prints that actually count for
/// keyword matching upstream (non-token, non-hidden, non-aux print).
fn build_keyword_phrase(
    cards: &[Card],
    strings: &crate::store::StrArena,
) -> HashMap<Box<str>, RoaringBitmap> {
    (0..cards.len())
        .into_par_iter()
        .fold(HashMap::<Box<str>, RoaringBitmap>::new, |mut m, i| {
            let c = &cards[i];
            if !is_counted_print(strings, c) {
                return m;
            }
            for kw in strings[c.keywords as usize].split('|') {
                if kw.is_empty() {
                    continue;
                }
                m.entry(kw.to_lowercase().into_boxed_str())
                    .or_default()
                    .insert(i as u32);
            }
            m
        })
        .reduce(HashMap::new, |mut a, b| {
            for (k, v) in b {
                *a.entry(k).or_default() |= &v;
            }
            a
        })
}

/// Build one fuzzy token pool (list + first-2-byte buckets) from a token map.
fn build_tok_bucket(
    map: &HashMap<String, RoaringBitmap>,
    list: &mut Vec<Box<str>>,
    buckets: &mut HashMap<u16, Vec<u32>>,
) {
    for tok in map.keys() {
        let b = tok.as_bytes();
        if b.len() < 3 {
            continue;
        }
        let id = list.len() as u32;
        list.push(tok.as_str().into());
        buckets
            .entry((u16::from(b[0]) << 8) | u16::from(b[1]))
            .or_default()
            .push(id);
    }
}

/// Colour membership buckets for one printing (bits, subsets, exacts,
/// any-face include buckets).
fn insert_colour_buckets(ix: &mut Index, i: u32, c: &Card) {
    for b in 0..5 {
        if c.colors & (1 << b) != 0 {
            ix.color_bits[b as usize].insert(i);
        }
        if c.ci & (1 << b) != 0 {
            ix.ci_bits[b as usize].insert(i);
        }
    }
    for m in 0..32u8 {
        if c.colors & !m == 0 {
            ix.subsets[m as usize].insert(i);
        }
        if c.ci & !m == 0 {
            ix.ci_subsets[m as usize].insert(i);
        }
    }
    ix.exacts[c.colors as usize].insert(i);
    ix.ci_exacts[c.ci as usize].insert(i);
    // any-face superset buckets: for each distinct face mask, the
    // print belongs to every sub-mask's include bucket.
    let fp = c.face_pack;
    let mut seen: [u8; 8] = [0xFFu8; 8];
    let mut cnt = 0usize;
    for k in 0..8u32 {
        let m = ((fp >> (5 * k)) & 31) as u8;
        if seen[..cnt].contains(&m) {
            continue;
        }
        seen[cnt] = m;
        cnt += 1;
        let mut s = m;
        loop {
            ix.color_incl[s as usize].insert(i);
            if s == 0 {
                break;
            }
            s = (s - 1) & m;
        }
    }
}

/// Per-card enum/hash membership indexes (rarity, set, layout, border,
/// frame, games, stamp, frame-effects, produced types, language).
fn insert_enum_indexes(ix: &mut Index, i: u32, c: &Card) {
    ix.rarity_idx[c.rarity as usize].insert(i);
    ix.set_idx
        .entry(Box::<str>::from(&ix.strings[c.set as usize]))
        .or_default()
        .insert(i);
    ix.layout_idx
        .entry(Box::<str>::from(&ix.strings[c.layout as usize]))
        .or_default()
        .insert(i);
    ix.settype_idx
        .entry(Box::<str>::from(&ix.strings[c.set_type as usize]))
        .or_default()
        .insert(i);
    ix.border_idx
        .entry(BORDER_NAMES[c.border as usize].into())
        .or_default()
        .insert(i);
    ix.frame_idx
        .entry(FRAME_NAMES[c.frame as usize].into())
        .or_default()
        .insert(i);
    for (bit, name) in [(G_PAPER, "paper"), (G_MTGO, "mtgo"), (G_ARENA, "arena")] {
        if c.games & bit != 0 {
            ix.games_idx.entry(name.into()).or_default().insert(i);
        }
    }
    if c.stamp != ST_NONE {
        ix.stamp_idx
            .entry(STAMP_NAMES[c.stamp as usize].into())
            .or_default()
            .insert(i);
    }
    if c.ffx != 0 {
        for (p, name) in FFX_LIST.iter().enumerate() {
            if c.ffx & (1 << p) != 0 {
                ix.ffx_idx.entry((*name).into()).or_default().insert(i);
            }
        }
    }
    let pt = &ix.strings[c.ptypes as usize];
    if !pt.is_empty() {
        for t in pt.split(',') {
            if !t.is_empty() {
                ix.ptype_idx.entry(t.into()).or_default().insert(i);
            }
        }
    }
    ix.lang_idx
        .entry(Box::<str>::from(&ix.strings[c.lang as usize]))
        .or_default()
        .insert(i);
}

/// Format legality bitmaps for one printing.
fn insert_format_indexes(ix: &mut Index, i: u32, c: &Card) {
    for fi in 0..NFORMATS {
        let code = ((c.legal >> (u32::try_from(fi).unwrap_or(0) * 2)) & 3) as u32;
        match code {
            L_LEGAL => {
                ix.format_legal[fi].insert(i);
            }
            L_BANNED => {
                ix.format_banned[fi].insert(i);
            }
            L_RESTRICTED => {
                ix.format_restricted[fi].insert(i);
            }
            _ => {}
        }
    }
}

/// Pre-serialized compact JSON for one printing (served verbatim). Field
/// groups are written by the `json_*` helpers in order; the concatenation of
/// their output is the exact wire format.
fn card_json(r: &RawC) -> String {
    let mut j = String::with_capacity(1024);
    json_identity_fields(&mut j, r);
    json_text_fields(&mut j, r);
    json_image_and_legal_fields(&mut j, r);
    json_link_and_legalities_fields(&mut j, r);
    j
}

/// Identity/identification fields up through `cmc`.
fn json_identity_fields(j: &mut String, r: &RawC) {
    j.push_str("{\"id\":");
    push_json_str(j, &r.id);
    j.push_str(",\"oracle_id\":");
    push_json_str(j, &r.oracle_id);
    j.push_str(",\"name\":");
    push_json_str(j, &r.name);
    j.push_str(",\"set\":");
    push_json_str(j, &r.set);
    j.push_str(",\"set_name\":");
    push_json_str(j, &r.set_name);
    j.push_str(",\"collector_number\":");
    push_json_str(j, &r.collector_number);
    j.push_str(",\"type_line\":");
    push_json_str(j, &r.type_line);
    j.push_str(",\"mana_cost\":");
    push_json_str(j, &r.mana_cost);
    j.push_str(",\"cmc\":");
    j.push_str(&if r.cmc.is_nan() {
        "null".into()
    } else {
        fmt_f32(r.cmc)
    });
}

/// Colour/rarity/oracle/keyword/P-T-loyalty/layout fields.
fn json_text_fields(j: &mut String, r: &RawC) {
    push_colour_array(j, ",\"colors\":[", r.colors);
    push_colour_array(j, ",\"color_identity\":[", r.ci);
    j.push_str(",\"rarity\":");
    push_json_str(j, str_of_rarity(r.rarity));
    j.push_str(",\"oracle_text\":");
    push_json_str(j, &r.oracle_text);
    j.push_str(",\"keywords\":[");
    let mut first = true;
    for kw in r.keywords_joined.split(' ') {
        if !kw.is_empty() {
            if !first {
                j.push(',');
            }
            first = false;
            push_json_str(j, kw);
        }
    }
    j.push_str("],\"power\":");
    j.push_str(&pt_json(r.power, &r.power_txt));
    j.push_str(",\"toughness\":");
    j.push_str(&pt_json(r.toughness, &r.toughness_txt));
    j.push_str(",\"loyalty\":");
    j.push_str(&loyalty_json(r.loyalty));
    j.push_str(",\"layout\":");
    push_json_str(j, &r.layout);
}

/// `image_uris` object plus the flat fields the frontend reads directly.
fn json_image_and_legal_fields(j: &mut String, r: &RawC) {
    j.push_str(",\"image_uris\":{\"small\":");
    push_json_str(j, &r.img_small);
    j.push_str(",\"normal\":");
    push_json_str(j, &r.img_normal);
    j.push('}');
    // flat fields the frontend reads directly
    j.push_str(",\"image_url\":");
    push_json_str(j, &r.img_normal);
    j.push_str(",\"legal\":\"");
    let mut first = true;
    for (fi, f) in FORMATS.iter().enumerate() {
        if ((r.legal >> (fi as u32 * 2)) & 3) as u32 == L_LEGAL {
            if !first {
                j.push(',');
            }
            first = false;
            j.push_str(f);
        }
    }
    j.push('"');
}

/// URI/artist/released fields plus the full `legalities` map.
fn json_link_and_legalities_fields(j: &mut String, r: &RawC) {
    j.push_str(",\"scryfall_uri\":");
    push_json_str(j, &r.uri);
    j.push_str(",\"artist\":");
    push_json_str(j, &r.artist);
    j.push_str(",\"released_at\":");
    j.push_str(&released_at_json(r.released));
    j.push_str(",\"game_changer\":");
    j.push_str(if r.flags & F_GAMECHANGER != 0 { "true" } else { "false" });
    j.push_str(",\"legalities\":{");
    for (fi, f) in FORMATS.iter().enumerate() {
        if fi > 0 {
            j.push(',');
        }
        push_json_str(j, f);
        j.push(':');
        match ((r.legal >> (fi as u32 * 2)) & 3) as u32 {
            L_LEGAL => j.push_str("\"legal\""),
            L_BANNED => j.push_str("\"banned\""),
            L_RESTRICTED => j.push_str("\"restricted\""),
            _ => j.push_str("\"not_legal\""),
        }
    }
    j.push_str("}}");
}

/// `["W","U",…]` JSON array for a colour bitmask.
fn push_colour_array(j: &mut String, prefix: &str, mask: u8) {
    j.push_str(prefix);
    for (i, letter) in ['W', 'U', 'B', 'R', 'G'].iter().enumerate() {
        if mask & (1 << i) != 0 {
            if j.as_bytes()[j.len() - 1] != b'[' {
                j.push(',');
            }
            j.push('"');
            j.push(*letter);
            j.push('"');
        }
    }
    j.push(']');
}

/// P/T rendering: null when absent, quoted '*' wildcard, a `*` expression
/// (`1+*`, whose `v` is only its comparison value) verbatim, else quoted number.
fn pt_json(v: f32, txt: &str) -> String {
    if txt.contains('*') {
        let mut j = String::new();
        push_json_str(&mut j, txt);
        j
    } else if v.is_nan() {
        "null".into()
    } else if v == STAR {
        "\"*\"".into()
    } else {
        format!("\"{}\"", fmt_f32(v))
    }
}

/// Loyalty rendering (unquoted number, quoted '*' wildcard).
fn loyalty_json(v: f32) -> String {
    if v.is_nan() {
        "null".into()
    } else if v == STAR {
        "\"*\"".into()
    } else {
        fmt_f32(v)
    }
}

/// `released_at` rendering: null for unknown, otherwise `"YYYY-MM-DD"`.
fn released_at_json(released: u32) -> String {
    if released == 0 {
        return "null".to_string();
    }
    let d = released.to_string();
    format!("\"{}-{}-{}\"", &d[0..4], &d[4..6], &d[6..8])
}

#[cfg(test)]
mod tests {
    use super::{card_json, parse_line, pt_json, STAR};

    #[test]
    fn card_json_includes_game_changer_and_legalities() {
        for game_changer in [true, false] {
            let input = format!(
                r#"{{"id":"test","name":"Test","game_changer":{game_changer},"legalities":{{"commander":"legal","legacy":"banned","vintage":"restricted"}}}}"#
            );
            let card = parse_line(&input).unwrap();
            let json: serde_json::Value = serde_json::from_str(&card_json(&card)).unwrap();
            assert_eq!(json["game_changer"], game_changer);
            assert_eq!(json["legalities"]["commander"], "legal");
            assert_eq!(json["legalities"]["legacy"], "banned");
            assert_eq!(json["legalities"]["vintage"], "restricted");
            assert_eq!(json["legalities"]["standard"], "not_legal");
        }
    }

    /// #246: `1+*` is stored as its comparison value 1 but served verbatim.
    #[test]
    fn star_expression_pt_is_served_verbatim() {
        assert_eq!(pt_json(1.0, "1+*"), "\"1+*\"");
        assert_eq!(pt_json(STAR, "*"), "\"*\"");
        assert_eq!(pt_json(2.0, "2"), "\"2\"");
        assert_eq!(pt_json(f32::NAN, ""), "null");
    }
}
