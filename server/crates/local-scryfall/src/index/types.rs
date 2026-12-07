//! POD records stored inside the [`Index`]: the per-printing [`Card`],
//! per-oracle [`OracleStats`], per-set [`SetEntry`], the ordering tables and
//! the [`OTag`] hierarchy node. Fixed layouts keep the hot scan loops tight.

use super::helpers::star_expr_num;
use serde_json::Value;

#[derive(Clone, Copy)]
#[repr(C)]
pub struct Card {
    // string-table offsets
    pub id: u32,
    pub oracle_id: u32,
    pub name: u32,
    pub set: u32,
    pub set_name: u32,
    pub set_type: u32,
    pub collector_number: u32,
    /// `collector_number` with trailing variant stars stripped; printings are
    /// counted per (set, `cn_key`) so foil/star twins share one print (proven
    /// against Scryfall: Embermage Goblin prints=1 despite cn "200" + "200★").
    pub cn_key: u32,
    pub type_line: u32,
    pub mana_cost: u32,
    pub oracle_text: u32,
    pub artist: u32,
    pub keywords: u32,
    pub layout: u32,
    pub image_small: u32,
    // image_normal / scryfall_uri are NOT interned: they are only ever
    // served inside the pre-serialized JSON body (~18 MB of unique URLs).
    pub cmc: f32,
    pub power: f32,     // NAN = absent, STAR = bare *, `1+*` = 1
    pub toughness: f32, // NAN = absent, STAR = bare *, `1+*` = 1
    pub loyalty: f32,   // NAN = absent
    pub colors: u8,     // bitmask W U B R G
    pub ci: u8,
    /// per-face colour masks, 5 bits/slot (slot0 = top/front), max 8 faces;
    /// drives any-face `c:` superset matching (see `Index::color_incl`).
    pub face_pack: u64,
    pub rarity: u8,
    /// Dense enum code for the card's `set_type` (see `set_type_code()`), for the
    /// query layer. Groundwork for Scryfall's default search hiding "extras"
    /// sets (token/asset/stock/etc). The readable string stays at `set_type`
    /// (string-table offset).
    pub set_type_code: u8,
    pub legal: u64, // 2 bits per FORMATS entry (23 formats -> needs u64)
    pub flags: u32,
    /// derived predicates (F2_*), computed at load time (see index constants).
    pub flags2: u64,
    /// bulk `reprint` flag for this printing.
    pub reprint: bool,
    /// print-level variant frame treatment (is:atypical / is:default; see
    /// `parse_line` note).
    pub atypical: bool,
    /// masterpiece-series printing (set_type/ffx/promo-type 'masterpiece').
    pub masterpiece: bool,
    pub cn_val: u32,   // numeric prefix of collector number
    pub released: u32, // YYYYMMDD, 0 = unknown
    /// prices: usd, `usd_foil`, tix, eur, `eur_foil` — NAN = absent.
    pub prices: [f32; 5],
    /// `edhrec_rank`; `u32::MAX` = absent.
    pub edhrec: u32,
    pub lang: u32,         // interned lowercase lang code
    pub flavor: u32,       // interned lowercased flavor text ("" when absent)
    pub watermark: u32,    // interned lowercase watermark ("" = none)
    pub illustration: u32, // interned illustration_id ("" = none)
    pub ptypes: u32,       // interned ",promo,types," joined lowercase ("" = none)
    pub stamp: u8,
    pub border: u8,
    pub frame: u8,
    pub games: u8,     // G_PAPER|G_MTGO|G_ARENA
    pub finishes: u8,  // FIN_NONFOIL|FIN_FOIL|FIN_ETCHED
    pub produced: u8,  // produced_mana bits (WUBRG | PR_C)
    pub ffx: u32,      // frame_effects bitset over FFX_LIST
    pub new_flags: u8, // NEW_* bits (first-in-oracle occurrences), filled post-parse
    pub defense: f32,  // battle defense (NAN = absent)
    /// parity w5 (borrow-plan §6): per-face numeric attributes packed 8 bits
    /// per face (max 8 faces): 0 = absent, 1..=254 = value+1, 255 = '*'.
    /// `pow:/tou:/loyalty:/defense:` comparisons satisfy on ANY face value.
    pub face_pow: u64,
    pub face_tou: u64,
    pub face_loy: u64,
    pub face_def: u64,
}

