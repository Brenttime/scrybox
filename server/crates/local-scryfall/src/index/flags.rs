//! Packed flag words and closed-enum code tables for [`Card`](super::types::Card).
//!
//! `F_*` is the 32-bit flag word, `F2_*` the 64-bit extension word; the
//! `ST_*`/`BD_*`/`FR_*`/`G_*`/`FIN_*`/`NEW_*` groups are the small enums whose
//! names live in the `*_NAMES` tables and whose membership bitmaps the loader
//! builds. Values are load-bearing (persisted nowhere, but the query layer
//! matches on them) — change only together with the query layer.

/// Full Scryfall format set (docs list), so f:/banned:/restricted: mirror upstream.
pub const FORMATS: [&str; 24] = [
    "standard",
    "future",
    "historic",
    "timeless",
    "gladiator",
    "pioneer",
    "modern",
    "legacy",
    "pauper",
    "vintage",
    "penny",
    "commander",
    "oathbreaker",
    "standardbrawl",
    "brawl",
    "competitivebrawl",
    "alchemy",
    "paupercommander",
    "duel",
    "oldschool",
    "premodern",
    "predh",
    "tlr",
    "explorer",
];
pub const NFORMATS: usize = 24;

// status codes stored in 2 bits
pub const L_NOT_LEGAL: u32 = 0;
pub const L_LEGAL: u32 = 1;
pub const L_BANNED: u32 = 2;
pub const L_RESTRICTED: u32 = 3;

// Derived boolean flags (Card.flags) for `is:` filters.
pub const F_LAND: u32 = 1 << 0;
pub const F_SPELL: u32 = 1 << 1; // nonland
pub const F_PERMANENT: u32 = 1 << 2;
pub const F_CREATURE: u32 = 1 << 3;
pub const F_LEGENDARY: u32 = 1 << 4;
pub const F_BASIC: u32 = 1 << 5;
pub const F_SNOW: u32 = 1 << 6;
pub const F_MULTICOLORED: u32 = 1 << 7;
pub const F_VANILLA: u32 = 1 << 8;
pub const F_COLORLESS: u32 = 1 << 9;
pub const F_DFC: u32 = 1 << 10;
pub const F_FULLART: u32 = 1 << 11;
pub const F_TEXTLESS: u32 = 1 << 12;
pub const F_DIGITAL: u32 = 1 << 13;
pub const F_PROMO: u32 = 1 << 14;
pub const F_OVERSIZED: u32 = 1 << 15;
pub const F_ARTIFACT: u32 = 1 << 16;
pub const F_ENCHANTMENT: u32 = 1 << 17;
pub const F_PLANESWALKER: u32 = 1 << 18;
pub const F_BATTLE: u32 = 1 << 19;
pub const F_INSTANT: u32 = 1 << 20;
pub const F_SORCERY: u32 = 1 << 21;
pub const F_RESERVED: u32 = 1 << 22;
pub const F_GAMECHANGER: u32 = 1 << 23;
pub const F_SPOTLIGHT: u32 = 1 << 24;
pub const F_BOOSTER_FLAG: u32 = 1 << 25;
pub const F_HIRES: u32 = 1 << 26;
pub const F_HAS_WM: u32 = 1 << 27;
pub const F_HAS_IND: u32 = 1 << 28;
pub const F_HAS_FACES: u32 = 1 << 29;
pub const F_PREVIEW: u32 = 1 << 30;
pub const F_HAS_TEXT: u32 = 1 << 31;

// Second flag word (u64) — printings' derived predicates, calibrated against
// live Scryfall semantics (unique:cards diffs, Oct 2026). All computed once at
// load time from the raw JSON so eval stays a bitmap/scan over packed bits.
pub const F2_TOKEN: u64 = 1 << 0; // token-like printing (token set/layout or 'Token' in type)
pub const F2_CRE_MAIN: u64 = 1 << 1; // main face type contains 'creature'
pub const F2_VEH_MAIN: u64 = 1 << 2; // main face type contains vehicle/spacecraft
pub const F2_LEG_MAIN: u64 = 1 << 3; // main face type contains 'legendary'
pub const F2_PW_MAIN: u64 = 1 << 4;
pub const F2_LAND_MAIN: u64 = 1 << 5;
pub const F2_PW_ANY: u64 = 1 << 6; // any face type contains 'planeswalker'
pub const F2_BG_ANY: u64 = 1 << 7; // any face type contains 'background'
pub const F2_HIST_WORD: u64 = 1 << 8; // any face type contains 'historic'
pub const F2_CLASS_PARTY: u64 = 1 << 9; // cleric/warrior/rogue/wizard on any face
pub const F2_CLASS_OUTLAW: u64 = 1 << 10; // assassin/pirate/rogue/warlock/bard/mercenary/trader
pub const F2_ALLCT: u64 = 1 << 11; // text says 'all/every creature type(s)' (changeling)
pub const F2_MELDTEXT: u64 = 1 << 12; // text contains 'meld'
pub const F2_CBC: u64 = 1 << 13; // text contains 'can be your commander'
pub const F2_BEAR: u64 = 1 << 14; // some face (or top level) is a 2/2 with mana value 2
pub const F2_VANILLA: u64 = 1 << 15; // main face creature, not PW, main face has no text
pub const F2_MAIN_TEXT: u64 = 1 << 16; // main face text non-empty
pub const F2_NAME_SLASH: u64 = 1 << 17; // name contains "//"
pub const F2_HIDDEN: u64 = 1 << 18; // printing's set is not in Scryfall's default search
pub const F2_COMPANION: u64 = 1 << 19; // 'Companion' keyword on an expansion/core printing
pub const F2_ANGEL: u64 = 1 << 20; // 'angel' on any face type (game:/t: combos)
pub const F2_FRENCH: u64 = 1 << 21; // main text is keyword-abilities-only
/// Parity w7 (borrow A1): preview object with source mentioning Scryfall —
/// is:scryfallpreview additionally requires released_at > today (a preview
/// stops being one at release).
pub const F2_SC_PREVIEW: u64 = 1 << 22;
/// Parity w7 (borrow A6a): the printing's mana cost (top level OR any
/// card_faces[] cost) carries a HYBRID pip — {W/U} two-colour, {2/W}
/// hybrid-generic, or {W/U/P} hybrid-phyrexian. Pure phyrexian {W/P} and
/// colour indicators do NOT count (the old `mana_norm contains('/')` test
/// misfired on both: is:hybrid 927 vs golden 624). Regex-validated in the
/// w7 replay: 631 vs 624, page-1 members all present.
pub const F2_HYBRID: u64 = 1 << 23;
/// Parity w7 (borrow A6c): some face type line (top-level or card_faces[])
/// is simultaneously 'legendary' and creature/vehicle/spacecraft — the
/// is:duelcommander commander-candidate shape (vehicles crew, so a
/// legendary Vehicle from a duel deck counts; validated veh=1 in the sim).
pub const F2_LEGCRE_ANY: u64 = 1 << 24;

