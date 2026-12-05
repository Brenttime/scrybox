//! Per-line bulk parser: one JSONL printing record -> owned [`RawC`]
//! intermediate (flags, codes, interned-string payloads) for the loader.
//!
//! [`parse_line`] is the orchestrator; every field family (legalities,
//! prices, enum codes, colour masks, flag words, flags2 predicates) is an
//! extracted helper so each parity rule reads as a named unit.

use super::flags::{
    has_hybrid_pip, BD_BLACK, BD_BORDERLESS, BD_GOLD, BD_SILVER, BD_WHITE, BD_YELLOW, F2_ALLCT,
    F2_ANGEL, F2_BEAR, F2_BG_ANY, F2_CBC, F2_CLASS_OUTLAW, F2_CLASS_PARTY, F2_COMPANION,
    F2_CRE_MAIN, F2_FRENCH, F2_HIDDEN, F2_HIST_WORD, F2_HYBRID, F2_LAND_MAIN, F2_LEGCRE_ANY,
    F2_LEG_MAIN, F2_MAIN_TEXT, F2_MELDTEXT, F2_NAME_SLASH, F2_PW_ANY, F2_PW_MAIN, F2_SC_PREVIEW,
    F2_TOKEN, F2_VANILLA, F2_VEH_MAIN, FFX_LIST, FIN_ETCHED, FIN_FOIL, FIN_NONFOIL, FORMATS,
    FR_1993, FR_1997, FR_2003, FR_2015, FR_FUTURE, F_ARTIFACT, F_BASIC, F_BATTLE, F_BOOSTER_FLAG,
    F_COLORLESS, F_CREATURE, F_DFC, F_DIGITAL, F_ENCHANTMENT, F_FULLART, F_GAMECHANGER,
    F_HAS_FACES, F_HAS_IND, F_HAS_TEXT, F_HAS_WM, F_HIRES, F_INSTANT, F_LAND, F_LEGENDARY,
    F_MULTICOLORED, F_OVERSIZED, F_PERMANENT, F_PLANESWALKER, F_PREVIEW, F_PROMO, F_RESERVED,
    F_SNOW, F_SORCERY, F_SPELL, F_SPOTLIGHT, F_TEXTLESS, F_VANILLA, G_ARENA, G_MTGO, G_PAPER, PR_C,
    ST_ACORN, ST_ARENA, ST_CIRCLE, ST_HEART, ST_NONE, ST_OVAL, ST_TRIANGLE,
};
use super::helpers::{
    color_mask, legality_code, norm_name_text, num_of, parse_cn, parse_released, pt_num,
    rarity_rank, str_of,
};
use super::text::for_each_token;
use super::types::pack_face_nums;
use super::vocab::{fv_printing_ok, is_hidden_set_code, json_is_preview};
use serde_json::Value;

/// Owned intermediate record (per line, parsed in parallel).
pub(crate) struct RawC {
    pub(crate) id: String,
    pub(crate) oracle_id: String,
    pub(crate) name: String,
    pub(crate) set: String,
    pub(crate) set_name: String,
    pub(crate) set_type: String,
    pub(crate) collector_number: String,
    pub(crate) cn_key: String,
    pub(crate) type_line: String,
    pub(crate) mana_cost: String,
    /// `mana_cost` with DFC face costs joined by " /// " (`m:/ManaSyms` search:
    /// this dump stores back/front costs on the faces).
    pub(crate) mana_cost_all: String,
    pub(crate) oracle_text: String,
    pub(crate) artist: String,
    pub(crate) keywords_joined: String,
    pub(crate) layout: String,
    pub(crate) img_small: String,
    pub(crate) img_normal: String,
    pub(crate) uri: String,
    pub(crate) colors: u8,
    pub(crate) ci: u8,
    pub(crate) face_pack: u64,
    pub(crate) rarity: u8,
    pub(crate) cmc: f32,
    pub(crate) power: f32,
    pub(crate) toughness: f32,
    /// printed power/toughness text, served verbatim when it holds a `*`.
    pub(crate) power_txt: String,
    pub(crate) toughness_txt: String,
    pub(crate) loyalty: f32,
    pub(crate) def: f32,
    pub(crate) legal: u64,
    pub(crate) flags: u32,
    pub(crate) flags2: u64,
    pub(crate) reprint: bool,
    pub(crate) atypical: bool,
    pub(crate) masterpiece: bool,
    pub(crate) face_pow: u64,
    pub(crate) face_tou: u64,
    pub(crate) face_loy: u64,
    pub(crate) face_def: u64,
    pub(crate) cn_val: u32,
    pub(crate) released: u32,
    pub(crate) prices: [f32; 5],
    pub(crate) edhrec: u32,
    pub(crate) lang: String,
    pub(crate) flavor: String,
    /// Parity w7 (borrow A2): punctuation-folded lowercase 'name `flavor_name`'
    /// — the search haystack for bare pow*/tou* name-text wildcards.
    pub(crate) name_text: String,
    pub(crate) watermark: String,
    pub(crate) illustration: String,
    pub(crate) ptypes: String,
    pub(crate) stamp: u8,
    pub(crate) border: u8,
    pub(crate) frame: u8,
    pub(crate) games: u8,
    pub(crate) finishes: u8,
    pub(crate) produced: u8,
    pub(crate) ffx: u32,
}

