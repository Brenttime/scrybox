//! Memory-resident card store + inverted indexes. No SQLite, no disk at query time.
//!
//! The store is split by responsibility; this module owns the [`Index`]
//! aggregate itself and re-exports the pieces so callers keep addressing
//! everything through `crate::index::…`:
//!
//! - [`flags`] — the packed flag-word constants (`F_*`, `F2_*`, enums).
//! - [`vocab`] — calibrated hidden-set / visibility vocabularies and the
//!   french-vanilla keyword vocab.
//! - [`types`] — the POD records stored per card / oracle / set.
//! - [`text`] — tokenisation and text-folding helpers.
//! - [`helpers`] — small `serde_json::Value` accessors shared by the parsers.
//! - [`parse`] — the per-line `RawC` parser (bulk JSONL → owned intermediates).
//! - [`card_json`] — compact per-printing JSON served by search and card lookup.
//! - [`load`] — the streaming build: parse chunks, intern, build every index.
//! - [`tags`] — oracle-tag side-table loading and `otag:` / `id:` resolution.
//! - [`setmeta`] — vendored set-metadata merge (`b:` / `g:` / `/api/set/{code}`).
//! - [`fuzzy`] — prefix search + Damerau-Levenshtein token fuzzy matching.

use roaring::RoaringBitmap;
use std::collections::{HashMap, HashSet};

mod card_json;
mod flags;
mod fuzzy;
mod helpers;
mod load;
mod parse;
mod setmeta;
mod tags;
mod text;
mod types;
mod vocab;

pub use flags::{
    BD_BLACK, BD_BORDERLESS, BD_GOLD, BD_SILVER, BD_WHITE, BD_YELLOW, BORDER_NAMES, F2_ALLCT,
    F2_ANGEL, F2_BEAR, F2_BG_ANY, F2_CBC, F2_CLASS_OUTLAW, F2_CLASS_PARTY, F2_COMPANION,
    F2_CRE_MAIN, F2_FRENCH, F2_HIDDEN, F2_HIST_WORD, F2_HYBRID, F2_LAND_MAIN, F2_LEGCRE_ANY,
    F2_LEG_MAIN, F2_MAIN_TEXT, F2_MELDTEXT, F2_NAME_SLASH, F2_PW_ANY, F2_PW_MAIN, F2_SC_PREVIEW,
    F2_TOKEN, F2_VANILLA, F2_VEH_MAIN, FFX_LIST, FIN_ETCHED, FIN_FOIL, FIN_NONFOIL, FORMATS,
    FRAME_NAMES, FR_1993, FR_1997, FR_2003, FR_2015, FR_FUTURE, F_ARTIFACT, F_BASIC, F_BATTLE,
    F_BOOSTER_FLAG, F_COLORLESS, F_CREATURE, F_DIGITAL, F_ENCHANTMENT, F_FULLART, F_GAMECHANGER,
    F_HAS_FACES, F_HAS_IND, F_HAS_TEXT, F_HAS_WM, F_HIRES, F_INSTANT, F_LAND, F_LEGENDARY,
    F_MULTICOLORED, F_OVERSIZED, F_PERMANENT, F_PLANESWALKER, F_PREVIEW, F_PROMO, F_RESERVED,
    F_SNOW, F_SORCERY, F_SPELL, F_SPOTLIGHT, F_TEXTLESS, F_VANILLA, G_ARENA, G_MTGO, G_PAPER,
    L_BANNED, L_LEGAL, L_NOT_LEGAL, L_RESTRICTED, NEW_ART, NEW_ARTIST, NEW_FLAVOR, NEW_FRAME,
    NEW_LANGUAGE, NEW_PREVIEW, NEW_RARITY, NFORMATS, PR_C, RARITY_OTHER, STAMP_NAMES, ST_ACORN,
    ST_ARENA, ST_CIRCLE, ST_HEART, ST_NONE, ST_OVAL, ST_TRIANGLE,
};
pub use fuzzy::prefix_edit_dist;
pub use helpers::{norm_name_text, parse_cn, rarity_rank, STAR};
pub use text::{for_each_token, pip_pack, strip_paren_text, tokenize};
pub use types::{Card, OTag, OracleStats, Orders, SetEntry};
pub use vocab::{
    fv_printing_ok, id_good_layout, id_good_set_type, is_aux_layout, is_aux_set_type,
    is_hidden_set_code, is_hidden_set_type, is_pool_hidden_set, json_is_preview, keyword_only_text,
    normalize_otag_value, otag_good_layout, otag_good_set_code, otag_good_set_type, FV_VOCAB,
    ID_BLOCKED_ORACLES, ID_EXTRA_HIDDEN_LAYOUTS, ID_EXTRA_HIDDEN_SET_TYPES, OTAG_BLOCKED_ORACLES,
    OTAG_HIDDEN_LAYOUTS, OTAG_HIDDEN_SETS, OTAG_HIDDEN_SET_TYPES,
};
pub use vocab::{
    NSET_TYPES, SET_TYPE_NAMES, ST_ALCHEMY, ST_ARCHENEMY, ST_ARSENAL, ST_ASSET, ST_BOX,
    ST_COMMANDER, ST_CORE, ST_CUBE, ST_DRAFT_INNOVATION, ST_DUEL_DECK, ST_ETERNAL, ST_EXPANSION,
    ST_FROM_THE_VAULT, ST_FUNNY, ST_GALLERY, ST_MASTERPIECE, ST_MASTERS, ST_MEMORABILIA,
    ST_MINIGAME, ST_PLANECHASE, ST_PREMIUM_DECK, ST_PROMO, ST_SPELLBOOK, ST_STARTER, ST_STOCK,
    ST_TOKEN, ST_TREASURE_CHEST, ST_VANGUARD,
};

