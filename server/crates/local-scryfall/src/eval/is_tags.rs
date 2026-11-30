//! `is:` tag evaluation (calibrated against upstream lists).

use super::scan;
use crate::index::{Card, Index};
use crate::index::{
    BD_BORDERLESS, F2_ALLCT, F2_BEAR, F2_BG_ANY, F2_CBC, F2_CLASS_OUTLAW, F2_CLASS_PARTY,
    F2_COMPANION, F2_CRE_MAIN, F2_FRENCH, F2_HIDDEN, F2_HIST_WORD, F2_HYBRID, F2_LAND_MAIN,
    F2_LEGCRE_ANY, F2_LEG_MAIN, F2_MAIN_TEXT, F2_MELDTEXT, F2_NAME_SLASH, F2_PW_ANY, F2_PW_MAIN,
    F2_TOKEN, F2_VANILLA, F2_VEH_MAIN, FFX_LIST, FIN_ETCHED, FIN_FOIL, FIN_NONFOIL, FR_1993,
    FR_1997, FR_2003, FR_2015, FR_FUTURE, F_ARTIFACT, F_BASIC, F_BATTLE, F_BOOSTER_FLAG,
    F_COLORLESS, F_CREATURE, F_DIGITAL, F_ENCHANTMENT, F_FULLART, F_GAMECHANGER, F_HIRES,
    F_INSTANT, F_LAND, F_LEGENDARY, F_MULTICOLORED, F_OVERSIZED, F_PERMANENT, F_PLANESWALKER,
    F_PREVIEW, F_PROMO, F_RESERVED, F_SNOW, F_SORCERY, F_SPELL, F_SPOTLIGHT, F_TEXTLESS, G_PAPER,
    L_LEGAL, ST_NONE,
};
use roaring::RoaringBitmap;

/// Fold the upstream aliases onto their canonical `is:` tag name.
fn normalize_is_tag(tag: &str) -> &str {
    match tag {
        "doublefaced" | "double-faced" => "dfc",
        "full-art" | "full" => "fullart",
        "artseries" => "art_series",
        "playtest" => "emergency",
        "cmdr" => "commander",
        "story_spotlight" => "spotlight",
        "flyer" => "flying",
        "chase" => "planechase",
        "canopy" => "canopyland",
        "highres" => "hires",
        other => other,
    }
}

/// Flag bit for the simple `is:` flag tags, if `t` is one.
fn is_flag_bits(t: &str) -> Option<u32> {
    match t {
        "land" => Some(F_LAND),
        "creature" => Some(F_CREATURE),
        "legendary" | "legend" => Some(F_LEGENDARY),
        "basic" => Some(F_BASIC),
        "snow" => Some(F_SNOW),
        "multicolored" => Some(F_MULTICOLORED),
        "colorless" => Some(F_COLORLESS),
        "fullart" => Some(F_FULLART),
        "textless" => Some(F_TEXTLESS),
        "digital" => Some(F_DIGITAL),
        "promo" => Some(F_PROMO),
        "oversized" => Some(F_OVERSIZED),
        "artifact" => Some(F_ARTIFACT),
        "enchantment" => Some(F_ENCHANTMENT),
        "planeswalker" => Some(F_PLANESWALKER),
        "battle" => Some(F_BATTLE),
        "instant" => Some(F_INSTANT),
        "sorcery" => Some(F_SORCERY),
        "reserved" => Some(F_RESERVED),
        "gamechanger" => Some(F_GAMECHANGER),
        "spotlight" => Some(F_SPOTLIGHT),
        "booster" => Some(F_BOOSTER_FLAG),
        "preview" => Some(F_PREVIEW),
        "hires" => Some(F_HIRES),
        _ => None,
    }
}

/// Pure flag-bit tags plus the `scryfallpreview` special case.
fn is_plain_flag_tag(t: &str, ix: &Index) -> Option<RoaringBitmap> {
    // Parity w7 (borrow A1): is:scryfallpreview = previewed BY Scryfall
    // and not yet released (bulk preview object source == Scryfall).
    // Upstream's 6 at capture time; the dump's 325 scryfall-sourced
    // previews have all released since, so the honest answer is 0.
    if t == "scryfallpreview" {
        return Some(scan(ix, |i| {
            let c = &ix.cards[i as usize];
            c.flags2 & crate::index::F2_SC_PREVIEW != 0 && c.released > ix.today
        }));
    }
    let f = is_flag_bits(t)?;
    Some(scan(ix, |i| ix.cards[i as usize].flags & f != 0))
}

