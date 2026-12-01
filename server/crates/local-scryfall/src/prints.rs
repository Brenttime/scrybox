//! Parity w6a: `all_cards` per-printing side index.
//!
//! The main index is built from the `default_cards` bulk (~119k printings).
//! Variant prints (`variation:true`), promo finishes, etched/foil price rows,
//! foreign-language prints and `rarity:timeshifted` special drops exist ONLY
//! in the `all_cards` bulk (~550k rows, every card in every language). This
//! module loads that bulk as a compact side index: one [`PrintRec`] per
//! printing, bucketed under the MAIN index's dense oracle rows (printings
//! whose oracle id is absent from the default-cards oracle table are dropped —
//! the visibility gate on RESULTS stays default-cards: a query can only ever
//! return cards that are in the visible pool; the side records let
//! price/cn/artist/rarity/finish predicates quantify over the oracle's FULL
//! printing universe).
//!
//! Memory: `PrintRec` is a 48-byte POD (f32 prices, interned string
//! offsets); ~550k records ≈ 27 MB + interned strings — negligible against
//! the 597 MB baseline index. Because gz-parsing `all_cards` costs ~2 minutes
//! of startup, the built table is also cached as a raw binary (`*.sideidx`)
//! keyed to the source size+mtime and reloaded in milliseconds.

use crate::index::{Index, FFX_LIST};
use flate2::read::GzDecoder;
use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::time::Instant;

/// Emit one boot-progress line to stderr, matching the sidecar's
/// `main.rs` output byte-for-byte. Deliberately not `tracing`: this crate's
/// Cargo.toml sits outside the lane's editable set (an out-of-lane sweep
/// reverted the tracing dep once and broke the build), and the standalone bin
/// has no subscriber anyway, so `tracing::info!` would render nothing there.
/// Same approach as `boot::log_line`.
fn log_line(args: std::fmt::Arguments<'_>) {
    use std::io::Write;
    // Best-effort: a failed stderr write during boot must not abort startup.
    std::io::stderr()
        .lock()
        .write_all(format!("{args}\n").as_bytes())
        .ok();
}

/// Side price field order (DIFFERENT from `Card::prices` which lacks
/// `usd_etched` and orders tix before eur): 0 usd, 1 `usd_foil`, 2
/// `usd_etched`, 3 eur, 4 `eur_foil`, 5 tix.
pub const SP_USD: usize = 0;
pub const SP_USD_FOIL: usize = 1;
pub const SP_USD_ETCHED: usize = 2;
pub const SP_EUR: usize = 3;
pub const SP_EUR_FOIL: usize = 4;
pub const SP_TIX: usize = 5;

/// `PrintRec.flags` bits.
pub const SR_PROMO: u8 = 1;
/// `"variation":true` — variant sheets are excluded from upstream's default
/// search pool (they do not feed `cn:` quantifiers there).
pub const SR_VARIATION: u8 = 2;
/// `layout == "token"`
pub const SR_TOKEN: u8 = 4;
/// `lang != "en"` — foreign printings stay out of the default search universe.
pub const SR_NONEN: u8 = 8;
/// Parity w7 (borrow A1): `preview:true` on this printing. Upstream hides
/// printings whose release date is still in the future AND carry the preview
/// flag from `date:`/`year:` quantification (and the pool gate is silent about
/// them for everything else).
pub const SR_PREV: u8 = 16;
/// Parity w7 (borrow A5): printing's set code is in the default-pool hidden
/// set list (`index::is_hidden_set_code`). Side prints matching a cn: numeric
/// range only count when they pass the same hidden set/`set_type` gate the
/// default-cards leg applies (w7 replay cn>100 23,208 vs 23,492).
pub const SR_HIDSET: u8 = 32;
/// Parity w7 (borrow A5): `set_type` ∈ `OTAG_HIDDEN_SET_TYPES` ∪ `ID_EXTRA_*`.
pub const SR_HIDST: u8 = 64;
/// Parity w7 (borrow A4): `layout == "modal_dfc"` on this printing. Feeds the
/// print-count mode of LAYOUT-level negatives (`-is:mdfc`): upstream answers
/// with DISTINCT ORACLES over the UNGATED allprints table (38,951 vs 38,899
/// golden) — oracles having zero `modal_dfc` printings anywhere.
pub const SR_MDFC: u8 = 128;

