//! Calibrated vocabularies deciding what Scryfall's default search hides:
//! hidden set codes/types/layouts, blocked oracles, and the learned
//! french-vanilla keyword vocab.
//!
//! These lists encode empirical parity findings against upstream Scryfall
//! (see the comments on each list); they change only when a golden replay
//! proves the calibration wrong.

use super::text::strip_paren_text;
use std::collections::HashSet;
use std::sync::OnceLock;

/// Parity w7 (borrow A6b): the computed french-vanilla keyword VOCAB —
/// every <=6-word oracle-text segment an upstream is:frenchvanilla member
/// carries (learned from the full cached upstream population; the w7
/// replay: ours 1,105 vs golden 1,094, d<1% CLOSE). A printing is
/// `is:frenchvanilla` iff it has >=1 'creature' face, some creature face has
/// text or keywords, and EVERY segment of every creature face's oracle
/// text (reminder costs/parens stripped, split on , . \n ; / em-dash /
/// ": ") is in this vocab. DOCUMENTED ALTERNATIVE (otag route): the tagger
/// dump ships an 'isfrenchvanilla' oracle tag and `Filter::OracleTag` would
/// carry it verbatim — rejected: the offline otag dump is a trimmed
/// vocabulary whose membership drifted from the live population (ward/
/// vigilance-with-extra-sentences band), while this vocab is reproduced
/// from the golden answer set itself.
pub const FV_VOCAB: &[&str] = &[
    "an opponent gains life",
    "assist",
    "basic landcycling",
    "battle cry",
    "cascade",
    "changeling",
    "collect evidence",
    "convoke",
    "cumulative upkeep",
    "cycling",
    "dash",
    "daybound",
    "deathtouch",
    "defender",
    "delve",
    "dethrone",
    "devoid",
    "discard a zombie card",
    "disguise",
    "double strike",
    "double team",
    "echo",
    "embalm",
    "enlist",
    "escape",
    "eternalize",
    "evolve",
    "exalted",
    "exile a land you control",
    "exile five other cards from your graveyard",
    "exile four cards from your graveyard",
    "exile three other cards from your graveyard",
    "extort",
    "fear",
    "first strike",
    "flanking",
    "flash",
    "flying",
    "forestcycling",
    "forestwalk",
    "foretell",
    "freerunning",
    "haste",
    "hexproof",
    "horsemanship",
    "improvise",
    "increment",
    "indestructible",
    "infect",
    "ingest",
    "intimidate",
    "islandcycling",
    "islandwalk",
    "lifelink",
    "madness",
    "mayhem",
    "megamorph",
    "melee",
    "menace",
    "mentor",
    "miracle",
    "morph",
    "mountaincycling",
    "mountainwalk",
    "myriad",
    "nightbound",
    "ninjutsu",
    "nonbasic landwalk",
    "outlast",
    "partner",
    "pay life",
    "pay life equal to this creature s power",
    "persist",
    "phasing",
    "plainscycling",
    "plainswalk",
    "protection from black and from green",
    "protection from black and from red",
    "protection from black borders",
    "protection from blue and from red",
    "protection from demons and from dragons",
    "protection from dragons",
    "protection from each color",
    "protection from enchantments",
    "protection from even collector numbers",
    "protection from lands",
    "protection from loose lips",
    "protection from mana value or greater",
    "protection from odd collector numbers",
    "protection from red and from green",
    "protection from red and from white",
    "protection from two word names",
    "protection from watermarks",
    "protection from zombies",
    "prototype",
    "provoke",
    "prowess",
    "put a counter on a creature an opponent controls",
    "put two cards from a single graveyard on the bottom of their owner s library",
    "reach",
    "return a bird you control to its owner s hand",
    "riot",
    "sacrifice two lands",
    "say toy boat quickly",
    "scavenge",
    "shroud",
    "skulk",
    "specialize",
    "spectacle",
    "squad",
    "sunburst",
    "surge",
    "swampcycling",
    "swampwalk",
    "training",
    "trample",
    "transfigure",
    "transmute",
    "undying",
    "unearth",
    "unleash",
    "vigilance",
    "ward",
    "warp",
    "web slinging",
    "wither",
];