/// keyword/type-token based tags (bulk tags omit crew/mutant/…).
fn keyword_tag_bitmap(ix: &Index, name: &str) -> RoaringBitmap {
    ix.type_tokens
        .get(name)
        .or_else(|| ix.text_tokens.get(name))
        .cloned()
        .unwrap_or_default()
}

fn is_keyword_token_tag(t: &str, ix: &Index) -> Option<RoaringBitmap> {
    match t {
        "flying" | "crew" | "mutant" | "conjure" | "ice" | "tile" | "lesson" | "miracle"
        | "changeling" | "spree" | "saga" | "contraption" => Some(keyword_tag_bitmap(ix, t)),
        _ => None,
    }
}

/// sheets that are neither castable spells nor permanents on Scryfall's
/// default search (token sheets, art series, planar/scheme/vanguard…).
fn non_aux(ix: &Index, c: &Card) -> bool {
    c.flags2 & F2_TOKEN == 0
        && !matches!(
            &ix.strings[c.layout as usize],
            "token"
                | "art_series"
                | "emblem"
                | "planar"
                | "scheme"
                | "vanguard"
                | "phenomenon"
                | "double_faced_token"
                | "contraption"
                | "battle" // never a real layout; defensive
                | "conspiracy"
        )
}

/// `spell:`/`permanent:` and the frame_effects/oracle-sheet shape tags.
fn is_spell_permanent_tag(t: &str, ix: &Index) -> Option<RoaringBitmap> {
    match t {
        "spell" => {
            // castable types only (F_SPELL), non-aux printings
            Some(scan(ix, |i| {
                let c = &ix.cards[i as usize];
                c.flags & F_SPELL != 0 && non_aux(ix, c)
            }))
        }
        "permanent" => {
            // F_PERMANENT excludes instant/sorcery types and non-permanent
            // types at load; drop the funny/aux sheets like upstream does.
            Some(scan(ix, |i| {
                let c = &ix.cards[i as usize];
                c.flags & F_PERMANENT != 0 && non_aux(ix, c)
            }))
        }
        // is:glossy: upstream's glossy-finish (non-foil shiny) classifier has
        // no representation in the bulk dump (finishes ∈ foil/nonfoil/etched
        // only) — keeps the LOUD unknown-is warning below rather than a
        // silent/wrong match. (upstream is:glossy = 7 cards)
        // frame treatments (index.rs parse_line: atypical fit note). is:default
        // = has at least one non-atypical printing (print-level predicate;
        // upstream: is:default is:atypical == 0 per-print, both can hold at
        // oracle level).
        // parity w5 §9: is:atypical = the printing carries ANY frame_effects
        // (borrow report: ∃ any frame_effects → 10,341 vs 10,562 golden; the
        // old bulk `atypical` bool only flagged 8,300).
        "atypical" => Some(scan(ix, |i| ix.cards[i as usize].ffx != 0)),
        "default" => Some(scan(ix, |i| !ix.cards[i as usize].atypical)),
        "masterpiece" => Some(scan(ix, |i| ix.cards[i as usize].masterpiece)),
        // Universes Beyond prints (bulk promo_types carries 'universesbeyond').
        "universesbeyond" | "universes_beyond" => Some(scan(ix, |i| {
            ix.strings[ix.cards[i as usize].ptypes as usize]
                .split(',')
                .any(|x| x == "universesbeyond")
        })),
        _ => None,
    }
}

/// ∃-over-printings finish test: the card's own finish bits OR the
/// `all_cards` side finish-OR mask for its oracle (when the side index is
/// loaded). Shared by `is:etched`/`is:foil` (mirrors the has: arms).
fn finish_or_side(ix: &Index, bit: u8) -> RoaringBitmap {
    scan(ix, move |i| {
        let fx = if ix.side.loaded {
            ix.side.fin_or[ix.card_oracle[i as usize] as usize]
        } else {
            0
        };
        ix.cards[i as usize].finishes & bit != 0 || fx & bit != 0
    })
}