/// w6a calibration finding: the side-index price FALLBACK for usd/eur/foil
/// comparisons systematically overshoots upstream. Upstream prices the
/// DISPLAYED printing — which is exactly the default-cards row the slim dump
/// already carries — so the w5 own-row model sat within 1% (CLOSE) on every
/// battery price row, while ∃-over-all-printings added 1–7% false matches
/// (`usd>1` 11287→11258 vs 11173; `frame:2015` `usd>1` +526; `tix>1` 3207
/// vs 260 — MTGO prints share oracles with paper ones). Per the wave brief
/// ("family regresses >2 rows and unfixed in 2 builds → gate behind a flag
/// off + document"), the fallback stays behind `SCRYFALL_SIDE_PRICES=1`.
/// `usd_etched` (kind 5) is exempt: the slim dump has no such slot, so it can
/// ONLY resolve through the side index (no baseline to regress).
pub fn side_prices_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("SCRYFALL_SIDE_PRICES").is_ok_and(|v| v == "1"))
}

/// One compact record per printing from the `all_cards` bulk, including
/// gated/hidden/variant/foreign prints. All offsets index the `SideIdx`
/// tables.
#[derive(Clone, Copy, Default)]
pub struct PrintRec {
    /// usd, `usd_foil`, `usd_etched`, eur, `eur_foil`, tix (NAN = absent).
    pub prices: [f32; 6],
    /// raw `collector_number` string offset (`SideIdx::strings`).
    pub cn: u32,
    /// numeric prefix (`u32::MAX` when alpha-only), same parse as `Card::cn_val`.
    pub cn_val: u32,
    /// lowercased artist string offset (`SideIdx::strings`).
    pub artist: u32,
    /// `frame_effects` bitset over `index::FFX_LIST`.
    pub ffx: u32,
    /// index into `SideIdx::langs`.
    pub lang: u8,
    /// `FIN_NONFOIL`|`FIN_FOIL`|`FIN_ETCHED` bitset (`index.rs` constants).
    pub finishes: u8,
    /// rarity rank (`index::rarity_rank`; `RARITY_OTHER` = 7).
    pub rarity: u8,
    /// border code (`index::BD_*`).
    pub border: u8,
    /// SR_* flags (promo, variation, token, nonen, prev, hidset, hidst, mdfc).
    pub flags: u8,
    /// Parity w7 (borrow A1): `released_at` as YYYYMMDD, 0 = absent. Feeds the
    /// ∃-over-prints `date:`/`year:` model (pool-gated, preview && future rows
    /// excluded — see eval's `NumField::Date`/`Year` arm).
    pub released: u32,
}

/// The side index, hanging off `Index::side`. `start`/`prints` give the
/// printings of oracle row `r` as `prints[start[r]..start[r+1]]`; the
/// `*_or` vectors are per-oracle OR-reductions for the cheap existential
/// predicates (`has:foil`/etched, `rarity:timeshifted`).
#[derive(Default)]
pub struct SideIdx {
    pub loaded: bool,
    pub prints: Vec<PrintRec>,
    pub start: Vec<u32>,
    pub strings: Vec<Box<str>>,
    pub langs: Vec<Box<str>>,
    /// OR of `PrintRec::finishes` across the oracle's printings.
    pub fin_or: Vec<u8>,
    /// bit r set ⟺ the oracle has a printing of rarity r (r < 8).
    pub rar_or: Vec<u8>,
    /// 1 ⟺ the oracle has a promo printing.
    pub promo_or: Vec<u8>,
    /// 1 ⟺ the oracle has an `art_series` printing (`has:artseries` — those
    /// rows are default-cards-omitted; golden upstream 2,352).
    pub art_or: Vec<u8>,
    /// Parity w7 (borrow A4): 1 ⟺ the oracle has a `modal_dfc` printing (any
    /// printing in the ungated allprints table — incl. token/hidden/foreign
    /// rows). Drives `-is:mdfc` print-count mode.
    pub mdfc_or: Vec<u8>,
}

/// Side printings of the oracle that card `card` belongs to (empty when the
/// side index is not loaded — every repointed predicate degrades exactly to
/// its baseline behaviour then).
#[inline]
pub fn recs(ix: &Index, card: u32) -> &[PrintRec] {
    let s = &ix.side;
    if !s.loaded {
        return &[];
    }
    let r = ix.card_oracle[card as usize] as usize;
    if r + 1 >= s.start.len() {
        return &[];
    }
    &s.prints[s.start[r] as usize..s.start[r + 1] as usize]
}