/// Initial per-card capacity for the streaming build (default-cards has
/// ~120k rows; slack is released once the stream ends).
const CARD_CAP_GUESS: usize = 128 * 1024;

#[derive(Default)]
pub struct Index {
    pub cards: Vec<Card>,
    /// every interned string, one contiguous arena (`strings[i]` -> &str).
    pub strings: crate::store::StrArena,
    /// Pre-serialized compact JSON per card (served verbatim, zero
    /// re-serialization), zstd-compressed per document (byte-exact).
    pub jsons: crate::store::JsonStore,
    pub id_map: crate::store::IdMap,

    // lowercased mirror offsets (into `strings`) for scans
    pub name_lc: Vec<u32>,
    /// Parity w7 (borrow A2): folded name ∪ `flavor_name` haystack (see
    /// `norm_name_text`) for the bare pow*/tou* name-text wildcards.
    pub name_text: Vec<u32>,
    pub type_lc: Vec<u32>,
    pub oracle_lc: Vec<u32>,
    /// reminder-stripped, lowercased oracle text (upstream o: search field)
    pub otext_lc: Vec<u32>,
    /// mana cost incl. DFC face costs joined by " /// " (m:{…} search)
    pub cost_all: Vec<u32>,
    pub artist_lc: Vec<u32>,
    pub set_name_lc: Vec<u32>,
    pub mana_norm: Vec<u32>, // {R}{G} -> "rg"
    /// packed coloured-pip counts, 4 bits per colour (w,u,b,r,g), computed
    /// from the raw `mana_cost` before brace-stripping (devotion: needs
    /// per-symbol counts; "rg" without braces is ambiguous with {R/G}).
    pub pip: Vec<u32>,

    // inverted indexes
    pub name_tokens: HashMap<String, RoaringBitmap>,
    pub type_tokens: HashMap<String, RoaringBitmap>,
    pub text_tokens: HashMap<String, RoaringBitmap>,
    /// oracle-text-only token index with reminder text stripped and light
    /// stemming (draws/drawn→draw etc); also folds compound keywords
    /// (`landcycling`→`cycling`). `o:`/`oracle:` filters use this, NOT
    /// `text_tokens` (which mixes in type-line words and caused `o:draw` over-matching).
    pub otext_tokens: HashMap<String, RoaringBitmap>,
    pub keyword_tokens: HashMap<String, RoaringBitmap>,
    /// full-keyword-phrase -> print bitmap, EXACT enum semantics (lowercased
    /// phrase keys, gate: non-token/non-hidden/non-aux prints). Upstream
    /// `keyword:`/`kw:` matches whole keyword phrases, never word prefixes:
    /// `keyword:Double` = 138 (the Spider-Man "Double" keyword), not 288
    /// (word-token "double" also inside Double strike / Double team).
    pub keyword_phrase: HashMap<Box<str>, RoaringBitmap>,
    /// lowercased full-phrase keyword enum (closed value space for `kw:`).
    pub kw_enum: HashSet<String>,
    /// (`name_lc` offset, card idx) sorted by lowercased name — prefix search + suggest.
    pub prefix: Vec<(u32, u32)>,