/// Finish, shape and colour-count tags.
fn is_shape_finish_tag(t: &str, ix: &Index) -> Option<RoaringBitmap> {
    match t {
        // Parity w6a: is:/bare finishes terms mirror the has: arms — ∃ over
        // the oracle's ALL printings via the all_cards side index.
        "etched" => Some(finish_or_side(ix, FIN_ETCHED)),
        // finishes (docs: "Each card is available in non-foil, in foil, or in
        // both"; is:foil is:nonfoil = prints available in both).
        "foil" => Some(finish_or_side(ix, FIN_FOIL)),
        "nonfoil" => Some(scan(ix, |i| {
            ix.cards[i as usize].finishes & FIN_NONFOIL != 0
        })),
        "vanilla" => Some(scan(ix, |i| {
            let c = &ix.cards[i as usize];
            c.flags2 & F2_TOKEN == 0 && c.flags2 & F2_VANILLA != 0
        })),
        "dfc" => {
            // transform + modal_dfc + double-sided tokens + double-sided art
            // series (names carry "//") + battles (double-faced: creature
            // front / battle back). levelers/splits/flips/meld are NOT
            // dfc upstream (proven: is:dfc list diff).
            Some(scan(ix, |i| {
                let c = &ix.cards[i as usize];
                let lay = &ix.strings[c.layout as usize];
                matches!(
                    lay,
                    "transform" | "modal_dfc" | "double_faced_token" | "battle" | "prepare"
                ) || (lay == "art_series" && c.flags2 & F2_NAME_SLASH != 0)
            }))
        }
        "bear" => {
            // 2/2 creature with mana value 2, any face counts (transform
            // backs included); tokens excluded.
            Some(scan(ix, |i| {
                let c = &ix.cards[i as usize];
                c.flags2 & F2_TOKEN == 0 && c.flags2 & F2_BEAR != 0
            }))
        }
        "tricolor" => Some(scan(ix, |i| ix.cards[i as usize].colors.count_ones() == 3)),
        "fourcolor" | "four-color" => {
            Some(scan(ix, |i| ix.cards[i as usize].colors.count_ones() == 4))
        }
        "fivecolor" | "five-color" | "rainbow" => {
            Some(scan(ix, |i| ix.cards[i as usize].colors.count_ones() == 5))
        }
        "hybrid" => {
            // Parity w7 (borrow A6a): ∃ hybrid pip ({W/U}, {2/U}, {W/U/P})
            // in the top-level OR any face mana cost, computed at build
            // (F2_HYBRID). The old `mana_norm contains('/') && !contains
            // ("/p")` arm (a) never saw face costs, (b) dropped EVERY card
            // carrying a pure-phyrexian pip, and (c) matched colour-
            // indicator slashes. Replay: 631 vs golden 624, page-1 miss 0.
            Some(scan(ix, |i| ix.cards[i as usize].flags2 & F2_HYBRID != 0))
        }
        "phyrexian" => Some(scan(ix, |i| ix.mana_norm(i).contains("/p"))),
        "mirror" => Some(scan(ix, |i| ix.oracle_lc(i).contains("mirror"))),
        "modal" => Some(scan(ix, |i| ix.oracle_lc(i).contains("choose one"))),
        _ => None,
    }
}