/// Effective price of a side print for comparison field `kind` (0 usd,
/// 1 `usd_foil`, 2 tix, 3 eur, 4 `eur_foil` — the NumField/PriceExists kind
/// order). Mirrors the Card-side fallbacks in `eval::num_field`: usd falls
/// back to `usd_foil` then `usd_etched`, eur to `eur_foil`; NAN never matches.
#[inline]
pub fn eff_price(p: &PrintRec, kind: u8) -> f32 {
    match kind {
        0 => {
            let a = p.prices[SP_USD];
            if !a.is_nan() {
                return a;
            }
            let b = p.prices[SP_USD_FOIL];
            if !b.is_nan() {
                return b;
            }
            p.prices[SP_USD_ETCHED]
        }
        1 => p.prices[SP_USD_FOIL],
        2 => p.prices[SP_TIX],
        3 => {
            let a = p.prices[SP_EUR];
            if !a.is_nan() {
                return a;
            }
            p.prices[SP_EUR_FOIL]
        }
        4 => p.prices[SP_EUR_FOIL],
        5 => p.prices[SP_USD_ETCHED],
        _ => f32::NAN,
    }
}

// ---------------------------------------------------------------- parsing --

struct RawSide {
    row: u32,
    prices: [f32; 6],
    cn: String,
    artist: String,
    lang: String,
    ffx: u32,
    finishes: u8,
    rarity: u8,
    border: u8,
    flags: u8,
    released: u32,
    art_series: bool,
}

/// "2026-01-01" -> 20260101 (0 on absent/malformed) — w7 side `released_at`.
fn parse_ymd(s: &str) -> u32 {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return 0;
    }
    let d = |i: usize| -> Option<u32> {
        if b[i].is_ascii_digit() && b[i + 1].is_ascii_digit() {
            Some(u32::from(b[i] - b'0') * 10 + u32::from(b[i + 1] - b'0'))
        } else {
            None
        }
    };
    match (d(0), d(2), d(5), d(8)) {
        (Some(y0), Some(y1), Some(m), Some(dd)) => Some((y0 * 100 + y1) * 10000 + m * 100 + dd),
        _ => None,
    }
    .unwrap_or(0)
}

fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn price_value(pr: &Value, key: &str) -> Option<f32> {
    match pr.get(key) {
        Some(Value::String(s)) => s.parse::<f32>().ok(),
        Some(Value::Number(n)) => n.as_f64().map(|x| x as f32),
        _ => None,
    }
}

/// The six price slots in [`SP_USD`]..=[`SP_TIX`] order (NAN = absent).
fn parse_prices(v: &Value) -> [f32; 6] {
    let mut prices = [f32::NAN; 6];
    let Some(pr) = v.get("prices") else {
        return prices;
    };
    for (i, k) in ["usd", "usd_foil", "usd_etched", "eur", "eur_foil", "tix"]
        .iter()
        .enumerate()
    {
        if let Some(x) = price_value(pr, k) {
            prices[i] = x;
        }
    }
    prices
}

/// FIN_* bitset from the nonfoil/foil booleans plus the finishes array.
fn parse_finishes(v: &Value) -> u8 {
    let mut finishes = 0u8;
    if v.get("nonfoil").and_then(Value::as_bool).unwrap_or(false) {
        finishes |= crate::index::FIN_NONFOIL;
    }
    if v.get("foil").and_then(Value::as_bool).unwrap_or(false) {
        finishes |= crate::index::FIN_FOIL;
    }
    if let Some(a) = v.get("finishes").and_then(Value::as_array) {
        for x in a {
            match x.as_str().unwrap_or("") {
                "etched" => finishes |= crate::index::FIN_ETCHED,
                "foil" => finishes |= crate::index::FIN_FOIL,
                "nonfoil" => finishes |= crate::index::FIN_NONFOIL,
                _ => {}
            }
        }
    }
    finishes
}

