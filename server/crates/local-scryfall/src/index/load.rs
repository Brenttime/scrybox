//! Streaming bulk build: gz JSONL -> chunked parallel parse -> interned,
//! indexed [`Index`] (single-threaded apply phase, rayon for the parse).
//!
//! [`Index::load`] is the orchestrator; each phase (intern+append, oracle
//! table, oracle aggregates, token indexes, prefix/fuzzy pools, membership
//! bitmaps, sort orders, set rows) is an extracted function so the build
//! reads as a table of contents.

use super::flags::{
    BORDER_NAMES, F2_HIDDEN, F2_TOKEN, FFX_LIST, FORMATS, FRAME_NAMES, F_PREVIEW, G_ARENA, G_MTGO,
    G_PAPER, L_BANNED, L_LEGAL, L_RESTRICTED, NEW_ART, NEW_ARTIST, NEW_FLAVOR, NEW_FRAME,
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
    /// Build the whole in-memory index from a default-cards JSONL.gz bulk.
    ///
    /// Fail-fast shim kept only so the `boot::load_index` signature
    /// (`Option<Index>`, None only for "no bulk file") stays untouched while
    /// the boot lane migrates: a bulk IO failure (open / gzip / stream read)
    /// is logged, then panics so the whole load unwinds. A panic is safe
    /// here — unlike `process::exit`, it is catchable: the in-process server
    /// wraps `boot::load_index` in `catch_unwind`
    /// (scrybox-server/src/lsf.rs) and keeps serving on the previous index
    /// when a rebuild hits corrupt bulk data. New callers should use
    /// [`Index::try_load`] and decide how to fail; once boot.rs switches to
    /// `Index::try_load(&path)?` this shim can be deleted.
    pub fn load(path: &Path) -> Index {
        match Index::try_load(path) {
            Ok(ix) => ix,
            Err(e) => {
                log_line(format_args!(
                    "cannot load cards jsonl.gz at {}: {e}",
                    path.display()
                ));
                load_fail_fast(&format!(
                    "cannot load cards jsonl.gz at {}: {e}",
                    path.display()
                ));
            }
        }
    }

    /// Streaming build proper; `Err` carries the open/gzip/stream IO failure
    /// for the caller to decide how to fail (see [`Index::load`]).
    pub fn try_load(path: &Path) -> Result<Index, std::io::Error> {
        let t0 = Instant::now();
        let file = File::open(path)?;
        let dec = GzDecoder::new(file);
        let mut reader = BufReader::with_capacity(1 << 20, dec);

        let mut ix = Index::blank();
        let mut intern_table: HashMap<Box<str>, u32> = HashMap::with_capacity(300_000);
        // Bind the per-card targets individually so their field borrows stay
        // disjoint while the interner borrows `strings`.
        let strings = &mut ix.strings;
        let id_map = &mut ix.id_map;
        let jsons = &mut ix.jsons;
        let cards = &mut ix.cards;
        let name_lc = &mut ix.name_lc;
        let name_text = &mut ix.name_text;
        let type_lc = &mut ix.type_lc;
        let oracle_lc = &mut ix.oracle_lc;
        let otext_lc = &mut ix.otext_lc;
        let cost_all = &mut ix.cost_all;
        let artist_lc = &mut ix.artist_lc;
        let set_name_lc = &mut ix.set_name_lc;
        let mana_norm = &mut ix.mana_norm;
        let pip = &mut ix.pip;

        let mut parse_dur = Duration::ZERO;
        let mut source_bytes = 0u64;
        loop {
            let chunk = read_chunk(&mut reader)?;
            source_bytes += chunk.bytes;
            let tp = Instant::now();
            let parsed: Vec<RawC> = chunk
                .lines
                .par_iter()
                .map(String::as_str)
                .filter_map(parse_line)
                .collect();
            parse_dur += tp.elapsed();
            // intern each parsed chunk immediately: the build never holds
            // more than one chunk of parse intermediates (streaming build).
            for r in &parsed {
                let idx = cards.len() as u32;
                let (c, j) = append_card(
                    idx,
                    id_map,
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
                    &mut intern_table,
                    strings,
                    r,
                );
                cards.push(c);
                jsons.push(j);
            }
            drop(parsed);
            if chunk.eof {
                break;
            }
        }
        drop((strings, id_map, jsons, cards));
        ix.source_bytes = source_bytes;
        let parse_ms = parse_dur.as_millis();
        // capacities above were a size guess (the card count is unknown
        // until the stream ends): release the slack. The parse intermediates
        // were the build's largest transient (~250 MB): freed per chunk.
        ix.shrink_build_capacity();

        ix.build_oracle_table();
        ix.build_oracle_aggregates();
        let toks = build_token_indexes(&ix.cards, &ix.strings);
        ix.name_tokens = toks.name;
        ix.text_tokens = toks.text;
        ix.otext_tokens = toks.otext;
        ix.type_tokens = toks.r#type;
        ix.keyword_tokens = toks.keyword;
        ix.keyword_phrase = toks.keyword_phrase;
        ix.kw_enum = ix.keyword_phrase.keys().map(|k| k.to_string()).collect();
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

/// Diverging fail-fast for the deprecated [`Index::load`] shim only.
///
/// Must be a *panic*, never `std::process::exit`: the in-process server
/// rebuild path (scrybox-server/src/lsf.rs) wraps `boot::load_index` in
/// `catch_unwind` so corrupt bulk data fails that build while the previous
/// index keeps serving; an exit would take the whole server down. Delete
/// together with `Index::load` once boot.rs uses `Index::try_load(..)?`.
// INFALLIBLE: only called after an io::Error is logged; diverges by design.
#[expect(clippy::panic, reason = "catchable fail-fast shim for boot lane")]
fn load_fail_fast(msg: &str) -> ! {
    panic!("{msg}");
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

/// Today as YYYYMMDD (for released:>now / date>now), captured at load.
fn today_ymd() -> u32 {
    let days = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(20_000);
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
        Index {
            cards: Vec::with_capacity(CARD_CAP_GUESS),
            strings: crate::store::StrArena::with_capacity(900_000, 64 << 20),
            jsons: crate::store::JsonStore::with_capacity(CARD_CAP_GUESS),
            id_map: crate::store::IdMap::default(),
            name_lc: Vec::with_capacity(CARD_CAP_GUESS),
            name_text: Vec::with_capacity(CARD_CAP_GUESS),
            type_lc: Vec::with_capacity(CARD_CAP_GUESS),
            oracle_lc: Vec::with_capacity(CARD_CAP_GUESS),
            otext_lc: Vec::with_capacity(CARD_CAP_GUESS),
            cost_all: Vec::with_capacity(CARD_CAP_GUESS),
            artist_lc: Vec::with_capacity(CARD_CAP_GUESS),
            set_name_lc: Vec::with_capacity(CARD_CAP_GUESS),
            mana_norm: Vec::with_capacity(CARD_CAP_GUESS),
            pip: Vec::with_capacity(CARD_CAP_GUESS),
            name_tokens: HashMap::new(),
            type_tokens: HashMap::new(),
            text_tokens: HashMap::new(),
            otext_tokens: HashMap::new(),
            keyword_tokens: HashMap::new(),
            keyword_phrase: HashMap::new(),
            kw_enum: HashSet::new(),
            prefix: Vec::with_capacity(CARD_CAP_GUESS),
            color_bits: Default::default(),
            color_incl: Default::default(),
            ci_bits: Default::default(),
            subsets: Default::default(),
            exacts: Default::default(),
            ci_subsets: Default::default(),
            ci_exacts: Default::default(),
            rarity_idx: Default::default(),
            set_idx: HashMap::new(),
            layout_idx: HashMap::new(),
            name_tok_list: Vec::new(),
            name_tok_buckets: HashMap::new(),
            type_tok_list: Vec::new(),
            type_tok_buckets: HashMap::new(),
            format_legal: Default::default(),
            format_banned: Default::default(),
            format_restricted: Default::default(),
            oracle_stats: Vec::new(),
            oracle_prints: Vec::new(),
            in_sets: HashMap::new(),
            in_set_types: HashMap::new(),
            in_games: HashMap::new(),
            in_langs: HashMap::new(),
            oracle_lang_idx: HashMap::new(),
            in_rarities: HashMap::new(),
            settype_idx: HashMap::new(),
            border_idx: HashMap::new(),
            frame_idx: HashMap::new(),
            games_idx: HashMap::new(),
            stamp_idx: HashMap::new(),
            ffx_idx: HashMap::new(),
            ptype_idx: HashMap::new(),
            lang_idx: HashMap::new(),
            block_idx: HashMap::new(),
            block_setname: HashMap::new(),
            group_idx: HashMap::new(),
            land_cycles: HashMap::new(),
            today: today_ymd(),
            card_oracle: Vec::with_capacity(CARD_CAP_GUESS),
            oracle_id_off: Vec::with_capacity(40_000),
            oracle_vis: Vec::with_capacity(40_000),
            oracle_ci: Vec::new(),
            oracle_id_vis: Vec::new(),
            id_vis_bits: RoaringBitmap::new(),
            oracle_intern: HashMap::with_capacity(40_000),
            side: Default::default(),
            otags: Vec::new(),
            otag_slug: HashMap::new(),
            otag_alias: HashMap::new(),
            otag_ready: false,
            orders: Orders {
                name: vec![],
                cmc: vec![],
                rarity: vec![],
                set: vec![],
                released: vec![],
            },
            sets: Vec::new(),
            set_detail_json: HashMap::new(),
            universe: RoaringBitmap::new(),
            build_ms: 0,
            source_bytes: 0,
        }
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

    /// 2.5 oracle table: intern oracle_ids to dense rows, compute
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
            let row = match self.oracle_intern.get(&self.strings[oid as usize]) {
                Some(&r) => r,
                None => {
                    let r = self.oracle_id_off.len() as u32;
                    self.oracle_id_off.push(oid);
                    self.oracle_intern
                        .insert(Box::<str>::from(&self.strings[oid as usize]), r);
                    oracle_flags.push(0);
                    r
                }
            };
            let f = &mut oracle_flags[row as usize];
            if *f & 1 == 0 && otag_good_set_type(&self.strings[st as usize]) {
                *f |= 1;
            }
            if *f & 2 == 0 && otag_good_layout(&self.strings[lay as usize]) {
                *f |= 2;
            }
            if *f & 4 == 0 && otag_good_set_code(&self.strings[set as usize]) {
                *f |= 4;
            }
            if *f & 8 == 0 && id_good_set_type(&self.strings[st as usize]) {
                *f |= 8;
            }
            if *f & 16 == 0 && id_good_layout(&self.strings[lay as usize]) {
                *f |= 16;
            }
            self.card_oracle.push(row);
        }
        self.oracle_vis = oracle_flags.iter().map(|f| f & 7 == 7).collect();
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
            .map(|f| f & 7 == 7 && f & 24 == 24)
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
        for (i, c) in self.cards.iter().enumerate() {
            let r = self.card_oracle[i];
            index_oracle_membership(
                &self.strings[c.set as usize],
                &self.strings[c.set_type as usize],
                &self.strings[c.lang as usize],
                c,
                r,
                &mut self.in_sets,
                &mut self.in_set_types,
                &mut self.in_langs,
                &mut self.in_rarities,
                &mut self.in_games,
            );
        }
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
    /// earns NEW_PREVIEW when it is a preview print.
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

    /// 7. per-set aggregation for /api/sets — computed ONCE at startup,
    /// cached. Scryfall's /sets default view includes token sets (its type
    /// dropdown lists Token and /sets?type=token is a subset of the 1072
    /// shown), while asset / stock / gallery sets are hidden entirely.
    fn build_set_rows(&mut self) {
        let mut map: HashMap<u32, usize> = HashMap::with_capacity(1200);
        let mut sets: Vec<SetEntry> = Vec::with_capacity(1200);
        for c in self.cards.iter() {
            if self.strings[c.set as usize].is_empty() {
                continue;
            }
            if matches!(
                &self.strings[c.set_type as usize],
                "asset" | "stock" | "gallery"
            ) {
                continue;
            }
            let idx = match map.get(&c.set) {
                Some(&i) => i,
                None => {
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
                }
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

/// Intern + build one parsed record: the `Card` row, its lowercased mirror
/// offsets and the pre-serialized compact JSON (served verbatim). The
/// caller pushes the results; the &mut params are the interning side-tables
/// the lowercased mirrors land in.
#[expect(clippy::too_many_arguments, reason = "disjoint borrow targets")]
fn append_card(
    idx: u32,
    id_map: &mut crate::store::IdMap,
    name_lc: &mut Vec<u32>,
    name_text: &mut Vec<u32>,
    type_lc: &mut Vec<u32>,
    oracle_lc: &mut Vec<u32>,
    otext_lc: &mut Vec<u32>,
    cost_all: &mut Vec<u32>,
    artist_lc: &mut Vec<u32>,
    set_name_lc: &mut Vec<u32>,
    mana_norm: &mut Vec<u32>,
    pip: &mut Vec<u32>,
    intern_table: &mut HashMap<Box<str>, u32>,
    arena: &mut crate::store::StrArena,
    r: &RawC,
) -> (Card, String) {
    let mut s = |v: &str| -> u32 {
        if let Some(&o) = intern_table.get(v) {
            return o;
        }
        let off = arena.push(v);
        intern_table.insert(v.into(), off);
        off
    };
    let c = Card {
        id: s(&r.id),
        oracle_id: s(&r.oracle_id),
        name: s(&r.name),
        set: s(&r.set),
        set_name: s(&r.set_name),
        set_type: s(&r.set_type),
        collector_number: s(&r.collector_number),
        cn_key: s(&r.cn_key),
        type_line: s(&r.type_line),
        mana_cost: s(&r.mana_cost),
        oracle_text: s(&r.oracle_text),
        artist: s(&r.artist),
        keywords: s(&r.keywords_joined),
        layout: s(&r.layout),
        image_small: s(&r.img_small),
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
        lang: s(&r.lang),
        flavor: s(&r.flavor),
        watermark: s(&r.watermark),
        illustration: s(&r.illustration),
        ptypes: s(&r.ptypes),
        stamp: r.stamp,
        border: r.border,
        frame: r.frame,
        games: r.games,
        finishes: r.finishes,
        produced: r.produced,
        ffx: r.ffx,
        new_flags: 0,
    };
    id_map.insert(r.id.as_str(), idx);

    name_lc.push(s(&r.name.to_lowercase()));
    name_text.push(s(&r.name_text));
    type_lc.push(s(&r.type_line.to_lowercase()));
    oracle_lc.push(s(&r.oracle_text.to_lowercase()));
    otext_lc.push(s(&strip_paren_text(&r.oracle_text).to_lowercase()));
    cost_all.push(s(&r.mana_cost_all));
    artist_lc.push(s(&r.artist.to_lowercase()));
    set_name_lc.push(s(&r.set_name.to_lowercase()));
    mana_norm.push(s(&r.mana_cost.replace(['{', '}'], "").to_lowercase()));
    pip.push(pip_pack(&r.mana_cost));

    let j = card_json(r);
    (c, j)
}

/// Oracle-row "ever in:" membership indexes for one printing.
#[expect(clippy::too_many_arguments, reason = "five disjoint target maps")]
fn index_oracle_membership(
    set: &str,
    set_type: &str,
    lang: &str,
    c: &Card,
    row: u32,
    in_sets: &mut HashMap<Box<str>, RoaringBitmap>,
    in_set_types: &mut HashMap<Box<str>, RoaringBitmap>,
    in_langs: &mut HashMap<Box<str>, RoaringBitmap>,
    in_rarities: &mut HashMap<Box<str>, RoaringBitmap>,
    in_games: &mut HashMap<Box<str>, RoaringBitmap>,
) {
    in_sets.entry(set.into()).or_default().insert(row);
    in_set_types.entry(set_type.into()).or_default().insert(row);
    in_langs.entry(lang.into()).or_default().insert(row);
    in_rarities
        .entry(str_of_rarity(c.rarity).into())
        .or_default()
        .insert(row);
    for (bit, name) in [(G_PAPER, "paper"), (G_MTGO, "mtgo"), (G_ARENA, "arena")] {
        if c.games & bit != 0 {
            in_games.entry(name.into()).or_default().insert(row);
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
            let stripped = strip_paren_text(&r.oracle_text);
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

/// Pre-serialized compact JSON for one printing (served verbatim).
fn card_json(r: &RawC) -> String {
    let mut j = String::with_capacity(1024);
    j.push_str("{\"id\":");
    push_json_str(&mut j, &r.id);
    j.push_str(",\"oracle_id\":");
    push_json_str(&mut j, &r.oracle_id);
    j.push_str(",\"name\":");
    push_json_str(&mut j, &r.name);
    j.push_str(",\"set\":");
    push_json_str(&mut j, &r.set);
    j.push_str(",\"set_name\":");
    push_json_str(&mut j, &r.set_name);
    j.push_str(",\"collector_number\":");
    push_json_str(&mut j, &r.collector_number);
    j.push_str(",\"type_line\":");
    push_json_str(&mut j, &r.type_line);
    j.push_str(",\"mana_cost\":");
    push_json_str(&mut j, &r.mana_cost);
    j.push_str(",\"cmc\":");
    j.push_str(&if r.cmc.is_nan() {
        "null".into()
    } else {
        fmt_f32(r.cmc)
    });
    push_colour_array(&mut j, ",\"colors\":[", r.colors);
    push_colour_array(&mut j, ",\"color_identity\":[", r.ci);
    j.push_str(",\"rarity\":");
    push_json_str(&mut j, str_of_rarity(r.rarity));
    j.push_str(",\"oracle_text\":");
    push_json_str(&mut j, &r.oracle_text);
    j.push_str(",\"keywords\":[");
    let mut first = true;
    for kw in r.keywords_joined.split(' ') {
        if !kw.is_empty() {
            if !first {
                j.push(',');
            }
            first = false;
            push_json_str(&mut j, kw);
        }
    }
    j.push_str("],\"power\":");
    j.push_str(&pt_json(r.power));
    j.push_str(",\"toughness\":");
    j.push_str(&pt_json(r.toughness));
    j.push_str(",\"loyalty\":");
    j.push_str(&loyalty_json(r.loyalty));
    j.push_str(",\"layout\":");
    push_json_str(&mut j, &r.layout);
    j.push_str(",\"image_uris\":{\"small\":");
    push_json_str(&mut j, &r.img_small);
    j.push_str(",\"normal\":");
    push_json_str(&mut j, &r.img_normal);
    j.push_str("}");
    // flat fields the frontend reads directly
    j.push_str(",\"image_url\":");
    push_json_str(&mut j, &r.img_normal);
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
    j.push_str(",\"scryfall_uri\":");
    push_json_str(&mut j, &r.uri);
    j.push_str(",\"artist\":");
    push_json_str(&mut j, &r.artist);
    j.push_str(",\"released_at\":");
    j.push_str(&released_at_json(r.released));
    j.push_str(",\"legalities\":{");
    for (fi, f) in FORMATS.iter().enumerate() {
        if fi > 0 {
            j.push(',');
        }
        push_json_str(&mut j, f);
        j.push(':');
        match ((r.legal >> (fi as u32 * 2)) & 3) as u32 {
            L_LEGAL => j.push_str("\"legal\""),
            L_BANNED => j.push_str("\"banned\""),
            L_RESTRICTED => j.push_str("\"restricted\""),
            _ => j.push_str("\"not_legal\""),
        }
    }
    j.push_str("}}");
    j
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

/// P/T rendering: null when absent, quoted '*' wildcard, else quoted number.
fn pt_json(v: f32) -> String {
    if v.is_nan() {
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