/// historic: and manland:.
fn is_historic_manland_tag(t: &str, ix: &Index) -> Option<RoaringBitmap> {
    match t {
        "historic" => {
            // legendary/artifact/planeswalker/saga (any face, incl. the
            // 'Historic' type word on newer prints). Oracle-set diff vs live
            // Scryfall (2026-10-26, ours_cw/ishist fetches): upstream's 8190
            // CONTAINS every funny/acorn legendary-artifact (Un-sets, Under-
            // down, BG3/acorn promos) — our previous exclusion of "funny" |
            // "promo" removed 460 rows it should not (extras=0 => strict
            // subset). "alchemy" | "masters" | "memorabilia" printings are
            // genuinely absent from upstream's set (no such sets in the
            // missing diff) so those exclusions stay.
            Some(scan(ix, |i| {
                let c = &ix.cards[i as usize];
                if c.flags2 & F2_HIDDEN != 0 {
                    return false;
                }
                let st = &ix.strings[c.set_type as usize];
                if matches!(st, "memorabilia") {
                    // sets_catalog probe (2026-10-26): upstream's 8190 has
                    // ZERO memorabilia cards but DOES include every
                    // alchemy (172) and masters (cmm/2xm/me*/tsr…) printing,
                    // so only memorabilia is excluded.
                    return false;
                }
                // (hbg 'Agent of…' extras: stale dump rows — upstream now
                // 404s those exact cards; an all_parts/combo_piece engine
                // rule over-fired on 21k legit cards, so this is DATA, not
                // engine, drift.)
                // artifact-family tokens (Contraptions/Attractions printed
                // on token sheets) count as historic upstream — other token
                // cards stay excluded. The artifact must be on the MAIN
                // face, else DFC token sides (q07 Goblin // Artifact-Blood)
                // leak in as extras.
                if c.flags2 & F2_TOKEN != 0 {
                    let main = ix.type_lc(i).split("//").next().unwrap_or("").to_string();
                    if !main.contains("artifact") {
                        return false;
                    }
                }
                c.flags2 & F2_HIST_WORD != 0
                    || c.flags & (F_LEGENDARY | F_ARTIFACT | F_PLANESWALKER) != 0
                    || ix.type_lc(i).contains("saga")
            }))
        }
        "manland" => {
            if let Some(names) = ix.land_cycles.get("manland") {
                return Some(scan(ix, |i| {
                    let c = &ix.cards[i as usize];
                    if c.flags2 & (F2_TOKEN | F2_LAND_MAIN) != F2_LAND_MAIN {
                        return false;
                    }
                    let n = ix.name_lc(i);
                    names.iter().any(|x| x == n) && ix.oracle_lc(i).contains("creature")
                }));
            }
            Some(scan(ix, |i| {
                let c = &ix.cards[i as usize];
                c.flags & F_LAND != 0 && c.flags & F_CREATURE != 0
            }))
        }
        _ => None,
    }
}

/// frenchvanilla: (keyword-only main-face creature text).
fn is_french_vanilla_tag(t: &str, ix: &Index) -> Option<RoaringBitmap> {
    if t != "frenchvanilla" && t != "french-vanilla" {
        return None;
    }
    // main-face creature whose text is only keyword abilities
    // (reminder text stripped); non-empty text (else is:vanilla).
    Some(scan(ix, |i| {
        let c = &ix.cards[i as usize];
        if c.flags2 & (F2_TOKEN | F2_CRE_MAIN | F2_MAIN_TEXT) != (F2_CRE_MAIN | F2_MAIN_TEXT) {
            return false;
        }
        if c.flags2 & F2_PW_MAIN != 0 {
            return false;
        }
        c.flags2 & F2_FRENCH != 0
    }))
}

/// commander: ("can be your commander").
fn is_commander_tag(t: &str, ix: &Index) -> Option<RoaringBitmap> {
    if t != "commander" {
        return None;
    }
    // "can be your commander": legendary creature/vehicle/spacecraft/
    // Background (main face legendary) or explicit 'can be your
    // commander' text; meld results and reversible cards excluded;
    // legality NOT part of the tag (Lurrus is:commander).
    // PLANESWALKERS are only commanders with the explicit CBC text —
    // live-probed: t:planeswalker is:commander = 45 upstream; famous
    // walkers (Jace Beleren, Nicol Bolas, Basri) are 404/0 there.
    // Digital-only (paper-less, e.g. hbg-style Alchemy) printings are
    // not commander-able — live-probed: is:commander is:alchemy = 128
    // upstream vs 225 ours pre-fix; Lukamina, Scorpion Form hidden.
    Some(scan(ix, |i| {
        let c = &ix.cards[i as usize];
        if c.flags2 & (F2_TOKEN | F2_HIDDEN) != 0 {
            return false;
        }
        if c.flags & F_DIGITAL != 0 && c.games & G_PAPER == 0 {
            return false;
        }
        let lay = &ix.strings[c.layout as usize];
        if lay == "reversible_card" {
            return false;
        }
        if lay == "meld" && c.flags2 & F2_MELDTEXT == 0 {
            return false;
        }
        if c.flags2 & F2_CBC != 0 {
            return true;
        }
        c.flags2 & F2_LEG_MAIN != 0
            && (c.flags2 & (F2_CRE_MAIN | F2_VEH_MAIN) != 0 || c.flags2 & F2_BG_ANY != 0)
    }))
}