/// Field families parsed before the flag words are computed: everything the
/// `flags`/`flags2` predicates and the final [`RawC`] assembly read.
struct Parsed {
    legal: u64,
    prices: [f32; 5],
    edhrec: u32,
    lang: String,
    flavor: String,
    watermark: String,
    illustration: String,
    ptypes: String,
    stamp: u8,
    border: u8,
    frame: u8,
    games: u8,
    finishes: u8,
    produced: u8,
    ffx: u32,
    img_small: String,
    img_normal: String,
    type_line: String,
    type_tokens: Vec<String>,
    oracle_text: String,
    layout: String,
    keywords_joined: String,
    colors: u8,
    ci: u8,
    face_pack: u64,
    scryfall_preview: bool,
}

/// Inputs for the derived `flags2` predicate word.
struct Flags2Ctx<'a> {
    v: &'a Value,
    layout: &'a str,
    keywords_joined: &'a str,
    faces_arr: &'a [Value],
    type_line: &'a str,
    main_words: &'a [String],
    any_words: &'a [String],
    top_type_words: &'a [String],
    main_text: &'a str,
    joined_text: &'a str,
    raw_top_ot: &'a str,
    mana_cost: &'a str,
    scryfall_preview: bool,
}

/// One printing's P/T/cmc triple (top level or a face), for the is:bear rule.
type PtRow = (Option<f64>, Option<f64>, Option<f64>);

pub(crate) fn parse_line(line: &str) -> Option<RawC> {
    let v: Value = serde_json::from_str(line).ok()?;
    let mut p = parse_field_families(&v);
    let faces_arr: Vec<Value> = v
        .get("card_faces")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mana_cost = str_of(&v, "mana_cost").to_string();
    let (flags, scryfall_preview) = compute_flag_word(&p, &v);
    // flags2 reads scryfall_preview below — assign before that call.
    p.scryfall_preview = scryfall_preview;
    let flags2 = compute_flag_word2(&p, &v, &faces_arr, &mana_cost);
    let (atypical, masterpiece) = atypical_masterpiece(&v);
    let derived = DerivedFlags {
        flags,
        flags2,
        atypical,
        masterpiece,
    };
    Some(assemble_raw_c(&v, p, &derived, mana_cost, &faces_arr))
}

/// Derived words consumed by the final [`RawC`] assembly.
struct DerivedFlags {
    flags: u32,
    flags2: u64,
    atypical: bool,
    masterpiece: bool,
}

/// ---- flag word 1: type-line / colour / oracle-text / attribute bits ----
/// Returns the flag word plus the `is:preview` bit; the caller assigns it to
/// `Parsed::scryfall_preview` before `flags2` reads it.
fn compute_flag_word(p: &Parsed, v: &Value) -> (u32, bool) {
    let has = |tok: &str| p.type_tokens.iter().any(|t| t == tok);
    let mut flags = 0u32;
    flags |= type_flags(has);
    flags |= colour_flags(p.colors);
    flags |= vanilla_flag(has, &p.oracle_text);
    flags |= has_text_flag(&p.oracle_text);
    let mut scryfall_preview = false;
    flags |= attribute_flags(v, &p.watermark);
    flags |= preview_flags(v, &mut scryfall_preview);
    flags |= layout_flags(v, &p.layout);
    (flags, scryfall_preview)
}

/// ---- flag word 2: derived predicates calibrated against live Scryfall ----
fn compute_flag_word2(p: &Parsed, v: &Value, faces_arr: &[Value], mana_cost: &str) -> u64 {
    let main_tl: String = p.type_line.split("//").next().unwrap_or("").to_string();
    let mut main_words: Vec<String> = Vec::new();
    for_each_token(&main_tl.to_lowercase(), 2, &mut |t| {
        main_words.push(t.to_string());
    });
    let any_words = any_face_words(faces_arr, &p.type_tokens);
    let main_text: String = faces_arr
        .first()
        .map_or_else(|| p.oracle_text.clone(), |f| face_str(f, "oracle_text"));
    let raw_top_ot = str_of(v, "oracle_text").to_string();
    let joined_text = p.oracle_text.to_lowercase();
    let ctx = Flags2Ctx {
        v,
        layout: &p.layout,
        keywords_joined: &p.keywords_joined,
        faces_arr,
        type_line: &p.type_line,
        main_words: &main_words,
        any_words: &any_words,
        top_type_words: &p.type_tokens,
        main_text: &main_text,
        joined_text: &joined_text,
        raw_top_ot: &raw_top_ot,
        mana_cost,
        scryfall_preview: p.scryfall_preview,
    };
    flags2_bits(&ctx)
}

/// `illustration_id` when present, else the normal image uri (the loader
/// interns whichever payload the print carries). Takes both strings by value
/// so the chosen one moves out without a clone.
fn illustration_payload(illustration: String, img_normal: String) -> String {
    if illustration.is_empty() {
        img_normal
    } else {
        illustration
    }
}