/// `frame_effects` bitset over `index::FFX_LIST`.
fn parse_ffx(v: &Value) -> u32 {
    let mut ffx = 0u32;
    if let Some(a) = v.get("frame_effects").and_then(Value::as_array) {
        for x in a {
            if let Some(t) = x.as_str() {
                if let Some(p) = FFX_LIST.iter().position(|e| *e == t) {
                    ffx |= 1u32 << p;
                }
            }
        }
    }
    ffx
}

fn border_code(name: &str) -> u8 {
    match name {
        "white" => crate::index::BD_WHITE,
        "silver" => crate::index::BD_SILVER,
        "gold" => crate::index::BD_GOLD,
        "borderless" => crate::index::BD_BORDERLESS,
        "yellow" => crate::index::BD_YELLOW,
        _ => crate::index::BD_BLACK,
    }
}

/// SR_* flags except `SR_NONEN` (the lang handling sets that one where the
/// language string is normalised).
fn base_flags(v: &Value, layout: &str) -> u8 {
    let mut flags = 0u8;
    if v.get("promo").and_then(Value::as_bool).unwrap_or(false) {
        flags |= SR_PROMO;
    }
    if v.get("variation").and_then(Value::as_bool).unwrap_or(false) {
        flags |= SR_VARIATION;
    }
    if layout == "token" {
        flags |= SR_TOKEN;
    }
    // w7 (borrow A1): bulk 'preview' is an object on previewed prints —
    // see index::json_is_preview (as_bool alone missed every one).
    if crate::index::json_is_preview(v.get("preview")) {
        flags |= SR_PREV;
    }
    // w7 (borrow A5): hidden set / hidden set_type on this printing — the
    // same row gate the default-cards leg applies (index lists).
    if crate::index::is_pool_hidden_set(str_of(v, "set")) {
        flags |= SR_HIDSET;
    }
    if crate::index::is_hidden_set_type(str_of(v, "set_type")) {
        flags |= SR_HIDST;
    }
    // w7 (borrow A4): modal_dfc printings feed the -is:mdfc oracle reduction.
    if layout == "modal_dfc" {
        flags |= SR_MDFC;
    }
    flags
}

fn parse_side_line(line: &str, intern: &HashMap<Box<str>, u32>) -> Option<RawSide> {
    let v: Value = serde_json::from_str(line).ok()?;
    let oid = v.get("oracle_id").and_then(Value::as_str).unwrap_or("");
    // Visibility gate on RESULTS stays default-cards: printings whose oracle
    // never appears in the visible pool can't surface, drop them early.
    let row = *intern.get(oid)?;

    let layout = str_of(&v, "layout");
    let mut lang = str_of(&v, "lang").to_lowercase();
    if lang.is_empty() {
        lang = "en".to_string();
    }
    let mut flags = base_flags(&v, layout);
    if lang != "en" {
        flags |= SR_NONEN;
    }

    Some(RawSide {
        row,
        prices: parse_prices(&v),
        cn: str_of(&v, "collector_number").to_string(),
        // stored accent-folded + lowercased: upstream artist: matching is
        // accent-insensitive and the side artist strings exist ONLY for that
        // comparison (see eval::fold_artist, Volkan Baǵa golden).
        artist: crate::eval::fold_artist(&str_of(&v, "artist").to_lowercase()),
        lang,
        ffx: parse_ffx(&v),
        finishes: parse_finishes(&v),
        rarity: crate::index::rarity_rank(str_of(&v, "rarity")),
        border: border_code(str_of(&v, "border_color")),
        flags,
        released: parse_ymd(str_of(&v, "released_at")),
        art_series: layout == "art_series",
    })
}

// -------------------------------------------------------------- the build --

/// Dedupe table for the cn/artist strings of the parsed bulk rows.
struct Interner<'a> {
    offsets: HashMap<&'a str, u32>,
    strings: Vec<Box<str>>,
}

impl<'a> Interner<'a> {
    fn with_capacity(cap: usize) -> Self {
        Self {
            offsets: HashMap::with_capacity(cap),
            strings: Vec::with_capacity(cap),
        }
    }

    /// Offset of `s` in the string table, appending it on first sight.
    fn intern(&mut self, s: &'a str) -> u32 {
        if let Some(&o) = self.offsets.get(s) {
            return o;
        }
        let o = self.strings.len() as u32;
        self.strings.push(s.into());
        self.offsets.insert(s, o);
        o
    }
}