/// `oathbreaker:`/`brawler:`/`duelcommander:` variant commander tags.
fn is_variant_command_tag(t: &str, ix: &Index) -> Option<RoaringBitmap> {
    match t {
        "oathbreaker" => {
            if let Some(names) = ix.land_cycles.get("oathbreaker") {
                return Some(scan(ix, |i| {
                    let n = ix.name_lc(i);
                    names.iter().any(|x| x == n)
                }));
            }
            Some(scan(ix, |i| {
                let c = &ix.cards[i as usize];
                ix.oracle_lc(i).contains("oathbreaker")
                    && (c.flags & F_PLANESWALKER != 0
                        || &ix.strings[ix.cards[i as usize].layout as usize] == "vanguard")
            }))
        }
        "brawler" => {
            // brawl-legal (per printing) legendary creature or planeswalker
            // or can-be-your-commander text (proven vs is:brawler=2418).
            Some(scan(ix, |i| {
                let c = &ix.cards[i as usize];
                if c.flags2 & (F2_TOKEN | F2_HIDDEN) != 0 {
                    return false;
                }
                let lay = &ix.strings[c.layout as usize];
                if lay == "reversible_card" {
                    return false;
                }
                let legal_brawl = ((c.legal >> (14 * 2)) & 3) as u32 == L_LEGAL;
                if !legal_brawl {
                    return false;
                }
                if c.flags2 & F2_CBC != 0 {
                    return true;
                }
                (c.flags2 & F2_LEG_MAIN != 0 && c.flags2 & (F2_CRE_MAIN | F2_VEH_MAIN) != 0)
                    || c.flags2 & F2_PW_ANY != 0
            }))
        }
        "duelcommander" | "duel-commander" => {
            // Parity w7 (borrow A6c): duels-legal AND (legendary
            // creature/vehicle on some face — vehicles crew, validated
            // veh=1 — OR a Planeswalker face ONLY when the text carries
            // the CBC clause; the old arm accepted every duels-legal PW,
            // 3,718 vs golden 3,409). Funny set_types are NOT excluded
            // (nofunny=0 validated); per-row token/hidden exclusions
            // removed — replay quantified over all default printings and
            // let the pool gate do the visibility work (api id_vis_bits).
            // Replay: 3,475 vs 3,409, page-1 miss 0.
            Some(scan(ix, |i| {
                let c = &ix.cards[i as usize];
                let legal_duel = ((c.legal >> (18 * 2)) & 3) as u32 == L_LEGAL;
                if !legal_duel {
                    return false;
                }
                c.flags2 & F2_LEGCRE_ANY != 0
                    || (c.flags2 & F2_PW_ANY != 0 && c.flags2 & F2_CBC != 0)
            }))
        }
        _ => None,
    }
}