    pub color_bits: [RoaringBitmap; 5],
    /// print membership for bare-`c:` INCLUDE semantics: print is in
    /// `color_incl[m]` iff ANY of its faces (incl. top) has colors ⊇ m.
    /// Upstream golden `c:wb` 626 / `c:rw` 688 / `c:gu` 645 = any-face superset,
    /// not the union-mask contains (639/699/657).
    pub color_incl: [RoaringBitmap; 32],
    pub ci_bits: [RoaringBitmap; 5],
    pub subsets: [RoaringBitmap; 32], // colors ⊆ m
    pub exacts: [RoaringBitmap; 32],  // colors == m
    pub ci_subsets: [RoaringBitmap; 32],
    pub ci_exacts: [RoaringBitmap; 32],
    pub rarity_idx: [RoaringBitmap; 8],
    pub set_idx: HashMap<Box<str>, RoaringBitmap>,
    pub layout_idx: HashMap<Box<str>, RoaringBitmap>,
    /// name-token id -> token string (candidate pool for the fuzzy word scan)
    pub name_tok_list: Vec<Box<str>>,
    /// first-2-bytes key (b0<<8|b1) -> name-token ids — fuzzy candidate lookup
    pub name_tok_buckets: HashMap<u16, Vec<u32>>,
    /// type-token id -> token string + same first-2-bytes buckets (type fuzzy)
    pub type_tok_list: Vec<Box<str>>,
    pub type_tok_buckets: HashMap<u16, Vec<u32>>,
    pub format_legal: [RoaringBitmap; NFORMATS],
    pub format_banned: [RoaringBitmap; NFORMATS],
    pub format_restricted: [RoaringBitmap; NFORMATS],

    // ---- parity extras (syntax-parity work, Oct 2026) ----
    /// per-oracle aggregate stats for prints=, sets=, paperprints=, artists>, ...
    pub oracle_stats: Vec<OracleStats>,
    /// oracle row -> printing card indices (for oracle-level filters).
    pub oracle_prints: Vec<RoaringBitmap>,
    /// "ever printed in" oracle-row indexes for `in:`.
    pub in_sets: HashMap<Box<str>, RoaringBitmap>,
    pub in_set_types: HashMap<Box<str>, RoaringBitmap>,
    pub in_games: HashMap<Box<str>, RoaringBitmap>,
    pub in_langs: HashMap<Box<str>, RoaringBitmap>,
    /// Wave-5 item 3: lang -> EVERY printing of every oracle that has >=1
    /// print in that language, sourced from the full Scryfall all-cards
    /// bulk (`default-cards.jsonl.gz` is English-slimmed, so the print-level
    /// `lang_idx` above only sees ~400 ja prints vs upstream's 30,853 cards).
    /// Built by `load_langs()` from `bulk-langs/lang_map_full.json.gz`.
    pub oracle_lang_idx: HashMap<Box<str>, RoaringBitmap>,
    pub in_rarities: HashMap<Box<str>, RoaringBitmap>,
    /// printing-level indexes for `st:`/`game:`/`border:`/`frame:`/`stamp:`/`framefx`-ish.
    pub settype_idx: HashMap<Box<str>, RoaringBitmap>,
    pub border_idx: HashMap<Box<str>, RoaringBitmap>,
    pub frame_idx: HashMap<Box<str>, RoaringBitmap>,
    pub games_idx: HashMap<Box<str>, RoaringBitmap>,
    pub stamp_idx: HashMap<Box<str>, RoaringBitmap>,
    pub ffx_idx: HashMap<Box<str>, RoaringBitmap>,
    pub ptype_idx: HashMap<Box<str>, RoaringBitmap>,
    pub lang_idx: HashMap<Box<str>, RoaringBitmap>,
    /// `b:` (block name or any member set code) -> printings; built in `load_set_meta`.
    pub block_idx: HashMap<Box<str>, RoaringBitmap>,
    /// set name (lowercase) -> block name; powers the `b:` member-set-name
    /// fallback (`b:legacy` -> "Urza's Legacy" -> block "Urza").
    pub block_setname: HashMap<Box<str>, Box<str>>,
    /// `g:` (set code/name) -> printings of the set's release group (self, parent,
    /// siblings, children); built in `load_set_meta`.
    pub group_idx: HashMap<Box<str>, RoaringBitmap>,
    /// today as YYYYMMDD (for `released:>now` / `date>now`), captured at load.
    pub today: u32,
    /// land-cycle name sets (`is:dual` etc), loaded from `data/land_cycles.json`.
    pub land_cycles: HashMap<String, Vec<String>>,