/// Field-by-field projection of the parsed JSONL record onto [`RawC`].
fn assemble_raw_c(
    v: &Value,
    p: Parsed,
    d: &DerivedFlags,
    mana_cost: String,
    faces_arr: &[Value],
) -> RawC {
    let mc_all = mana_cost_all(v, &mana_cost);
    let fnums = pack_face_nums(faces_arr);
    let illustration = illustration_payload(p.illustration, p.img_normal.clone());
    RawC {
        id: str_of(v, "id").to_string(),
        oracle_id: str_of(v, "oracle_id").to_string(),
        name: str_of(v, "name").to_string(),
        name_text: norm_name_text(str_of(v, "name"), str_of(v, "flavor_name")),
        set: str_of(v, "set").to_string(),
        set_name: str_of(v, "set_name").to_string(),
        set_type: str_of(v, "set_type").to_string(),
        collector_number: str_of(v, "collector_number").to_string(),
        cn_key: collector_key(v),
        type_line: p.type_line,
        mana_cost,
        mana_cost_all: mc_all,
        oracle_text: p.oracle_text,
        artist: str_of(v, "artist").to_string(),
        keywords_joined: p.keywords_joined,
        layout: p.layout,
        img_small: p.img_small,
        img_normal: p.img_normal,
        uri: str_of(v, "scryfall_uri").to_string(),
        colors: p.colors,
        ci: p.ci,
        face_pack: p.face_pack,
        rarity: rarity_rank(str_of(v, "rarity")),
        cmc: v.get("cmc").map_or(f32::NAN, num_of),
        power: pt_num(v.get("power")),
        toughness: pt_num(v.get("toughness")),
        power_txt: str_of(v, "power").to_string(),
        toughness_txt: str_of(v, "toughness").to_string(),
        loyalty: pt_num(v.get("loyalty")),
        def: face_defense(v),
        legal: p.legal,
        flags: d.flags,
        flags2: d.flags2,
        reprint: bool_of(v, "reprint"),
        atypical: d.atypical,
        masterpiece: d.masterpiece,
        face_pow: fnums.0,
        face_tou: fnums.1,
        face_loy: fnums.2,
        face_def: fnums.3,
        cn_val: parse_cn(str_of(v, "collector_number")),
        released: parse_released(str_of(v, "released_at")),
        prices: p.prices,
        edhrec: p.edhrec,
        lang: p.lang,
        flavor: p.flavor,
        watermark: p.watermark,
        illustration,
        ptypes: p.ptypes,
        stamp: p.stamp,
        border: p.border,
        frame: p.frame,
        games: p.games,
        finishes: p.finishes,
        produced: p.produced,
        ffx: p.ffx,
    }
}

/// Parse every independent field family in bulk-stream order.
fn parse_field_families(v: &Value) -> Parsed {
    let type_line = str_of(v, "type_line").to_string();
    let mut type_tokens = Vec::new();
    for_each_token(&type_line.to_lowercase(), 2, &mut |t| {
        type_tokens.push(t.to_string());
    });
    let raw_top_ot = str_of(v, "oracle_text").to_string();
    let oracle_text = match joined_face_text(v) {
        Some(joined) if raw_top_ot.trim().is_empty() => joined,
        _ => raw_top_ot,
    };
    let (colors, ci, face_pack) = colour_profile(v);
    let (img_small, img_normal) = parse_images(v);
    Parsed {
        legal: parse_legalities(v),
        prices: parse_prices(v),
        edhrec: v
            .get("edhrec_rank")
            .and_then(Value::as_u64)
            .map_or(u32::MAX, |x| u32::try_from(x).unwrap_or(u32::MAX)),
        lang: parse_lang(v),
        flavor: parse_flavor(v),
        watermark: parse_watermark(v),
        illustration: str_of(v, "illustration_id").to_string(),
        ptypes: parse_promo_types(v),
        stamp: stamp_code(str_of(v, "security_stamp")),
        border: border_code(str_of(v, "border_color")),
        frame: frame_code(str_of(v, "frame")),
        games: parse_games(v),
        finishes: parse_finishes(v),
        produced: parse_produced(v),
        ffx: parse_frame_effects(v),
        img_small,
        img_normal,
        type_line,
        type_tokens,
        oracle_text,
        layout: str_of(v, "layout").to_string(),
        keywords_joined: parse_keywords(v),
        colors,
        ci,
        face_pack,
        scryfall_preview: false,
    }
}

/// P/T/* rendering: defense falls back to the first face's defense (DFCs).
fn face_defense(v: &Value) -> f32 {
    v.get("defense")
        .map(num_of)
        .or_else(|| {
            v.get("card_faces")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|fc| fc.get("defense"))
                .map(num_of)
        })
        .unwrap_or(f32::NAN)
}

/// Packed 2-bits-per-format legality word.
fn parse_legalities(v: &Value) -> u64 {
    let mut legal = 0u64;
    if let Some(m) = v.get("legalities").and_then(Value::as_object) {
        for (fi, f) in FORMATS.iter().enumerate() {
            if let Some(st) = m.get(*f).and_then(Value::as_str) {
                legal |= u64::from(legality_code(st)) << (fi as u32 * 2);
            }
        }
    }
    legal
}

/// String- or number-priced JSON into the fixed price row (NAN = absent).
fn parse_prices(v: &Value) -> [f32; 5] {
    let mut prices = [f32::NAN; 5];
    let Some(pr) = v.get("prices") else {
        return prices;
    };
    for (i, k) in ["usd", "usd_foil", "tix", "eur", "eur_foil"]
        .iter()
        .enumerate()
    {
        match pr.get(*k) {
            Some(Value::String(s)) => {
                if let Ok(x) = s.parse::<f32>() {
                    prices[i] = x;
                }
            }
            Some(Value::Number(n)) => {
                if let Some(x) = n.as_f64() {
                    prices[i] = x as f32;
                }
            }
            _ => {}
        }
    }
    prices
}