pub(crate) fn fv_vocab() -> &'static HashSet<&'static str> {
    static V: OnceLock<HashSet<&'static str>> = OnceLock::new();
    V.get_or_init(|| FV_VOCAB.iter().copied().collect())
}

/// Strip {…} mana costs and (…) reminder text, replacing both with a SPACE
/// (mirrors the replay's regex replacements — the space matters: "X(a)Y"
/// must not become "XY").
pub(crate) fn fv_strip(t: &str) -> String {
    let mut s = t.to_string();
    loop {
        let mut out = String::with_capacity(s.len());
        let mut depth = 0i32;
        for ch in s.chars() {
            match ch {
                '{' | '(' => depth += 1,
                '}' | ')' => depth = (depth - 1).max(0),
                _ if depth == 0 => out.push(ch),
                _ => {}
            }
        }
        if out == s {
            break;
        }
        s = out;
    }
    s
}

/// The replay's segment split: quotes -> space; split on runs of
/// [,.\n;], single em-dashes, or ': '; fold each segment to
/// lowercase-[a-z] words separated by single spaces (every other character
/// becomes a space).
pub(crate) fn fv_segments(t: &str) -> Vec<String> {
    let s: String = fv_strip(t)
        .chars()
        .map(|c| {
            if c == '"' || c == '\u{201C}' || c == '\u{201D}' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == ',' || c == '.' || c == ';' || c == '\n' {
            while i < chars.len() && matches!(chars[i], ',' | '.' | ';' | '\n') {
                i += 1;
            }
            out.push(std::mem::take(&mut cur));
        } else if c == '\u{2014}' {
            i += 1;
            out.push(std::mem::take(&mut cur));
        } else if c == ':' && i + 1 < chars.len() && chars[i + 1] == ' ' {
            i += 2;
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
            i += 1;
        }
    }
    out.push(cur);
    out.into_iter()
        .map(|seg| {
            seg.to_lowercase()
                .chars()
                .map(|c| if c.is_ascii_lowercase() { c } else { ' ' })
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|x| !x.is_empty())
        .collect()
}

/// The is:frenchvanilla predicate over one printing's face list —
/// `faces: Vec<(type_line, oracle_text, has_keywords)>`, entry 0 = top
/// level. Mirrors the validated replay (`oracle_faces` + `fv_rule` in
/// `scratch/w7/w7_verify.py`): creature faces only, non-vanilla (some text/
/// keyword), every segment a vocab keyword phrase.
pub fn fv_printing_ok(faces: &[(&str, &str, bool)]) -> bool {
    let cre: Vec<&(&str, &str, bool)> = faces
        .iter()
        .filter(|(tl, _, _)| tl.to_lowercase().contains("creature"))
        .collect();
    if cre.is_empty() {
        return false;
    }
    if !cre.iter().any(|(_, ot, kw)| !ot.trim().is_empty() || *kw) {
        return false;
    }
    for (_, ot, _) in cre {
        for seg in fv_segments(ot) {
            if seg.split(' ').count() > 6 || !fv_vocab().contains(seg.as_str()) {
                return false;
            }
        }
    }
    true
}

/// Bare keyword phrases accepted by `keyword_only_text` (calibrated against
/// upstream's 1094-card list; matching is prefix-based).
const PLAIN_KEYWORDS: [&str; 40] = [
    "flying",
    "first strike",
    "double strike",
    "deathtouch",
    "haste",
    "hexproof",
    "indestructible",
    "lifelink",
    "menace",
    "reach",
    "trample",
    "vigilance",
    "shadow",
    "fear",
    "intimidate",
    "banding",
    "flash",
    "defender",
    "ward",
    "protection",
    "this creature has",
    "this creature gains",
    "this card has",
    "this card gains",
    "this permanent has",
    "this permanent gains",
    "cycling",
    "landwalk",
    "horsemanship",
    "buyback",
    "kicker",
    "split second",
    "trample, ",
    "cumulant upkeep",
    "cubes",
    "prowess",
    "endure",
    "extort",
    "as this creature enters",
    "when this creature enters",
];

/// Strip "{W}: "-style activation-cost prefixes ahead of a keyword ability
/// (Trample etc.); two passes because symbols can contain digits or colour
/// letters.
fn strip_activation_prefix(low: &str) -> &str {
    let low = low.trim_start_matches(|c: char| c.is_whitespace());
    // activation costs "{W}: " prefix a keyword ability (Trample etc.)
    let low = low
        .trim_start_matches(|c: char| c == '{' || c == '}' || c == ' ' || (c.is_ascii_digit()));
    let low = low.trim_start_matches(':').trim();
    // "{1}{W}: " style needs a second pass after symbols
    let low = low.trim_start_matches(|c: char| {
        c == '{' || c == '}' || c == ' ' || (c.is_ascii_alphabetic() && "wubrg".contains(c))
    });
    low.trim_start_matches(':').trim()
}

/// True when oracle text (reminder parens already absent or removed) consists
/// only of keyword abilities — the is:frenchvanilla test (calibrated against
/// upstream's 1094-card list: sentence openers are keywords, ward/cube/prowess
/// triggers, "This creature has/gains <keyword>", protection, cycling).
pub fn keyword_only_text(s: &str) -> bool {
    let s = strip_paren_text(s);
    let s = s.trim();
    if s.is_empty() {
        return false;
    }
    for seg in s.split(['.', '\n', '•']) {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        let low = seg.to_lowercase();
        let low = strip_activation_prefix(&low);
        if !PLAIN_KEYWORDS.iter().any(|k| low.starts_with(k)) {
            return false;
        }
    }
    true
}

/// Sets whose prints are absent from Scryfall's default-search universe.
/// Proven by full is:unique/is:reprint list coverage (our oracles from these
/// sets appear in neither upstream list) plus 404 name probes; the s:<code>
/// totals upstream returns for unknown codes are fuzzy fallbacks, not proof
/// of visibility. mb2/fra/dsk/hbg residuals are stale-dump drift, not hiding.
pub fn is_hidden_set_code(code: &str) -> bool {
    matches!(
        code,
        "unk" | "hho" | "ph18" | "ph19" | "ph21" | "ph22" | "ph23"
    )
}

/// Parity w7 (borrow A5): the FULL hidden-set-code calibration (OTAG list,
/// ~196 codes) used by the cn: numeric row gate — distinct from
/// `is_hidden_set_code`, the tiny is:unique blocklist above. Mirrors the w7
/// replay's `set in OTAG_HIDDEN_SETS` gate (replay cn>100 23,208 vs 23,492).
pub fn is_pool_hidden_set(code: &str) -> bool {
    OTAG_HIDDEN_SETS.contains(&code)
}

/// Parity w7 (borrow A1): preview predicate shared by the main index and the
/// side prints table. The Scryfall bulk encodes a previewed printing as
/// `"preview": {source, source_uri, previewed_at}` — an object — while
/// unreleased-and-unpreviewed prints carry preview:false or the key is
/// absent. Truthy = the key is present, non-null, and not boolean false.
pub fn json_is_preview(x: Option<&serde_json::Value>) -> bool {
    match x {
        None => false,
        Some(v) => {
            if let Some(b) = v.as_bool() {
                b
            } else if let Some(o) = v.as_object() {
                !o.is_empty()
            } else {
                !v.is_null()
            }
        }
    }
}

/// Parity w7 (borrow A5): `set_type` hidden from the default-search pool —
/// `OTAG_HIDDEN_SET_TYPES` ∪ `ID_EXTRA_HIDDEN_SET_TYPES` (the replay's IOT).
pub fn is_hidden_set_type(st: &str) -> bool {
    OTAG_HIDDEN_SET_TYPES.contains(&st) || ID_EXTRA_HIDDEN_SET_TYPES.contains(&st)
}

/// Layouts that never make an oracle 'visible' for is:unique/is:reprint
/// (extras & memorabilia surfaces; proven against upstream's full lists).
pub fn is_aux_layout(layout: &str) -> bool {
    matches!(
        layout,
        "art_series"
            | "front_card"
            | "album"
            | "vanguard"
            | "planar"
            | "scheme"
            | "emblem"
            | "token"
            | "double_faced_token"
    )
}

/// `set_types` that never make an oracle 'visible' for is:unique/is:reprint.
pub fn is_aux_set_type(st: &str) -> bool {
    matches!(
        st,
        "memorabilia" | "promo" | "box" | "vanguard" | "archenemy" | "token" | "album"
    )
}
/// Set-type enum codes (per-card `Card::set_type_code`). Dense, so the query
/// layer can index `[RoaringBitmap; NSET_TYPES]`-style tables the same way
/// `rarity_idx` works. Covers every `set_type` Scryfall's /sets dropdown lists
/// plus the hidden "extras" types (asset/stock/gallery) that Scryfall's
/// default search excludes.
pub const ST_ALCHEMY: u8 = 0;
pub const ST_ARCHENEMY: u8 = 1;
pub const ST_ARSENAL: u8 = 2;
pub const ST_BOX: u8 = 3;
pub const ST_COMMANDER: u8 = 4;
pub const ST_CUBE: u8 = 5;
pub const ST_CORE: u8 = 6;
pub const ST_DRAFT_INNOVATION: u8 = 7;
pub const ST_DUEL_DECK: u8 = 8;
pub const ST_ETERNAL: u8 = 9;
pub const ST_EXPANSION: u8 = 10;
pub const ST_FROM_THE_VAULT: u8 = 11;
pub const ST_FUNNY: u8 = 12;
pub const ST_MASTERPIECE: u8 = 13;
pub const ST_MASTERS: u8 = 14;
pub const ST_MEMORABILIA: u8 = 15;
pub const ST_MINIGAME: u8 = 16;
pub const ST_PLANECHASE: u8 = 17;
pub const ST_PREMIUM_DECK: u8 = 18;
pub const ST_PROMO: u8 = 19;
pub const ST_SPELLBOOK: u8 = 20;
pub const ST_STARTER: u8 = 21;
pub const ST_TOKEN: u8 = 22;
pub const ST_TREASURE_CHEST: u8 = 23;
pub const ST_VANGUARD: u8 = 24;
pub const ST_ASSET: u8 = 25;
pub const ST_STOCK: u8 = 26;
pub const ST_GALLERY: u8 = 27;
pub const ST_OTHER: u8 = 28;
pub const NSET_TYPES: usize = 29;

/// Reverse lookup: enum code -> canonical `set_type` string ("" for `ST_OTHER`).
pub const SET_TYPE_NAMES: [&str; NSET_TYPES] = [
    "alchemy",
    "archenemy",
    "arsenal",
    "box",
    "commander",
    "cube",
    "core",
    "draft_innovation",
    "duel_deck",
    "eternal",
    "expansion",
    "from_the_vault",
    "funny",
    "masterpiece",
    "masters",
    "memorabilia",
    "minigame",
    "planechase",
    "premium_deck",
    "promo",
    "spellbook",
    "starter",
    "token",
    "treasure_chest",
    "vanguard",
    "asset",
    "stock",
    "gallery",
    "",
];

pub fn set_type_code(s: &str) -> u8 {
    match s {
        "alchemy" => ST_ALCHEMY,
        "archenemy" => ST_ARCHENEMY,
        "arsenal" => ST_ARSENAL,
        "box" => ST_BOX,
        "commander" => ST_COMMANDER,
        "cube" => ST_CUBE,
        "core" => ST_CORE,
        "draft_innovation" => ST_DRAFT_INNOVATION,
        "duel_deck" => ST_DUEL_DECK,
        "eternal" => ST_ETERNAL,
        "expansion" => ST_EXPANSION,
        "from_the_vault" => ST_FROM_THE_VAULT,
        "funny" => ST_FUNNY,
        "masterpiece" => ST_MASTERPIECE,
        "masters" => ST_MASTERS,
        "memorabilia" => ST_MEMORABILIA,
        "minigame" => ST_MINIGAME,
        "planechase" => ST_PLANECHASE,
        "premium_deck" => ST_PREMIUM_DECK,
        "promo" => ST_PROMO,
        "spellbook" => ST_SPELLBOOK,
        "starter" => ST_STARTER,
        "token" => ST_TOKEN,
        "treasure_chest" => ST_TREASURE_CHEST,
        "vanguard" => ST_VANGUARD,
        "asset" => ST_ASSET,
        "stock" => ST_STOCK,
        "gallery" => ST_GALLERY,
        _ => ST_OTHER,
    }
}
// ---------------------------------------------------------------------------
// Oracle tags (otag:) — calibrated "default search" visibility rules.
//
// Calibrated 2026-10 against live scryfall.com otag: result sets (6 tags,
// full paginated oracle-id diffs: ramp/draw/counterspell/mana-rock/
// donate-token/cantrip): an oracle is in default search results iff ANY of
// its bulk printings has a set_type outside OTAG_HIDDEN_SET_TYPES, a layout
// outside OTAG_HIDDEN_LAYOUTS, and a set code outside OTAG_HIDDEN_SETS.
// (over=0 / under=0 on all six with these rules; mb2 + hbg printings are
// NOT hidden despite appearances in early partial fetches.)
// ---------------------------------------------------------------------------

/// `set_type` values that never make an oracle visible in default search.
pub const OTAG_HIDDEN_SET_TYPES: &[&str] =
    &["archenemy", "duel_deck", "promo", "token", "vanguard"];

/// layouts that never make an oracle visible, regardless of printing set.
pub const OTAG_HIDDEN_LAYOUTS: &[&str] = &["emblem", "planar", "scheme", "token", "vanguard"];

// ---------------------------------------------------------------------------
// id: (card colour abbreviation) pool model — reverse-engineered from live
// Scryfall full-set diffs (see scratch/id_probe*.py, id_fit2.py, Oct 2026):
//   id:VALUE  ⟺  oracle color_identity ⊆ letters(VALUE)   (case/order/dupes
//   irrelevant; value "c" means colorless identity; any other char outside
//   wubrgc => Scryfall ignores the whole term => 400 "All of your terms were
//   ignored" — we mirror with warning + 0 results).
//   Counts are DISTINCT ORACLES in the visible pool; Scryfall's unique pool
//   hides a few extras beyond the otag model: minigame set_types and
//   art_series/front_card layouts (memorabilia, showcase art, DFT token sides)
//   plus individually-suppressed oracles. Fitted residuals vs live across 22
//   probed values: ≤ +92 (+0.3%), monotone in pool size = blocklist staleness.
// ---------------------------------------------------------------------------

/// `set_types` hidden from the `id:/unique` pool BEYOND `OTAG_HIDDEN_SET_TYPES`.
pub const ID_EXTRA_HIDDEN_SET_TYPES: &[&str] = &["minigame"];

/// layouts hidden from the `id:/unique` pool BEYOND `OTAG_HIDDEN_LAYOUTS`.
pub const ID_EXTRA_HIDDEN_LAYOUTS: &[&str] = &["art_series", "front_card"];

/// Oracles Scryfall suppresses from the unique-card pool (blocked content
/// added since the OTAG calibration snapshot + SLX gimmick counters).
pub const ID_BLOCKED_ORACLES: &[&str] = &[
    "a610c77c-fe31-4465-a1c1-392db4ce4ed1", // Cleanse
    "4692740f-be90-459f-8d90-c4ae71771595", // Crusade
    "b18b9869-8490-4875-a5bb-484c3299f2c5", // Jihad
    "2d22d905-2f30-426c-b610-e5579141da10", // Klement, Life Acolyte
    "c93db66e-7096-4085-84f2-990b46b1747b", // Lae'zel, Blessed Warrior
    "49f6e521-0624-4906-b88d-8a52d625e541", // Lulu, Helpful Hollyphant
    "d58fdb22-4ff3-4cd6-91c8-aaaa76f85071", // Rasaad, Radiant Monk
    "b33fc3cd-da49-46d7-9816-a2ea50fba2ce", // Red Mana
    "f55a5b8a-ee73-4248-90c7-d2456928448e", // Sticker sheet
    "f5ad2fc1-79c1-4d37-ad3e-e57e67ce2739", // Storm Counter
];

/// set codes that never make an oracle visible: acorn/comedy products, promo boxes,
/// Mystery Booster 2 test cards, Planechase/Archenemy products, vanguard, token
/// products, and pre-release (alpha/beta/summ) printings.
/// Calibrated against scryfall.com live result counts (see calib notes above).
pub const OTAG_HIDDEN_SETS: &[&str] = &[
    "2ed", "4bb", "4ed", "5ed", "6ed", "ced", "cei", "cmb1", "cmb2", "dci", "ddf", "ddp", "ddr",
    "fbb", "h17", "hho", "lea", "leb", "mb2", "me1", "me3", "oarc", "oe01", "ohop", "opc2", "opca",
    "past", "pcel", "pf24", "pf25", "pf26", "ph17", "ph18", "ph19", "ph20", "ph21", "ph22", "ph23",
    "phop", "phtr", "pl23", "pl26", "plg24", "plny", "plst", "pmic", "pmoa", "ppc1", "prm", "psdg",
    "pssc", "psus", "ptsnc", "punk", "pvan", "sum", "t2x2", "t2xm", "t30a", "t40k", "tacr", "taer",
    "tafc", "tafr", "takh", "tarb", "tbfz", "tbig", "tblb", "tblc", "tbng", "tbro", "tbth", "tc14",
    "tc15", "tc17", "tc18", "tc19", "tc20", "tc21", "tclb", "tcmm", "tcmr", "tcn2", "tdag", "tddi",
    "tdft", "tdgm", "tdmu", "tdom", "tdrc", "tdsc", "tdsk", "tecc", "tecl", "teld", "temn", "teoc",
    "teoe", "tfdc", "tfdn", "tfic", "tfin", "tfra", "tfrc", "tfth", "tgn3", "tgrn", "tgtc", "thob",
    "thou", "thp1", "thp2", "thp3", "tiko", "tinr", "tkhm", "tkld", "tktk", "tlcc", "tlci", "tltc",
    "tltr", "tm13", "tm14", "tm15", "tm19", "tm20", "tm21", "tm3c", "tmed", "tmh2", "tmh3", "tmic",
    "tmid", "tmkc", "tmkm", "tmm2", "tmm3", "tmoc", "tmom", "tmsc", "tmsh", "tncc", "tneo", "togw",
    "tonc", "tone", "tori", "totc", "totj", "totp", "tpca", "tpip", "trex", "trix", "trna", "troe",
    "trvr", "tscd", "tsnc", "tsoc", "tsoi", "tsos", "tspm", "tstx", "ttdc", "ttdm", "tthb", "tths",
    "ttla", "ttmc", "ttmt", "tunf", "tust", "tvoc", "tvow", "twar", "twho", "twoe", "txln", "unk",
    "wfin", "wmkm", "wmom", "wwoe",
];

/// Oracles Scryfall hides from default search despite normal-looking printings
/// (hbg digital special guests, blocked content). Calibrated per-oracle blocklist.
pub const OTAG_BLOCKED_ORACLES: &[&str] = &[
    "040cbd08-7c8c-46c4-9ab6-d7ec0c43f9d2",
    "051333e4-a826-46e8-a46e-1571078112fc",
    "0c595dc4-3692-424e-8699-9e8e663b32cc",
    "115d153e-4bdc-4fd6-81f8-0d77db7f657a",
    "1551e394-da71-460b-8878-812eb60506a6",
    "189a8465-ad45-43fc-a65e-728930a48524",
    "2807f9a9-34c2-4036-b726-312d2254ee7b",
    "29732de3-d41d-493a-9bad-6d38e8b6ea3f",
    "2d22d905-2f30-426c-b610-e5579141da10",
    "2dfc72ed-d2d4-4f89-a459-39d06839a257",
    "2ec14744-e633-4939-8047-7db447059fe8",
    "34524530-250e-4fab-b363-d2176d0061e0",
    "3695c512-3dc3-4a3d-8eae-33914c0c79db",
    "38528c64-ede7-4b6e-b55a-5a3342e34c68",
    "3953cf2b-f6b6-482f-b730-05185b40eab4", // Alora, Cheerful Swashbuckler,
    "3ed78e19-d512-4fca-83e9-ae68c5a28c07",
    "42d673ed-8398-4290-b43a-1ef753206c6c",
    "4692740f-be90-459f-8d90-c4ae71771595",
    "484e8e49-e604-4721-95a4-dd69eb11d4c6",
    "4b242289-b219-4eb1-b5d3-b92453091986",
    "52f1db63-3954-4f57-b9ea-edb9fc8b207d",
    "56cb1a5d-4256-467c-a185-8f3d31030158",
    "5ca4e8c4-8358-49be-bafb-85849bf9bd01",
    "5d86f79f-9982-4c89-ad8b-4d59fd76c940",
    "5e2a076b-3afd-432b-9246-c6a979c2b61d",
    "7108939e-521f-4a1a-b148-d83e38708a6a",
    "7a24b1ed-962b-42a6-b4dd-2979523050ff",
    "7d7e232f-e4f9-41db-a2d9-cfe88721b7a9",
    "817dda5d-acfd-47f6-ba57-b41b17db4821",
    "854ad486-0c59-4c57-9a76-ab1dff0ff37c",
    "8f788db4-21a0-4bb2-a162-bb4efe8e4a13",
    "94f849a3-39c8-4e9a-b359-cdeea1bf7ee2",
    "9e936885-0786-41b5-933a-d0953e751116",
    "a49f5823-23dd-497a-a557-3477fe764a72",
    "a5452a30-0661-4631-9620-cf669371a7aa",
    "a610c77c-fe31-4465-a1c1-392db4ce4ed1",
    "a65cb73e-d654-4975-8e6d-2842a0bae38d",
    "a74d6cb3-e2e0-4deb-8fce-971a341c1999",
    "ab2eb85c-a7ed-407e-b1b1-210735f8897c",
    "b18b9869-8490-4875-a5bb-484c3299f2c5",
    "b5c21cb0-95fc-4056-9c69-d1eba3bc853b",
    "ba2fdfb6-0a8b-440f-9582-1fa689f96720",
    "ba4721ba-a14d-43f0-9ee8-619e3f93666a",
    "bd276f47-63a1-49e8-9f6e-ed88ef3b9c45",
    "bf15a083-99ba-40e7-8cab-722ef1e39fb6",
    "c03efa9a-8107-4e2b-bf76-4924e491ade7",
    "c1cdb8fa-adae-47c1-a81d-d296590d8280",
    "d92b853b-433b-4c76-9d39-d6796be8adda",
    "d9fdfc38-ef02-4f36-8ad4-6432f2bd7253",
    "dd1960ae-7e67-42aa-a2eb-59205126aa11",
    "e0157b20-172e-4656-a70d-bb00510302fa",
    "e6b3028c-5ad6-4802-a414-3084ec02786e",
    "e8700eb2-881c-45f7-8ff4-760cfa5edea5",
    "f1bcc02f-c57e-4472-b3fa-9869a0a3e9f1",
    "f5f80c00-464b-4758-897a-b0c5ebfc7488",
    "f84bcd39-243d-4531-8320-48d6258d8833",
];

/// Calibrated visibility rule (per oracle, conditions evaluated INDEPENDENTLY
/// across all of the oracle's bulk printings): the oracle is visible iff it
/// has >=1 printing whose `set_type` is not hidden AND >=1 printing whose layout
/// is not hidden AND >=1 printing whose set code is not hidden.
#[inline]
pub fn otag_good_set_type(set_type: &str) -> bool {
    !OTAG_HIDDEN_SET_TYPES.contains(&set_type)
}

#[inline]
pub fn otag_good_layout(layout: &str) -> bool {
    !OTAG_HIDDEN_LAYOUTS.contains(&layout)
}

#[inline]
pub fn otag_good_set_code(set_code: &str) -> bool {
    !OTAG_HIDDEN_SETS.contains(&set_code)
}

/// `id:/unique`-pool variants: otag list + the extras proven by the live diffs.
#[inline]
pub fn id_good_set_type(set_type: &str) -> bool {
    otag_good_set_type(set_type) && !ID_EXTRA_HIDDEN_SET_TYPES.contains(&set_type)
}

#[inline]
pub fn id_good_layout(layout: &str) -> bool {
    otag_good_layout(layout) && !ID_EXTRA_HIDDEN_LAYOUTS.contains(&layout)
}

/// otag value normalization: lowercase, spaces/underscores -> hyphens, collapsed.
pub fn normalize_otag_value(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut prev_hyphen = false;
    for c in v.trim().chars() {
        if c == ' ' || c == '_' || c == '-' {
            if !prev_hyphen && !out.is_empty() {
                out.push('-');
            }
            prev_hyphen = true;
        } else {
            out.extend(c.to_lowercase());
            prev_hyphen = false;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}