/// `partner:`/`companion:`/`party:`/`outlaw:` group tags.
fn is_group_tag(t: &str, ix: &Index) -> Option<RoaringBitmap> {
    match t {
        "partner" => {
            // partner-family abilities (keyword tag or canonical phrasings);
            // Doctor Who "two commanders" cards count (proven vs 228).
            Some(scan(ix, |i| {
                let c = &ix.cards[i as usize];
                if c.flags2 & (F2_TOKEN | F2_HIDDEN) != 0 {
                    return false;
                }
                let kw = ix.s(c.keywords).to_lowercase();
                if kw.contains("partner") {
                    return true;
                }
                let at = ix.oracle_lc(i);
                at.contains("partner with")
                    || at.contains("choose a partner")
                    || at.contains("two commanders")
                    || at.contains("second commander")
                    || at.contains("can have a partner")
                    || at.contains("as an additional commander")
            }))
        }
        "companion" => {
            // Ikoria companion keyword on expansion/core prints only (10/10
            // exact; masters/funny "companion" prints are not tagged).
            Some(scan(ix, |i| {
                let c = &ix.cards[i as usize];
                c.flags2 & F2_TOKEN == 0 && c.flags2 & F2_COMPANION != 0
            }))
        }
        "party" => {
            // creature that can be cleric/warrior/rogue/wizard, including
            // changeling text ("is all creature types") — proven vs 3880.
            Some(scan(ix, |i| {
                let c = &ix.cards[i as usize];
                c.flags2 & F2_TOKEN == 0
                    && c.flags2 & F2_CRE_MAIN != 0
                    && (c.flags2 & (F2_CLASS_PARTY | F2_ALLCT) != 0)
            }))
        }
        "outlaw" => Some(scan(ix, |i| {
            let c = &ix.cards[i as usize];
            c.flags2 & F2_TOKEN == 0
                && c.flags2 & F2_CRE_MAIN != 0
                && (c.flags2 & (F2_CLASS_OUTLAW | F2_ALLCT) != 0)
        })),
        _ => None,
    }
}

/// The bulk `promo_types` tags (`in:set`, `promopack`, ...), matched on
/// the visible pool like upstream.
fn is_promo_type_tag(t: &str, tag: &str, ix: &Index, w: &mut Vec<String>) -> Option<RoaringBitmap> {
    match t {
        "datestamped" | "buyabox" | "boosterfun" | "fnm" | "judgegift" | "judge_gift"
        | "prerelease" | "inset" | "promopack" | "league" | "boxtopper" | "openrunner"
        | "bundle" | "planeswalkerdeck" | "planeswalker_deck" | "emergency" | "stamped"
        | "textlesspromo" | "gameday" | "giftbox" | "glossy" | "intropack" | "intro_pack"
        | "mediainsert" | "media_insert" | "setpromo" | "set_promo" | "arenaleague"
        | "arena_league" | "convention" | "playerrewards" | "player_rewards" | "release"
        | "instore" | "in_store" | "storechampionship" | "store_championship" => {
            // parity w5 §9: bulk promo_types values match upstream totals on
            // the visible pool — gameday 81/81, giftbox 16/16, glossy 7/7,
            // intropack 40/40, mediainsert 595/595 EXACT (probe-verified).
            // Not in EXTRAS_IS_WORDS: these dedup/gate like normal search.
            let q = t.trim_end_matches('s').to_string();
            let q2 = t.to_string();
            let q3 = t.replace('_', "");
            Some(
                ix.ptype_idx
                    .get(q.as_str())
                    .or_else(|| ix.ptype_idx.get(q2.as_str()))
                    .or_else(|| ix.ptype_idx.get(q3.as_str()))
                    .cloned()
                    .unwrap_or_else(|| {
                        w.push(format!("unknown is:{tag} (ignored)"));
                        RoaringBitmap::new()
                    }),
            )
        }
        _ => None,
    }
}

/// Set/game pool tags: planechase/alchemy/funny/arena/mtgo/paper.
fn is_pool_tag(t: &str, ix: &Index) -> Option<RoaringBitmap> {
    match t {
        "planechase" => {
            let mut bm = ix
                .settype_idx
                .get("planechase")
                .cloned()
                .unwrap_or_default();
            if let Some(l) = ix.layout_idx.get("planar") {
                bm |= l;
            }
            Some(bm)
        }
        "alchemy" => {
            // set_type alchemy printings, tokens and hidden custom sets out.
            // Known residual: upstream (855) additionally drops ~140 non-Arena
            // frame reprints (power-nine etc.) that bulk set_type still marks
            // alchemy; that pool membership is not derivable from this dump.
            Some(scan(ix, |i| {
                let c = &ix.cards[i as usize];
                if c.flags2 & (F2_TOKEN | F2_HIDDEN) != 0 {
                    return false;
                }
                &ix.strings[c.set_type as usize] == "alchemy"
            }))
        }
        "funny" => Some(
            ix.settype_idx
                .get("funny")
                .cloned()
                .unwrap_or_else(RoaringBitmap::new),
        ),
        "arena" => Some(
            ix.games_idx
                .get("arena")
                .cloned()
                .unwrap_or_else(RoaringBitmap::new),
        ),
        "mtgo" => Some(
            ix.games_idx
                .get("mtgo")
                .cloned()
                .unwrap_or_else(RoaringBitmap::new),
        ),
        "paper" => Some(
            ix.games_idx
                .get("paper")
                .cloned()
                .unwrap_or_else(RoaringBitmap::new),
        ),
        _ => None,
    }
}