/// Pack `card_faces` numeric attributes into the 4×(8-bit×8) words stored on
/// Card (see `face_pow`). 0 = absent, 1..=254 = value+1 (`1+*` = 1),
/// 255 = bare '*' (compares as 0).
pub fn pack_face_nums(faces: &[Value]) -> (u64, u64, u64, u64) {
    let code = |f: &Value, k: &str| -> u64 {
        match f.get(k) {
            Some(Value::String(s)) => {
                let t = s.trim();
                if t.is_empty() {
                    return 0;
                }
                if t == "*" || t == "?" {
                    return 255;
                }
                let n = if t.contains('*') {
                    Ok(f64::from(star_expr_num(t)))
                } else {
                    t.parse::<f64>()
                };
                match n {
                    Ok(x) if x >= 0.0 => u64::from((x as u32).min(253) + 1),
                    _ => 0,
                }
            }
            Some(Value::Number(n)) => match n.as_f64() {
                Some(x) if x >= 0.0 => u64::from((x as u32).min(253) + 1),
                _ => 0,
            },
            _ => 0,
        }
    };
    let mut pow = 0u64;
    let mut tou = 0u64;
    let mut loy = 0u64;
    let mut def = 0u64;
    for (k, f) in faces.iter().take(8).enumerate() {
        pow |= code(f, "power") << (8 * k);
        tou |= code(f, "toughness") << (8 * k);
        loy |= code(f, "loyalty") << (8 * k);
        def |= code(f, "defense") << (8 * k);
    }
    (pow, tou, loy, def)
}
pub struct Orders {
    pub name: Vec<u32>,
    pub cmc: Vec<u32>,
    pub rarity: Vec<u32>,
    pub set: Vec<u32>,
    pub released: Vec<u32>,
}

/// Aggregated per-oracle stats (built once at load) for reprint/artist operators.
#[derive(Clone, Copy, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "POD stats; filled by index/load.rs"
)]
pub struct OracleStats {
    pub n_prints: u16,
    pub n_sets: u16,
    pub n_paper: u16,
    pub n_paper_sets: u16,
    pub n_artists: u16,
    pub n_illus: u16,
    pub games: u8,
    /// any non-token printing carries the bulk `reprint` flag (is:reprint).
    pub reprint: bool,
    /// any non-token printing LACKS the bulk `reprint` flag. Upstream
    /// `not:reprint` is a per-print `exists()` predicate (its own printing is
    /// non-reprint), NOT the oracle-level complement of is:reprint: upstream
    /// is:reprint(17469)+not:reprint(33826) > pool(3383x) with a huge overlap
    /// (proven vs golden 'not:reprint game:paper' 33127 vs oracle-complement
    /// 15491).
    pub nrp: bool,
    /// every printing of this oracle is token-like (is:unique/is:reprint skip
    /// these; t:creature etc still include tokens, matching upstream).
    pub tok_oracle: bool,
    /// has at least one non-auxiliary (non memorabilia/promo/box/extras-layout/
    /// hidden) printing — upstream only offers is:unique/is:reprint for such
    /// oracles (proven: full 16168/17469 list coverage).
    pub visible: bool,
    /// any printing (gated or not) has layout `art_series`: upstream
    /// `has:art_series` = 2352 counts cards whose art got a series print
    /// (the aux prints themselves stay invisible; only the oracle surfaces).
    pub has_artseries: bool,
}

/// Aggregated per-set row for /api/sets (built once at startup, cached).
/// All string fields are offsets into `Index::strings`. `sample_image` is
/// `u32::MAX` when the set has no card image; `released` is `YYYYMMDD` (0 = unknown).
///
/// The `block`/`parent_set`/`icon`/`block_rank`/`printed_size`/flag fields are
/// merged in from the vendored `data/blocks.json` + `data/sets-meta.json`
/// (see `data/gen_sets_meta.py`) by `Index::load_set_meta`; they stay at their
/// sentinel values (`u32::MAX` / false) when the vendored files are missing.
#[derive(Clone, Copy)]
pub struct SetEntry {
    pub code: u32,
    pub name: u32,
    pub set_type: u32,
    pub released: u32,
    pub card_count: u32,
    pub sample_image: u32,
    pub best_cn: u32,
    /// block name string offset, `u32::MAX` = unblocked
    pub block: u32,
    /// block index in the vendored blocks.json order (`u32::MAX` = unblocked)
    pub block_rank: u32,
    /// parent set code string offset (`u32::MAX` = none; null on this deployment)
    pub parent_set: u32,
    /// icon svg uri string offset (`u32::MAX` = none)
    pub icon: u32,
    /// `printed_size` from Scryfall (`u32::MAX` = unknown)
    pub printed_size: u32,
    pub digital: bool,
    pub foil_only: bool,
    pub nonfoil_only: bool,
    /// type breakdown over the set's printings (see `load_set_meta`)
    pub n_creatures: u32,
    pub n_noncreatures: u32,
    pub n_lands: u32,
}

/// One oracle tag: children (hierarchy) + directly tagged oracle rows.
pub struct OTag {
    pub slug: Box<str>,
    pub children: Vec<u32>,
    /// interned oracle-table ROW indices of this tag's direct taggings
    pub oracles: Vec<u32>,
}
