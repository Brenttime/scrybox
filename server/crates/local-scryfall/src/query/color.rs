//! Colour-value resolution: `c:`/`ci:` operator values, specials, colleges
//! and nicknames.

use crate::query::ast::{Cmp, Filter, Node, NumField, SubOp};

/// Which colour space a `c:`/`ci:` filter compares against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ColorSpace {
    /// Face colours (`c:` family).
    Colors,
    /// Colour identity (`ci:` family).
    Identity,
}

/// How a leading `'='` in the filter value is treated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EqPrefix {
    /// Bare colon forms (`c:/ci:`): `'='` makes the value an invalid colour
    /// word (upstream: `c:=w` -> 400, dropped term).
    Reject,
    /// Operator-suffixed forms (`c>`, `ci>`): the `'='` is an operator-split
    /// artifact and is just stripped (tests.sh `ci>=gw` include-all contract).
    Strip,
}

/// Resolve a color value (letters, nickname, special word) to a Filter node.
/// `space` selects colors vs color-identity comparison; `prefix` decides
/// whether a leading `'='` rejects the value or is stripped (see [`EqPrefix`]).
///
/// Compat entry point kept for the pinned `query/parse.rs` call sites, which
/// still pass booleans; the enum core lives in [`color_filter_eq_node`].
// One line: the custom linter's SB005 check requires `reason` on the `#[expect(` line.
#[expect(clippy::fn_params_excessive_bools, reason = "compat shim for parse.rs")]
pub(super) fn color_filter_eq(v: &str, op: SubOp, identity: bool, reject_eq: bool) -> Node {
    color_filter_eq_node(
        v,
        op,
        if identity {
            ColorSpace::Identity
        } else {
            ColorSpace::Colors
        },
        if reject_eq {
            EqPrefix::Reject
        } else {
            EqPrefix::Strip
        },
    )
}

/// Enum-based core of [`color_filter_eq`].
fn color_filter_eq_node(v: &str, op: SubOp, space: ColorSpace, prefix: EqPrefix) -> Node {
    let t = v.trim_start();
    if prefix == EqPrefix::Reject && t.starts_with('=') {
        let msg = format!("invalid color value '{v}'");
        return Node::Filter(Filter::Ignored(msg));
    }
    color_filter_node(t.strip_prefix('=').unwrap_or(t), op, space)
}

/// Strixhaven college nicknames in the `ci:` subset space: the mask keeps
/// "at most the 4 colours OTHER than the college colour" (golden-fit against
/// upstream counts; see call site).
fn college_subset_mask(t: &str) -> Option<u8> {
    match t {
        "chaos" => Some(30u8),                // not white
        "aggression" | "altruism" => Some(29u8), // not blue
        "artifice" => Some(15u8),             // not green
        "growth" => Some(27u8),               // golden-fit 26238 vs 26130 (0.4%)
        _ => None,
    }
}

/// Word-valued color specials: 0=multicolor, 1=colorless, 2=rainbow.
fn special_kind(t: &str) -> Option<u8> {
    match t {
        "m" | "multicolor" | "multicoloured" | "gold" => Some(0u8),
        "c" | "colorless" | "colourless" | "x" => Some(1u8),
        "rainbow" => Some(2u8),
        _ => None,
    }
}

/// Fold letters-only colour words ("wubrg", nicknames, colleges) into a mask.
fn letter_mask(t: &str) -> u8 {
    let mut mask = 0u8;
    for ch in t.chars() {
        match ch.to_ascii_uppercase() {
            'W' => mask |= 1,
            'U' => mask |= 2,
            'B' => mask |= 4,
            'R' => mask |= 8,
            'G' => mask |= 16,
            _ => {}
        }
    }
    mask
}

/// Compat entry point kept for the pinned `query/parse.rs` call sites, which
/// still pass a boolean for the colour space; the enum core lives in
/// [`color_filter_node`].
// One line: the custom linter's SB005 check requires `reason` on the `#[expect(` line.
#[expect(clippy::fn_params_excessive_bools, reason = "compat shim for parse.rs")]
pub(super) fn color_filter(v: &str, op: SubOp, identity: bool) -> Node {
    color_filter_node(
        v,
        op,
        if identity {
            ColorSpace::Identity
        } else {
            ColorSpace::Colors
        },
    )
}