/// Two-letter language code, defaulting to "en" when absent.
fn parse_lang(v: &Value) -> String {
    let l = str_of(v, "lang").to_lowercase();
    if l.is_empty() {
        "en".to_string()
    } else {
        l
    }
}

/// Lowercased flavour text; DFC prints store it per face, joined by a space.
fn parse_flavor(v: &Value) -> String {
    let mut flavor = str_of(v, "flavor_text").to_lowercase();
    if !flavor.trim().is_empty() {
        return flavor;
    }
    if let Some(faces) = v.get("card_faces").and_then(Value::as_array) {
        let joined: Vec<String> = faces
            .iter()
            .filter_map(|f| f.get("flavor_text").and_then(Value::as_str))
            .filter(|t| !t.trim().is_empty())
            .map(str::to_lowercase)
            .collect();
        flavor = joined.join(" ");
    }
    flavor
}

/// Lowercased watermark; DFC/modals carry watermark on `card_faces[]`, not
/// top level. Wave-5 item 2: top-level ∪ face-level watermarks = 4,701
/// distinct oracles — EXACTLY upstream has:watermark (4,701); top-level
/// alone is 4,610, and the engine counted 4,567 after gating.
fn parse_watermark(v: &Value) -> String {
    let mut watermark = str_of(v, "watermark").to_lowercase();
    if !watermark.is_empty() {
        return watermark;
    }
    if let Some(faces) = v.get("card_faces").and_then(Value::as_array) {
        for f in faces {
            let fw = f.get("watermark").and_then(Value::as_str).unwrap_or("");
            if !fw.is_empty() {
                watermark = fw.to_lowercase();
                break;
            }
        }
    }
    watermark
}

/// `promo_types` joined as ",a,b" for the `ptype_idx` index.
fn parse_promo_types(v: &Value) -> String {
    let mut s = String::new();
    if let Some(a) = v.get("promo_types").and_then(Value::as_array) {
        for x in a {
            if let Some(t) = x.as_str() {
                s.push(',');
                s.push_str(&t.to_lowercase());
            }
        }
    }
    s
}

fn stamp_code(s: &str) -> u8 {
    match s {
        "oval" => ST_OVAL,
        "triangle" => ST_TRIANGLE,
        "arena" => ST_ARENA,
        "acorn" => ST_ACORN,
        "circle" => ST_CIRCLE,
        "heart" => ST_HEART,
        _ => ST_NONE,
    }
}

fn border_code(s: &str) -> u8 {
    match s {
        "white" => BD_WHITE,
        "silver" => BD_SILVER,
        "gold" => BD_GOLD,
        "borderless" => BD_BORDERLESS,
        "yellow" => BD_YELLOW,
        _ => BD_BLACK,
    }
}

fn frame_code(s: &str) -> u8 {
    match s {
        "2003" => FR_2003,
        "1997" => FR_1997,
        "1993" => FR_1993,
        "future" => FR_FUTURE,
        _ => FR_2015,
    }
}

fn parse_games(v: &Value) -> u8 {
    let mut games = 0u8;
    if let Some(a) = v.get("games").and_then(Value::as_array) {
        for x in a {
            match x.as_str().unwrap_or("") {
                "paper" => games |= G_PAPER,
                "mtgo" => games |= G_MTGO,
                "arena" => games |= G_ARENA,
                _ => {}
            }
        }
    }
    games
}

fn parse_finishes(v: &Value) -> u8 {
    let mut finishes = 0u8;
    if bool_of(v, "nonfoil") {
        finishes |= FIN_NONFOIL;
    }
    if bool_of(v, "foil") {
        finishes |= FIN_FOIL;
    }
    if let Some(a) = v.get("finishes").and_then(Value::as_array) {
        for x in a {
            match x.as_str().unwrap_or("") {
                "etched" => finishes |= FIN_ETCHED,
                "foil" => finishes |= FIN_FOIL,
                "nonfoil" => finishes |= FIN_NONFOIL,
                _ => {}
            }
        }
    }
    finishes
}

/// `produced_mana` bitmask: W U B R G + colorless.
fn parse_produced(v: &Value) -> u8 {
    let mut produced = 0u8;
    let Some(a) = v.get("produced_mana").and_then(Value::as_array) else {
        return produced;
    };
    for x in a {
        match x.as_str().unwrap_or("") {
            "W" => produced |= 1,
            "U" => produced |= 2,
            "B" => produced |= 4,
            "R" => produced |= 8,
            "G" => produced |= 16,
            "C" => produced |= PR_C,
            _ => {}
        }
    }
    produced
}

/// `frame_effects` bitset over `FFX_LIST`.
fn parse_frame_effects(v: &Value) -> u32 {
    let mut ffx = 0u32;
    let Some(a) = v.get("frame_effects").and_then(Value::as_array) else {
        return ffx;
    };
    for x in a {
        if let Some(t) = x.as_str() {
            if let Some(p) = FFX_LIST.iter().position(|e| *e == t) {
                ffx |= 1u32 << p;
            }
        }
    }
    ffx
}