    // oracle table (otag:)
    /// per-card -> oracle row index
    pub card_oracle: Vec<u32>,
    /// oracle row -> interned `oracle_id` string offset
    pub oracle_id_off: Vec<u32>,
    /// oracle row -> visible in Scryfall default search (calibrated rule)
    pub oracle_vis: Vec<bool>,
    /// oracle row -> union of `color_identity` over all its bulk printings
    /// (`id:` matches at ORACLE level: ci(oracle) ⊆ value letters).
    pub oracle_ci: Vec<u8>,
    /// oracle row -> visible in Scryfall's *unique-card pool* (the pool the
    /// `*` query counts: live `total_cards(" * ")` == 33816 ==
    /// `total_cards("id:wubrg")`).
    /// = `oracle_vis` AND no memorabilia-style extras (see `ID_EXTRA_HIDDEN_*`).
    pub oracle_id_vis: Vec<bool>,
    /// printings whose oracle is id-pool visible (`id_bitmap` ANDs with this).
    pub id_vis_bits: RoaringBitmap,
    pub oracle_intern: HashMap<Box<str>, u32>,
    /// Parity w6a: per-printing side index from the `all_cards` bulk (see
    /// `prints.rs`). Empty/!loaded when the bulk file is absent — every
    /// predicate then behaves exactly as the default-cards baseline.
    pub side: crate::prints::SideIdx,

    // oracle tags (otag:)
    pub otags: Vec<OTag>,
    /// normalized slug -> tag index
    pub otag_slug: HashMap<Box<str>, u32>,
    /// normalized alias -> tag indices
    pub otag_alias: HashMap<Box<str>, Vec<u32>>,
    /// true once oracle-tags.jsonl.gz was loaded
    pub otag_ready: bool,

    pub orders: Orders,
    /// Aggregated set rows for `/api/sets`, sorted by released desc (built in `load()`).
    pub sets: Vec<SetEntry>,
    /// Pre-serialized JSON envelope for `/api/set/{code}`, keyed by the
    /// `SetEntry.code` string offset (built once by `load_set_meta` — one pass).
    pub set_detail_json: HashMap<u32, Box<str>>,
    pub universe: RoaringBitmap,
    pub build_ms: u128,
    pub source_bytes: u64,
}

impl Index {
    #[inline]
    pub fn s(&self, off: u32) -> &str {
        &self.strings[off as usize]
    }
    #[inline]
    pub fn name_lc(&self, i: u32) -> &str {
        self.s(self.name_lc[i as usize])
    }
    #[inline]
    pub fn type_lc(&self, i: u32) -> &str {
        self.s(self.type_lc[i as usize])
    }
    #[inline]
    pub fn oracle_lc(&self, i: u32) -> &str {
        self.s(self.oracle_lc[i as usize])
    }
    #[inline]
    pub fn otext_lc(&self, i: u32) -> &str {
        self.s(self.otext_lc[i as usize])
    }
    #[inline]
    pub fn cost_all(&self, i: u32) -> &str {
        self.s(self.cost_all[i as usize])
    }
    #[inline]
    pub fn artist_lc(&self, i: u32) -> &str {
        self.s(self.artist_lc[i as usize])
    }
    #[inline]
    pub fn set_name_lc(&self, i: u32) -> &str {
        self.s(self.set_name_lc[i as usize])
    }
    #[inline]
    pub fn mana_norm(&self, i: u32) -> &str {
        self.s(self.mana_norm[i as usize])
    }
    #[inline]
    pub fn pip(&self, i: u32) -> u32 {
        self.pip[i as usize]
    }

    /// coloured pip for colour bit b (0=w..4=g) of card i.
    #[inline]
    pub fn pip_b(&self, i: u32, b: usize) -> u8 {
        ((self.pip[i as usize] >> (b * 4)) & 15) as u8
    }
}