/// Frame/reprint/collector special tags: old/new/borderless/... .
fn is_frame_collect_tag(t: &str, ix: &Index) -> Option<RoaringBitmap> {
    match t {
        "old" => Some(scan(ix, |i| {
            matches!(ix.cards[i as usize].frame, FR_1993 | FR_1997)
        })),
        "new" => Some(scan(ix, |i| {
            matches!(ix.cards[i as usize].frame, FR_2003 | FR_2015 | FR_FUTURE)
        })),
        "borderless" => Some(scan(ix, |i| ix.cards[i as usize].border == BD_BORDERLESS)),
        "colorshifted" => Some(scan(ix, |i| {
            ix.cards[i as usize].ffx
                & (1 << FFX_LIST
                    .iter()
                    .position(|e| *e == "colorshifted")
                    .unwrap_or(13))
                != 0
        })),
        "unique" => {
            // visible oracle with NO reprint-flagged non-token printing.
            // Upstream full list: 16168 (rule reproduces 16949 pre-visibility
            // gate; residual is stale-dump reprint drift, see calibration).
            Some(scan(ix, |i| {
                let c = &ix.cards[i as usize];
                let st = &ix.oracle_stats[ix.card_oracle[i as usize] as usize];
                st.visible && !st.reprint && c.flags2 & F2_HIDDEN == 0
            }))
        }
        "reprint" | "reprints" => {
            // visible oracle with >=1 reprint-flagged non-token printing.
            Some(scan(ix, |i| {
                let c = &ix.cards[i as usize];
                let st = &ix.oracle_stats[ix.card_oracle[i as usize] as usize];
                st.visible && st.reprint && c.flags2 & F2_HIDDEN == 0
            }))
        }
        "tranche" => Some(scan(ix, |i| !ix.cards[i as usize].defense.is_nan())),
        "video" => Some(RoaringBitmap::new()),
        "stamp" => Some(scan(ix, |i| ix.cards[i as usize].stamp != ST_NONE)),
        "convert" => Some(scan(ix, |i| ix.oracle_lc(i).contains("convert"))),
        "coordinate" => Some(scan(ix, |i| ix.oracle_lc(i).contains("coordinate"))),
        _ => None,
    }
}

/// Land-cycle tags: exact name sets loaded from `data/land_cycles.json`.
fn is_land_cycle_tag(t: &str, tag: &str, ix: &Index, w: &mut Vec<String>) -> Option<RoaringBitmap> {
    match t {
        "dual" | "fetchland" | "shockland" | "pathway" | "painland" | "bounceland" | "karoo"
        | "triland" | "bikeland" | "checkland" | "fastland" | "scryland" | "surveilland"
        | "canopyland" | "tricycleland" | "shadowland"
        // w6b: archetype land groups harvested from cached theirs page-1 lists
        // (bondland aliases crowdland/bbdland/battlebondland, tangoland alias
        // battleland are duplicated keys in land_cycles.json).
        | "bondland" | "crowdland" | "bbdland" | "battlebondland" | "creatureland"
        | "filterland" | "gainland" | "slowland" | "storageland" | "tangoland"
        | "battleland" | "canland" => {
            if let Some(names) = ix.land_cycles.get(t) {
                return Some(scan(ix, |i| {
                    let n = ix.name_lc(i);
                    names.iter().any(|x| x == n)
                }));
            }
            w.push(format!("unknown is:{tag} (ignored)"));
            Some(RoaringBitmap::new())
        }
        _ => None,
    }
}