/// Image URIs: top-level, else first face that has them (DFCs).
fn parse_images(v: &Value) -> (String, String) {
    let mut img_small = String::new();
    let mut img_normal = String::new();
    if let Some(im) = v.get("image_uris").filter(|x| !x.is_null()) {
        img_small = str_of(im, "small").to_string();
        img_normal = str_of(im, "normal").to_string();
    }
    if !img_normal.is_empty() {
        return (img_small, img_normal);
    }
    if let Some(faces) = v.get("card_faces").and_then(Value::as_array) {
        for f in faces {
            if let Some(im) = f.get("image_uris").filter(|x| !x.is_null()) {
                let n = str_of(im, "normal");
                if !n.is_empty() {
                    img_small = str_of(im, "small").to_string();
                    img_normal = n.to_string();
                    break;
                }
            }
        }
    }
    (img_small, img_normal)
}

/// keywords joined with '|' — keeps multi-word keyword PHRASE boundaries
/// intact ("Double|Double strike" must not re-tokenize as words).
fn parse_keywords(v: &Value) -> String {
    v.get("keywords")
        .and_then(Value::as_array)
        .map_or_else(String::new, |a| {
            a.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("|")
        })
}

/// DFC prints in this dump put the oracle text on the faces; join them with
/// " /// ". None when there are no faces at all (caller keeps the top-level
/// value, matching the original empty-text fallback).
fn joined_face_text(v: &Value) -> Option<String> {
    let faces = v.get("card_faces").and_then(Value::as_array)?;
    let joined: Vec<&str> = faces
        .iter()
        .filter_map(|f| f.get("oracle_text").and_then(Value::as_str))
        .filter(|t| !t.trim().is_empty())
        .collect();
    Some(joined.join(" /// "))
}

/// Stripped face string accessor (empty string when absent).
fn face_str(f: &Value, k: &str) -> String {
    f.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

/// Stripped face number accessor (string-"2.5" or JSON number).
fn face_num(f: &Value, k: &str) -> Option<f64> {
    match f.get(k) {
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(Value::Number(n)) => n.as_f64(),
        _ => None,
    }
}

/// Top-level number field (string-"2.5" or JSON number).
fn top_num(v: &Value, k: &str) -> Option<f64> {
    match v.get(k) {
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(Value::Number(n)) => n.as_f64(),
        _ => None,
    }
}

/// Top-level bool field with absent/null treated as false.
fn bool_of(v: &Value, k: &str) -> bool {
    v.get(k).is_some_and(|x| x.as_bool().unwrap_or(false))
}

/// Type-line words over all faces (any-face matching pool); falls back to
/// the top-level type-line tokens for single-faced prints.
fn any_face_words(faces_arr: &[Value], top_tokens: &[String]) -> Vec<String> {
    if faces_arr.is_empty() {
        return top_tokens.to_vec();
    }
    let mut any_words = Vec::new();
    for f in faces_arr {
        for_each_token(&face_str(f, "type_line").to_lowercase(), 2, &mut |t| {
            any_words.push(t.to_string());
        });
    }
    any_words
}

/// (`colors`, `color_identity`, `face_pack`) with the DFC face-union parity rules.
fn colour_profile(v: &Value) -> (u8, u8, u64) {
    let mut colors = top_colour_mask(v, "colors");
    let mut ci = top_colour_mask(v, "color_identity");
    // Upstream c:/ci:/is:mono see the card's FULL colour profile — for DFC
    // prints this dump stores only the front face at top level, so union in
    // every face's colors/color_identity (Delver of Secrets is U+R upstream,
    // not U). Golden: c:w ours 7085 vs upstream 7179; ci:gu 873 vs 13276.
    let top_colors = colors;
    if (colors | ci).count_ones() < 5 {
        if let Some(faces) = v.get("card_faces").and_then(Value::as_array) {
            colors |= face_union_mask(faces, "colors");
            ci |= face_union_mask(faces, "color_identity");
        }
    }
    (colors, ci, face_pack(v, top_colors))
}

fn top_colour_mask(v: &Value, key: &str) -> u8 {
    let list: Vec<String> = v
        .get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    color_mask(&list)
}

fn face_union_mask(faces: &[Value], key: &str) -> u8 {
    let list: Vec<String> = faces
        .iter()
        .filter_map(|f| f.get(key).and_then(Value::as_array))
        .flat_map(|a| a.iter().filter_map(Value::as_str).map(String::from))
        .collect();
    color_mask(&list)
}

/// Per-face colour masks (5 bits/slot, max 8) for ANY-FACE superset
/// matching: upstream bare c:wb wants >=1 face containing both colours,
/// not the union mask (golden c:wb 626 vs union 639; c:rw 688 vs 699;
/// c:gu 645 vs 657).
fn face_pack(v: &Value, top_colors: u8) -> u64 {
    let mut masks: Vec<u8> = vec![top_colors];
    if let Some(faces) = v.get("card_faces").and_then(Value::as_array) {
        for f in faces {
            let list: Vec<String> = f
                .get("colors")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            masks.push(color_mask(&list));
        }
    }
    let mut packed = 0u64;
    for (k, m) in masks.iter().take(8).enumerate() {
        packed |= (u64::from(*m) & 31) << (5 * u32::try_from(k).unwrap_or(0));
    }
    packed
}

/// Type-line membership bits (land/permanent/spell/supertypes/card types).
fn type_flags(has: impl Fn(&str) -> bool) -> u32 {
    let mut flags = 0u32;
    // Scryfall semantics: is:permanent = can enter the battlefield =
    // artifact/creature/enchantment/land/planeswalker/battle (any subtype
    // combo: Artifact Land, Creature Land, Host, Kingdom…); instants and
    // sorceries are never permanents. is:spell = castable = same set minus
    // lands, plus instant/sorcery. Conspiracy/Contraption/Vanguard/etc.
    // types are neither.
    let perm = has("artifact")
        || has("creature")
        || has("enchantment")
        || has("land")
        || has("planeswalker")
        || has("battle");
    let castable = has("artifact")
        || has("creature")
        || has("enchantment")
        || has("instant")
        || has("sorcery")
        || has("planeswalker")
        || has("battle");
    let table: [(&str, u32); 11] = [
        ("land", F_LAND),
        ("creature", F_CREATURE),
        ("legendary", F_LEGENDARY),
        ("basic", F_BASIC),
        ("snow", F_SNOW),
        ("artifact", F_ARTIFACT),
        ("enchantment", F_ENCHANTMENT),
        ("planeswalker", F_PLANESWALKER),
        ("battle", F_BATTLE),
        ("instant", F_INSTANT),
        ("sorcery", F_SORCERY),
    ];
    for (tok, bit) in table {
        if has(tok) {
            flags |= bit;
        }
    }
    if perm && !has("instant") && !has("sorcery") {
        flags |= F_PERMANENT;
    }
    if castable {
        flags |= F_SPELL;
    }
    flags
}

fn colour_flags(colors: u8) -> u32 {
    let mut flags = 0u32;
    if colors.count_ones() > 1 {
        flags |= F_MULTICOLORED;
    }
    if colors == 0 {
        flags |= F_COLORLESS;
    }
    flags
}

/// is:vanilla — nonlegendary creature without planeswalker and no rules text.
fn vanilla_flag(has: impl Fn(&str) -> bool, oracle_text: &str) -> u32 {
    if has("creature") && !has("planeswalker") && oracle_text.trim().is_empty() && !has("legendary")
    {
        F_VANILLA
    } else {
        0
    }
}

fn has_text_flag(oracle_text: &str) -> u32 {
    if oracle_text.trim().is_empty() {
        0
    } else {
        F_HAS_TEXT
    }
}

/// Scryfall-side boolean attributes + indicator/watermark/faces presence.
fn attribute_flags(v: &Value, watermark: &str) -> u32 {
    let mut flags = 0u32;
    let bool_bits: [(&str, u32); 10] = [
        ("reserved", F_RESERVED),
        ("game_changer", F_GAMECHANGER),
        ("story_spotlight", F_SPOTLIGHT),
        ("booster", F_BOOSTER_FLAG),
        ("highres_image", F_HIRES),
        ("full_art", F_FULLART),
        ("textless", F_TEXTLESS),
        ("digital", F_DIGITAL),
        ("promo", F_PROMO),
        ("oversized", F_OVERSIZED),
    ];
    for (key, bit) in bool_bits {
        if bool_of(v, key) {
            flags |= bit;
        }
    }
    if !watermark.is_empty() {
        flags |= F_HAS_WM;
    }
    if has_color_indicator(v) {
        flags |= F_HAS_IND;
    }
    if v.get("card_faces")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        flags |= F_HAS_FACES;
    }
    flags
}