/// True when a raw mana string contains a hybrid pip: `{A/B}` with A,B in
/// WUBRG, `{2/A}`, or the three-symbol hybrid-phyrexian `{A/B/P}`. Pure
/// phyrexian `{A/P}` and indicator text never match (exact analogue of the
/// validated replay regex `\{(?:[WUBRG]/[WUBRG](?:/P)?|2/[WUBRG])\}` —
/// three-colour gates {W/U/B} are deliberately NOT matched, replay parity
/// over cleverness).
pub fn has_hybrid_pip(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'{' {
            i += 1;
            continue;
        }
        let end = match bytes[i..].iter().position(|&c| c == b'}') {
            Some(p) => i + p,
            None => break,
        };
        let inner = &s[i + 1..end];
        let parts: Vec<&str> = inner.split('/').collect();
        let colored = |p: &str| p.chars().count() == 1 && "WUBRG".contains(p);
        let hit = match parts.len() {
            2 => (colored(parts[0]) && colored(parts[1])) || (parts[0] == "2" && colored(parts[1])),
            3 => colored(parts[0]) && colored(parts[1]) && parts[2] == "P",
            _ => false,
        };
        if hit {
            return true;
        }
        i = end + 1;
    }
    false
}

// frame_effects bitset (Card::ffx) — interned over this list
pub const FFX_LIST: [&str; 27] = [
    "legendary",
    "inverted",
    "extendedart",
    "showcase",
    "enchantment",
    "etched",
    "sunmoondfc",
    "devoid",
    "tombstone",
    "snow",
    "fullart",
    "lesson",
    "companion",
    "colorshifted",
    "compasslanddfc",
    "miracle",
    "fandfc",
    "mooneldrazidfc",
    "spree",
    "draft",
    "originpwdfc",
    "convertdfc",
    "shatteredglass",
    "waxingandwaningmoondfc",
    "upsidedowndfc",
    "borderless",
    "textless",
];
// price indices for Card::prices
pub const P_USD: usize = 0;
pub const P_USD_FOIL: usize = 1;
pub const P_TIX: usize = 2;
pub const P_EUR: usize = 3;
pub const P_EUR_FOIL: usize = 4;

// security_stamp enum (Card::stamp)
pub const ST_NONE: u8 = 0;
pub const ST_OVAL: u8 = 1;
pub const ST_TRIANGLE: u8 = 2;
pub const ST_ARENA: u8 = 3;
pub const ST_ACORN: u8 = 4;
pub const ST_CIRCLE: u8 = 5;
pub const ST_HEART: u8 = 6;
pub const STAMP_NAMES: [&str; 7] = ["", "oval", "triangle", "arena", "acorn", "circle", "heart"];

// border_color enum (Card::border)
pub const BD_BLACK: u8 = 0;
pub const BD_WHITE: u8 = 1;
pub const BD_SILVER: u8 = 2;
pub const BD_GOLD: u8 = 3;
pub const BD_BORDERLESS: u8 = 4;
pub const BD_YELLOW: u8 = 5;
pub const BORDER_NAMES: [&str; 6] = ["black", "white", "silver", "gold", "borderless", "yellow"];

// frame enum (Card::frame)
pub const FR_2015: u8 = 0;
pub const FR_2003: u8 = 1;
pub const FR_1997: u8 = 2;
pub const FR_1993: u8 = 3;
pub const FR_FUTURE: u8 = 4;
pub const FRAME_NAMES: [&str; 5] = ["2015", "2003", "1997", "1993", "future"];

// games bitmask (Card::games)
pub const G_PAPER: u8 = 1;
pub const G_MTGO: u8 = 2;
pub const G_ARENA: u8 = 4;

// finishes bitmask (Card::finishes)
pub const FIN_NONFOIL: u8 = 1;
pub const FIN_FOIL: u8 = 2;
pub const FIN_ETCHED: u8 = 4;

// produced_mana bitmask (Card::produced): W U B R G + colorless
pub const PR_C: u8 = 32;

// new_flags bits (Card::new_flags): first-in-oracle occurrences
pub const NEW_ART: u8 = 1;
pub const NEW_ARTIST: u8 = 2;
pub const NEW_FLAVOR: u8 = 4;
pub const NEW_FRAME: u8 = 8;
pub const NEW_RARITY: u8 = 16;
pub const NEW_LANGUAGE: u8 = 32;
pub const NEW_PREVIEW: u8 = 64;

/// Rarity ranks.
pub const RARITY_OTHER: u8 = 7;