/// Per-oracle OR-reductions accumulated while placing prints (see
/// [`SideIdx`]'s `*_or` fields).
struct OracleReductions {
    fin: Vec<u8>,
    rar: Vec<u8>,
    promo: Vec<u8>,
    art: Vec<u8>,
    mdfc: Vec<u8>,
}

impl OracleReductions {
    fn new(n_or: usize) -> Self {
        Self {
            fin: vec![0u8; n_or],
            rar: vec![0u8; n_or],
            promo: vec![0u8; n_or],
            art: vec![0u8; n_or],
            mdfc: vec![0u8; n_or],
        }
    }

    fn accumulate(&mut self, r: &RawSide) {
        self.fin[r.row as usize] |= r.finishes;
        if r.rarity < 8 {
            self.rar[r.row as usize] |= 1u8 << r.rarity;
        }
        if r.flags & SR_PROMO != 0 {
            self.promo[r.row as usize] = 1;
        }
        if r.art_series {
            self.art[r.row as usize] = 1;
        }
        if r.flags & SR_MDFC != 0 {
            self.mdfc[r.row as usize] = 1;
        }
    }
}

/// Language id for `lang`, appending it to `langs` on first sight.
/// The u8 cast deliberately wraps: at >=255 languages no further language is
/// registered and the wrapped count is returned, matching the original
/// saturating-at-255 behaviour (a language count can never exceed 255
/// distinct entries here in practice).
fn lang_code<'a>(
    langs: &mut Vec<Box<str>>,
    lang_int: &mut HashMap<&'a str, u8>,
    lang: &'a str,
) -> u8 {
    if let Some(&x) = lang_int.get(lang) {
        return x;
    }
    let x = langs.len() as u8;
    if x < 255 {
        langs.push(lang.into());
        lang_int.insert(lang, x);
    }
    x
}

/// Read up to `CHUNK` lines; the bool is true once EOF is reached.
fn read_chunk(
    reader: &mut BufReader<GzDecoder<File>>,
) -> Result<(Vec<String>, bool), std::io::Error> {
    let mut chunk: Vec<String> = Vec::with_capacity(4096);
    for _ in 0..4096 {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok((chunk, true));
        }
        if !line.trim_end().is_empty() {
            chunk.push(line);
        }
    }
    Ok((chunk, false))
}

/// Chunked parallel parse of the gz bulk (same shape as `index::load`).
fn parse_bulk(src: &Path, intern: &HashMap<Box<str>, u32>) -> Result<Vec<RawSide>, String> {
    use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
    let file = File::open(src).map_err(|e| format!("cannot open {}: {e}", src.display()))?;
    let dec = GzDecoder::new(file);
    let mut reader = BufReader::with_capacity(1 << 20, dec);
    let mut raws: Vec<RawSide> = Vec::with_capacity(600_000);
    loop {
        let (chunk, eof) = read_chunk(&mut reader).map_err(|e| format!("read error: {e}"))?;
        let parsed: Vec<RawSide> = chunk
            .par_iter()
            .filter_map(|l| parse_side_line(l, intern))
            .collect();
        raws.extend(parsed);
        if eof {
            break;
        }
    }
    Ok(raws)
}

/// Counting sort by oracle row → contiguous per-oracle ranges plus the
/// interned string tables and OR-reductions.
fn assemble(raws: Vec<RawSide>, n_or: usize) -> SideIdx {
    let mut cnt = vec![0u32; n_or];
    for r in &raws {
        cnt[r.row as usize] += 1;
    }
    let mut start = vec![0u32; n_or + 1];
    for (i, c) in cnt.iter().enumerate() {
        start[i + 1] = start[i] + c;
    }
    let mut pos = start[..n_or].to_vec();
    let mut prints = vec![PrintRec::default(); raws.len()];
    let mut reductions = OracleReductions::new(n_or);
    let mut interner = Interner::with_capacity(200_000);
    let mut langs: Vec<Box<str>> = Vec::new();
    let mut lang_int: HashMap<&str, u8> = HashMap::new();
    for r in &raws {
        // raws order matters for stable cn/artist intern; keep index-stable
        let cn = interner.intern(&r.cn);
        let artist = interner.intern(&r.artist);
        let lg = lang_code(&mut langs, &mut lang_int, &r.lang);
        let slot = &mut pos[r.row as usize];
        prints[*slot as usize] = PrintRec {
            prices: r.prices,
            cn,
            cn_val: crate::index::parse_cn(&r.cn),
            artist,
            ffx: r.ffx,
            lang: lg,
            finishes: r.finishes,
            rarity: r.rarity,
            border: r.border,
            flags: r.flags,
            released: r.released,
        };
        *slot += 1;
        reductions.accumulate(r);
    }
    let strings = interner.strings;
    drop(raws);
    SideIdx {
        loaded: true,
        prints,
        start,
        strings,
        langs,
        fin_or: reductions.fin,
        rar_or: reductions.rar,
        promo_or: reductions.promo,
        art_or: reductions.art,
        mdfc_or: reductions.mdfc,
    }
}