/// Parity w7 (borrow A3): `has:color_indicator` = ∃ printing whose
/// `color_indicator[]` is nonempty OR any `card_faces[i].color_indicator[]`
/// nonempty (transform/ADVENTURE backs carry the indicator only on the
/// face; the top-level key is absent). w7 replay 362/362 exact vs the
/// cached goldens — top-level-only returned 39. Empty arrays don't count.
fn has_color_indicator(v: &Value) -> bool {
    let ci_nonempty = |x: &Value| -> bool {
        x.get("color_indicator")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
    };
    let face_ci = v
        .get("card_faces")
        .and_then(Value::as_array)
        .is_some_and(|fs| fs.iter().any(ci_nonempty));
    ci_nonempty(v) || face_ci
}

/// Parity w7 (borrow A1): bulk 'preview' is an OBJECT ({source,
/// `previewed_at`,…}) on previewed prints, not a bool — the old `as_bool()`
/// test never fired, silently disabling preview suppression.
/// present-but-null/false = not a preview (bulk carries preview:false
/// widely). Sets `scryfall_preview` when the preview source mentions
/// Scryfall (consumed once flags2 exists — `F2_SC_PREVIEW`).
fn preview_flags(v: &Value, scryfall_preview: &mut bool) -> u32 {
    if !json_is_preview(v.get("preview")) {
        return 0;
    }
    if v.get("preview")
        .and_then(|p| p.get("source"))
        .and_then(Value::as_str)
        .is_some_and(|s| s.to_ascii_lowercase().contains("scryfall"))
    {
        *scryfall_preview = true;
    }
    F_PREVIEW
}

/// DFC family flag: any non-empty `card_faces` OR a two-sided layout.
fn layout_flags(v: &Value, layout: &str) -> u32 {
    let has_faces = v
        .get("card_faces")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let two_sided = matches!(
        layout,
        "transform" | "modal_dfc" | "meld" | "double_faced_token" | "flip"
    );
    if has_faces || two_sided {
        F_DFC
    } else {
        0
    }
}