/// Layout tags with token/custom exclusions + meld/split subdivisions
/// (calibrated against upstream lists; tokens never carry these tags).
fn is_layout_subdiv_tag(t: &str, ix: &Index) -> Option<RoaringBitmap> {
    let c0 = |i: u32| &ix.cards[i as usize];
    let layis = |i: u32, l: &str| &ix.strings[c0(i).layout as usize] == l;
    match t {
        "transform" | "tdfc" => Some(scan(ix, |i| {
            layis(i, "transform") && c0(i).flags2 & (F2_TOKEN | F2_HIDDEN) == 0
        })),
        "mdfc" => Some(scan(ix, |i| {
            layis(i, "modal_dfc") && c0(i).flags2 & (F2_TOKEN | F2_HIDDEN) == 0
        })),
        "flip" => Some(scan(ix, |i| {
            layis(i, "flip") && c0(i).flags2 & (F2_TOKEN | F2_HIDDEN) == 0
        })),
        "leveler" => Some(scan(ix, |i| {
            layis(i, "leveler") && c0(i).flags2 & (F2_TOKEN | F2_HIDDEN) == 0
        })),
        "meld" => Some(scan(ix, |i| {
            layis(i, "meld") && c0(i).flags2 & F2_HIDDEN == 0
        })),
        "meldpart" => Some(scan(ix, |i| {
            layis(i, "meld") && c0(i).flags2 & F2_MELDTEXT != 0 && c0(i).flags2 & F2_HIDDEN == 0
        })),
        "meldresult" => Some(scan(ix, |i| {
            layis(i, "meld") && c0(i).flags2 & F2_MELDTEXT == 0 && c0(i).flags2 & F2_HIDDEN == 0
        })),
        "split" => Some(scan(ix, |i| {
            layis(i, "split") && c0(i).flags2 & (F2_TOKEN | F2_HIDDEN) == 0
        })),
        _ => None,
    }
}

/// Pure layout-name tags resolved directly via `layout_idx`.
fn is_layout_name(t: &str) -> Option<&'static str> {
    Some(match t {
        "token" => "token",
        "double_faced_token" | "dfctoken" => "double_faced_token",
        "emblem" => "emblem",
        "scheme" => "scheme",
        "plane" => "planar",
        "phenomenon" => "phenomenon",
        "vanguard" => "vanguard",
        "art_series" => "art_series",
        "adventure" => "adventure",
        "class" => "class",
        "leveler" => "leveler",
        "mutate" => "mutate",
        "prototype" => "prototype",
        "case" => "case",
        "host" => "host",
        "prepare" => "prepare",
        "attract" | "attraction" => "attraction",
        "snapshot" => "snapshot",
        "transform" | "tdfc" => "transform",
        "mdfc" => "modal_dfc",
        "split" => "split",
        "flip" => "flip",
        "meld" | "meldpart" | "meldresult" => "meld",
        _ => return None,
    })
}

pub(super) fn eval_is(tag: &str, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    let t = normalize_is_tag(tag);
    macro_rules! stage {
        ($e:expr) => {
            if let Some(bm) = $e {
                return bm;
            }
        };
    }
    stage!(is_plain_flag_tag(t, ix));
    stage!(is_spell_permanent_tag(t, ix));
    stage!(is_keyword_token_tag(t, ix));
    stage!(is_shape_finish_tag(t, ix));
    stage!(is_historic_manland_tag(t, ix));
    stage!(is_french_vanilla_tag(t, ix));
    stage!(is_commander_tag(t, ix));
    stage!(is_variant_command_tag(t, ix));
    stage!(is_group_tag(t, ix));
    stage!(is_promo_type_tag(t, tag, ix, w));
    stage!(is_pool_tag(t, ix));
    stage!(is_frame_collect_tag(t, ix));
    stage!(is_land_cycle_tag(t, tag, ix, w));
    stage!(is_layout_subdiv_tag(t, ix));
    if let Some(layout) = is_layout_name(t) {
        return ix
            .layout_idx
            .get(layout)
            .cloned()
            .unwrap_or_else(RoaringBitmap::new);
    }
    w.push(format!("unknown is:{t} (ignored)"));
    RoaringBitmap::new()
}