/// Load `all_cards.jsonl.gz` into `ix.side`. Returns true on success.
pub fn load_side_gz(ix: &mut Index, src: &Path) -> bool {
    let t0 = Instant::now();
    let raws = match parse_bulk(src, &ix.oracle_intern) {
        Ok(r) => r,
        Err(reason) => {
            log_line(format_args!("side index: {reason}"));
            return false;
        }
    };
    let n_or = ix.oracle_id_off.len();
    ix.side = assemble(raws, n_or);
    log_line(format_args!(
        "side index: {} printings over {} oracles in {} ms ({} strings)",
        ix.side.prints.len(),
        n_or,
        t0.elapsed().as_millis(),
        ix.side.strings.len(),
    ));
    true
}

// ----------------------------------------------------------------- cache --
// Raw little-endian dump of the built table; keyed to the gz size+mtime so a
// refreshed bulk automatically invalidates it.

const CACHE_MAGIC: &[u8; 8] = b"SPSIDE05";

/// (len, mtime-secs) validity stamp of the bulk file; None when stat fails.
fn file_stamp(src: &Path) -> Option<(u64, u64)> {
    let md = src.metadata().ok()?;
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    Some((md.len(), mtime))
}

fn put_u32(b: &mut Vec<u8>, x: u32) {
    b.extend_from_slice(&x.to_le_bytes());
}
fn put_str(b: &mut Vec<u8>, s: &str) {
    put_u32(b, s.len() as u32);
    b.extend_from_slice(s.as_bytes());
}
fn get_u32(bytes: &[u8], cursor: &mut usize) -> u32 {
    // INFALLIBLE: a 4-byte slice always converts to [u8; 4].
    let x = u32::from_le_bytes(
        bytes[*cursor..*cursor + 4]
            .try_into()
            .expect("4-byte slice"),
    );
    *cursor += 4;
    x
}
fn get_str(bytes: &[u8], cursor: &mut usize) -> String {
    let n = get_u32(bytes, cursor) as usize;
    let s = String::from_utf8_lossy(&bytes[*cursor..*cursor + n]).into_owned();
    *cursor += n;
    s
}

fn write_strings(b: &mut Vec<u8>, table: &[Box<str>]) {
    put_u32(b, table.len() as u32);
    for s in table {
        put_str(b, s);
    }
}

fn write_print(b: &mut Vec<u8>, p: &PrintRec) {
    for price in &p.prices {
        b.extend_from_slice(&price.to_le_bytes());
    }
    for field in [p.cn, p.cn_val, p.artist, p.ffx] {
        put_u32(b, field);
    }
    b.extend_from_slice(&[p.lang, p.finishes, p.rarity, p.border, p.flags]);
    put_u32(b, p.released);
}

pub fn write_side_cache(ix: &Index, cache: &Path, src: &Path) -> bool {
    let Some((len, mtime)) = file_stamp(src) else {
        return false;
    };
    let mut b: Vec<u8> = Vec::with_capacity(ix.side.prints.len() * 56 + 1024);
    b.extend_from_slice(CACHE_MAGIC);
    b.extend_from_slice(&len.to_le_bytes());
    b.extend_from_slice(&mtime.to_le_bytes());
    write_strings(&mut b, &ix.side.strings);
    write_strings(&mut b, &ix.side.langs);
    put_u32(&mut b, ix.side.start.len() as u32);
    for x in &ix.side.start {
        put_u32(&mut b, *x);
    }
    put_u32(&mut b, ix.side.prints.len() as u32);
    for p in &ix.side.prints {
        write_print(&mut b, p);
    }
    for table in [
        &ix.side.fin_or,
        &ix.side.rar_or,
        &ix.side.promo_or,
        &ix.side.art_or,
        &ix.side.mdfc_or,
    ] {
        put_u32(&mut b, table.len() as u32);
        b.extend_from_slice(table);
    }
    let staging = cache.with_extension("tmp");
    if File::create(&staging)
        .and_then(|mut f| f.write_all(&b))
        .is_err()
    {
        return false;
    }
    std::fs::rename(&staging, cache).is_ok()
}