/// All derived `flags2` predicates for one printing.
fn flags2_bits(c: &Flags2Ctx<'_>) -> u64 {
    let mut flags2 = 0u64;
    if c.scryfall_preview {
        flags2 |= F2_SC_PREVIEW;
    }
    if str_of(c.v, "set_type") == "token"
        || matches!(c.layout, "token" | "double_faced_token")
        || c.top_type_words.iter().any(|t| t == "token")
    {
        flags2 |= F2_TOKEN;
    }
    flags2 |= main_face_type_bits(c);
    flags2 |= any_face_type_bits(c);
    flags2 |= oracle_phrase_bits(c.joined_text);
    if has_hybrid_cost(c) {
        flags2 |= F2_HYBRID;
    }
    if has_legendary_creature_shape(c) {
        flags2 |= F2_LEGCRE_ANY;
    }
    if is_bear(c) {
        flags2 |= F2_BEAR;
    }
    if !c.main_text.trim().is_empty() {
        flags2 |= F2_MAIN_TEXT;
    }
    if has_main(c, "creature") && !has_main(c, "planeswalker") && c.main_text.trim().is_empty() {
        flags2 |= F2_VANILLA;
    }
    if str_of(c.v, "name").contains("//") {
        flags2 |= F2_NAME_SLASH;
    }
    if is_hidden_set_code(str_of(c.v, "set")) {
        flags2 |= F2_HIDDEN;
    }
    if is_companion_print(c) {
        flags2 |= F2_COMPANION;
    }
    if has_any(c, "angel") {
        flags2 |= F2_ANGEL;
    }
    if french_vanilla(c) {
        flags2 |= F2_FRENCH;
    }
    flags2
}

fn has_main(c: &Flags2Ctx<'_>, tok: &str) -> bool {
    c.main_words.iter().any(|t| t == tok)
}

fn has_any(c: &Flags2Ctx<'_>, tok: &str) -> bool {
    c.any_words.iter().any(|t| t == tok)
}

/// Main-face type-line bits.
fn main_face_type_bits(c: &Flags2Ctx<'_>) -> u64 {
    let mut f2 = 0u64;
    if has_main(c, "creature") {
        f2 |= F2_CRE_MAIN;
    }
    if has_main(c, "vehicle") || has_main(c, "spacecraft") {
        f2 |= F2_VEH_MAIN;
    }
    if has_main(c, "legendary") {
        f2 |= F2_LEG_MAIN;
    }
    if has_main(c, "planeswalker") {
        f2 |= F2_PW_MAIN;
    }
    if has_main(c, "land") {
        f2 |= F2_LAND_MAIN;
    }
    f2
}

/// Any-face type-line bits + class-family memberships.
fn any_face_type_bits(c: &Flags2Ctx<'_>) -> u64 {
    let mut f2 = 0u64;
    if has_any(c, "planeswalker") {
        f2 |= F2_PW_ANY;
    }
    if has_any(c, "background") {
        f2 |= F2_BG_ANY;
    }
    if has_any(c, "historic") {
        f2 |= F2_HIST_WORD;
    }
    if ["cleric", "warrior", "rogue", "wizard"]
        .iter()
        .any(|t| has_any(c, t))
    {
        f2 |= F2_CLASS_PARTY;
    }
    if [
        "assassin",
        "pirate",
        "rogue",
        "warlock",
        "bard",
        "mercenary",
        "trader",
    ]
    .iter()
    .any(|t| has_any(c, t))
    {
        f2 |= F2_CLASS_OUTLAW;
    }
    f2
}

/// Oracle-text phrase predicates (changeling / meld / can-be-commander).
fn oracle_phrase_bits(joined_text: &str) -> u64 {
    let mut f2 = 0u64;
    if joined_text.contains("all creature type") || joined_text.contains("every creature type") {
        f2 |= F2_ALLCT;
    }
    if joined_text.contains("meld") {
        f2 |= F2_MELDTEXT;
    }
    if joined_text.contains("can be your commander") {
        f2 |= F2_CBC;
    }
    f2
}

/// Parity w7 (borrow A6a): hybrid pips ({W/U}, {2/U}, {W/U/P}) on the
/// top-level OR any `card_faces[]` mana cost — is:hybrid quantifies over
/// faces (MDFC/modal backs carry their own hybrid costs; the old
/// `mana_norm` contains('/') arm also matched phyrexian {W/P} and missed
/// face costs entirely: 927 vs golden 624).
fn has_hybrid_cost(c: &Flags2Ctx<'_>) -> bool {
    has_hybrid_pip(c.mana_cost)
        || c.faces_arr
            .iter()
            .any(|f| has_hybrid_pip(&face_str(f, "mana_cost")))
}

/// Parity w7 (borrow A6c): legendary creature/vehicle on ONE face —
/// per-face word check (`LEG_MAIN` ∧ `CRE_MAIN` misses duel-deck cards
/// whose back face is the commander; `has_any()` word-union would
/// cross-faces and let a legendary land + nonlegendary creature leak).
fn has_legendary_creature_shape(c: &Flags2Ctx<'_>) -> bool {
    let mut tls: Vec<&str> = vec![c.type_line];
    let ftls: Vec<&str> = c
        .faces_arr
        .iter()
        .filter_map(|f| f.get("type_line").and_then(Value::as_str))
        .collect();
    tls.extend(ftls);
    tls.into_iter().any(|tl| {
        let tl_lc = tl.to_lowercase();
        let words: Vec<&str> = tl_lc
            .split(|ch: char| !ch.is_alphabetic())
            .filter(|x| !x.is_empty())
            .collect();
        let legend = words.contains(&"legendary");
        let shape = words
            .iter()
            .any(|w| *w == "creature" || *w == "vehicle" || *w == "spacecraft");
        legend && shape
    })
}