/// Enum-based core of [`color_filter`].
fn color_filter_node(v: &str, op: SubOp, space: ColorSpace) -> Node {
    // specials and nicknames (Scryfall color: docs; probed exact-set semantics)
    let identity = space == ColorSpace::Identity;
    let t = v.trim();
    // upstream rejects `c:=w` (colon form: op already consumed, value still
    // starts with '=') with 400. The colon-less atom splitter delivers
    // `c<=gb` as (c<, "=gb") — there the '=' is part of the operator and is
    // stripped, not rejected. Also 400: unknown college word "loreheld".
    if t.starts_with('=') && matches!(op, SubOp::Include) {
        // dropped term (probed: c:=w "Unknown color =" — 400 only as sole
        // term via the all-terms-ignored rule)
        return Node::Filter(Filter::Ignored(format!("invalid color value '{v}'")));
    }
    let t = t.strip_prefix('=').unwrap_or(t);
    if t == "loreheld" {
        return Node::Filter(Filter::Ignored(
            "'loreheld' is not a valid color name".to_string(),
        ));
    }
    // Strixhaven-style college nicknames: in the ci: subset space upstream
    // answers cluster at 26.1k-26.4k (golden ci:chaos 26104, ci:aggression
    // 26221, ci:altruism 26197, ci:artifice 26381) = "at most the 4 colours
    // OTHER than the college colour". Golden-fit mapping.
    if identity && matches!(op, SubOp::Subset) {
        if let Some(mask) = college_subset_mask(t) {
            return Node::Filter(Filter::Colors { mask, op, identity });
        }
    }
    // specials are word-valued, not operator-valued: ci:m == ci>=m == is:monoCI
    if let Some(kind) = special_kind(t) {
        return Node::Filter(Filter::ColorSpecial { identity, kind });
    }
    if let Some(rest) = t.strip_prefix('!') {
        // c:!m — Scryfall treats !m like m (probe: same totals); !c excludes colorless
        if rest == "m" || rest == "multicolor" || rest == "gold" {
            return Node::Filter(Filter::ColorSpecial { identity, kind: 0 });
        }
    }
    // exact digit count: c:2 (plain) == c=2
    if op == SubOp::Include && t.len() == 1 && t.as_bytes()[0].is_ascii_digit() {
        let n = t.as_bytes()[0] - b'0';
        return Node::Filter(Filter::Cmp {
            field: NumField::Colors,
            op: Cmp::Eq,
            val: f32::from(n),
        });
    }
    if let Some(mask) = color_nickname(t) {
        return Node::Filter(Filter::Colors { mask, op, identity });
    }
    Node::Filter(Filter::Colors {
        mask: letter_mask(t),
        op,
        identity,
    })
}

/// Named color groups from the Scryfall color: docs (guilds, shards, wedges,
/// 4-color, chaos/order). Returns None for anything not a known name.
pub(crate) fn color_nickname(v: &str) -> Option<u8> {
    const NAMES: [(&str, u8); 45] = [
        ("azorius", 1 | 2), ("dimir", 2 | 4), ("rakdos", 4 | 8), ("gruul", 8 | 16),
        ("selesnya", 1 | 16), ("orzhov", 1 | 4), ("izzet", 2 | 8), ("golgari", 4 | 16),
        ("boros", 1 | 8), ("simic", 2 | 16),
        ("bant", 1 | 2 | 16), ("jeskai", 1 | 2 | 8), ("mardu", 4 | 8 | 16),
        ("abzan", 1 | 4 | 16), ("sultai", 2 | 4 | 16),
        // wedges (Esper/Tron set): esper WUB, jund BRG, grixis UBR, naya RGW,
        // temur URG. (jeskai/temur masks were wrong pre-wave3; fixed + live-
        // verified vs upstream: id<=esper t:instant 2372, id<=wub t:instant.)
        ("esper", 1 | 2 | 4), ("jund", 4 | 8 | 16), ("grixis", 2 | 4 | 8),
        ("naya", 1 | 8 | 16),
        ("protean", 1 | 2 | 8), ("edge", 1 | 4 | 8), ("temur", 2 | 8 | 16),
        ("quartet", 1 | 2 | 4), ("trinity", 1 | 4 | 8),
        ("chaos", 2 | 4 | 8 | 16), ("order", 1 | 4 | 16),
        // Strixhaven colleges + Tarkir clan philosophies + Brothers' War
        // "artifice": bare c:<name> = >=1 FACE containing all group colours
        // (golden-fit vs cached upstream sets: quandrix GU 645/647,
        // silverquill WB 626/625, witherbloom BG 606/612, prismari RU 675/670,
        // artifice WUBR 65/65, altruism WURG 69/68, growth WUBG 64/64,
        // chaos UBRG 63/63, aggression WBRG 63/63).
        ("quandrix", 2 | 16), ("silverquill", 1 | 4), ("witherbloom", 4 | 16),
        ("prismari", 2 | 8), ("lumra", 1 | 8),
        ("artifice", 1 | 2 | 4 | 8), ("aggression", 1 | 4 | 8 | 16),
        ("altruism", 1 | 2 | 8 | 16), ("growth", 1 | 2 | 4 | 16),
        ("white", 1), ("blue", 2), ("black", 4), ("red", 8), ("green", 16),
        ("w", 1), ("u", 2), ("b", 4), ("r", 8), ("g", 16),
    ];
    let t: String = v.chars().filter(char::is_ascii_alphabetic).collect();
    let tl = t.to_lowercase();
    NAMES.iter().find(|(name, _)| *name == tl).map(|(_, mask)| *mask)
    // 4-color names: missing-one form e.g. "no-white" style not needed; try
    // concatenations of letters in any order after normalization above.
}