fn read_string_table(bytes: &[u8], cursor: &mut usize) -> Vec<Box<str>> {
    let n = get_u32(bytes, cursor) as usize;
    let mut out: Vec<Box<str>> = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(get_str(bytes, cursor).into());
    }
    out
}

fn read_u32_table(bytes: &[u8], cursor: &mut usize) -> Vec<u32> {
    let n = get_u32(bytes, cursor) as usize;
    let mut out: Vec<u32> = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(get_u32(bytes, cursor));
    }
    out
}

fn read_u8_table(bytes: &[u8], cursor: &mut usize) -> Vec<u8> {
    let n = get_u32(bytes, cursor) as usize;
    let v = bytes[*cursor..*cursor + n].to_vec();
    *cursor += n;
    v
}

fn read_print_table(bytes: &[u8], cursor: &mut usize) -> Vec<PrintRec> {
    let n = get_u32(bytes, cursor) as usize;
    let mut prints: Vec<PrintRec> = Vec::with_capacity(n);
    for _ in 0..n {
        let mut prices = [f32::NAN; 6];
        for slot in &mut prices {
            // INFALLIBLE: a 4-byte slice always converts to [u8; 4].
            *slot = f32::from_le_bytes(
                bytes[*cursor..*cursor + 4]
                    .try_into()
                    .expect("4-byte slice"),
            );
            *cursor += 4;
        }
        let cn = get_u32(bytes, cursor);
        let cn_val = get_u32(bytes, cursor);
        let artist = get_u32(bytes, cursor);
        let ffx = get_u32(bytes, cursor);
        let (lang, finishes, rarity, border, flags) = (
            bytes[*cursor],
            bytes[*cursor + 1],
            bytes[*cursor + 2],
            bytes[*cursor + 3],
            bytes[*cursor + 4],
        );
        *cursor += 5;
        let released = get_u32(bytes, cursor);
        prints.push(PrintRec {
            prices,
            cn,
            cn_val,
            artist,
            ffx,
            lang,
            finishes,
            rarity,
            border,
            flags,
            released,
        });
    }
    prints
}

pub fn load_side_cache(ix: &mut Index, cache: &Path, src: &Path) -> bool {
    let Some((len, mtime)) = file_stamp(src) else {
        return false;
    };
    let Ok(mut file) = File::open(cache) else {
        return false;
    };
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() || bytes.len() < 24 || &bytes[..8] != CACHE_MAGIC {
        return false;
    }
    // INFALLIBLE: bytes.len() >= 24 checked above; 8-byte slices convert to [u8; 8].
    if u64::from_le_bytes(bytes[8..16].try_into().expect("8-byte slice")) != len
        || u64::from_le_bytes(bytes[16..24].try_into().expect("8-byte slice")) != mtime
    {
        log_line(format_args!(
            "side index: cache stale for {}",
            src.display()
        ));
        return false;
    }
    let t0 = Instant::now();
    let mut cursor = 24usize;
    let strings = read_string_table(&bytes, &mut cursor);
    let langs = read_string_table(&bytes, &mut cursor);
    let start = read_u32_table(&bytes, &mut cursor);
    let prints = read_print_table(&bytes, &mut cursor);
    let fin_or = read_u8_table(&bytes, &mut cursor);
    let rar_or = read_u8_table(&bytes, &mut cursor);
    let promo_or = read_u8_table(&bytes, &mut cursor);
    let art_or = read_u8_table(&bytes, &mut cursor);
    let mdfc_or = read_u8_table(&bytes, &mut cursor);
    ix.side = SideIdx {
        loaded: true,
        prints,
        start,
        strings,
        langs,
        fin_or,
        rar_or,
        promo_or,
        art_or,
        mdfc_or,
    };
    log_line(format_args!(
        "side index (cache): {} printings loaded in {} ms",
        ix.side.prints.len(),
        t0.elapsed().as_millis()
    ));
    true
}