/// is:bear — some face (or top level) is a 2/2 creature/vehicle with mana
/// value 2.
fn is_bear(c: &Flags2Ctx<'_>) -> bool {
    let mut pts: Vec<PtRow> = vec![(
        top_num(c.v, "power"),
        top_num(c.v, "toughness"),
        top_num(c.v, "cmc"),
    )];
    for f in c.faces_arr {
        pts.push((
            face_num(f, "power"),
            face_num(f, "toughness"),
            face_num(f, "cmc"),
        ));
    }
    let shape222 = pts
        .iter()
        .any(|(p, t, m)| p == &Some(2.0) && t == &Some(2.0) && m == &Some(2.0));
    // Derive the creature-like test from the same main-face bits that set
    // F2_CRE_MAIN/F2_VEH_MAIN (which together cover creature, vehicle *and*
    // spacecraft), so the two rules can never drift apart again.
    let creatureish = main_face_type_bits(c) & (F2_CRE_MAIN | F2_VEH_MAIN) != 0
        || c.any_words.iter().any(|t| t == "creature");
    shape222 && creatureish
}

/// companion keyword on an expansion/core printing.
fn is_companion_print(c: &Flags2Ctx<'_>) -> bool {
    (str_of(c.v, "set_type") == "expansion" || str_of(c.v, "set_type") == "core")
        && c.keywords_joined
            .split_whitespace()
            .any(|k| k.eq_ignore_ascii_case("companion"))
}

/// Parity w7 (borrow A6b): is:frenchvanilla via the computed keyword
/// VOCAB (see `FV_VOCAB`) — ALL creature faces (main AND backs), every
/// oracle-text segment a vocab keyword phrase, and the card is not
/// vanilla (some creature face carries text or keywords). Replaces the
/// old main-face-only `keyword_only_text` heuristic (840 vs golden 1,094
/// DRIFT; replay with the vocab: 1,105, page-1 members all present).
fn french_vanilla(c: &Flags2Ctx<'_>) -> bool {
    let mut fv_faces: Vec<(&str, &str, bool)> = vec![(
        c.type_line,
        c.raw_top_ot,
        !c.keywords_joined.trim().is_empty(),
    )];
    let fv_ftls: Vec<(String, String, bool)> = c
        .faces_arr
        .iter()
        .map(|f| {
            (
                face_str(f, "type_line"),
                face_str(f, "oracle_text"),
                f.get("keywords")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty()),
            )
        })
        .collect();
    for (a, b, kw) in &fv_ftls {
        fv_faces.push((a.as_str(), b.as_str(), *kw));
    }
    fv_printing_ok(&fv_faces)
}

/// is:atypical / is:masterpiece print-level predicates (fit vs live
/// upstream unique:cards counts: atypical=10562, default=33488,
/// masterpiece=877, etched∩atypical=1018 — see scratch `fit_is.py`):
/// a print is "atypical" if it carries a variant frame treatment.
fn atypical_masterpiece(v: &Value) -> (bool, bool) {
    let mut atypical = false;
    let mut masterpiece = false;
    if let Some(a) = v.get("frame_effects").and_then(Value::as_array) {
        for x in a {
            match x.as_str().unwrap_or("") {
                "inverted" | "extendedart" | "showcase" | "serialized" | "invitational"
                | "prizemasterpiece" | "colorshifted" => atypical = true,
                "masterpiece" => {
                    atypical = true;
                    masterpiece = true;
                }
                _ => {}
            }
        }
    }
    match str_of(v, "frame") {
        "showcase" | "textless" | "inverted" | "extendedart" => atypical = true,
        _ => {}
    }
    if bool_of(v, "textless") {
        atypical = true;
    }
    if str_of(v, "set_type") == "masterpiece" {
        masterpiece = true;
    }
    if let Some(a) = v.get("promo_types").and_then(Value::as_array) {
        if a.iter().any(|x| x.as_str().unwrap_or("") == "masterpiece") {
            masterpiece = true;
        }
    }
    (atypical, masterpiece)
}

/// `collector_number` with trailing variant glyphs (★ ☆ ✺) and whitespace
/// trimmed — the (set, `cn_key`) twin-dedup key.
fn collector_key(v: &Value) -> String {
    str_of(v, "collector_number")
        .trim()
        .trim_end_matches(|c: char| {
            c == '\u{2605}' || c == '\u{2606}' || c == '\u{2730}' || c.is_whitespace()
        })
        .to_string()
}

/// `cost_all` = every printed cost of the card (top + each face) in one
/// " /// "-joined string: upstream `m:/ManaSyms` searches BOTH faces even
/// when the front has a cost (Transform // back-side costs matched m:).
fn mana_cost_all(v: &Value, mc: &str) -> String {
    let mut ps: Vec<String> = Vec::new();
    if !mc.trim().is_empty() {
        ps.push(mc.to_string());
    }
    if let Some(faces) = v.get("card_faces").and_then(Value::as_array) {
        for f in faces {
            if let Some(t) = f.get("mana_cost").and_then(Value::as_str) {
                if !t.trim().is_empty() {
                    ps.push(t.to_string());
                }
            }
        }
    }
    ps.join(" /// ")
}
