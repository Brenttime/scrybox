//! Colour-value resolution: `c:`/`ci:` operator values, specials, colleges
//! and nicknames.

use crate::query::ast::{Cmp, Filter, Node, SubOp};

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
    /// artifact. Colour words just strip it (tests.sh `ci>=gw` include-all
    /// contract); digit counts read it as `>=` vs strict `>` (#263).
    Strip,
}

impl From<bool> for ColorSpace {
    /// Adapter for the pinned bool call sites in `query/parse.rs`:
    /// `true` selects the colour-identity space.
    fn from(identity: bool) -> Self {
        if identity {
            Self::Identity
        } else {
            Self::Colors
        }
    }
}

impl From<bool> for EqPrefix {
    /// Adapter for the pinned bool call sites in `query/parse.rs`:
    /// `true` rejects a leading `'='` instead of stripping it.
    fn from(reject_eq: bool) -> Self {
        if reject_eq {
            Self::Reject
        } else {
            Self::Strip
        }
    }
}

/// Compat entry point kept for the pinned `query/parse.rs` call sites, which
/// still pass booleans; `From<bool>` adapts them to the enum core in
/// [`color_filter_eq_node`].
pub(super) fn color_filter_eq<S: Into<ColorSpace>, P: Into<EqPrefix>>(
    v: &str,
    op: SubOp,
    identity: S,
    reject_eq: P,
) -> Node {
    color_filter_eq_node(v, op, identity.into(), reject_eq.into())
}

/// Enum-based core of [`color_filter_eq`].
fn color_filter_eq_node(v: &str, op: SubOp, space: ColorSpace, prefix: EqPrefix) -> Node {
    let t = v.trim_start();
    if prefix == EqPrefix::Reject && t.starts_with('=') {
        let msg = format!("invalid color value '{v}'");
        return Node::Filter(Filter::Ignored(msg));
    }
    // c>N / ci>N count range: the atom splitter leaves the '=' of `>=` on
    // the value, so its presence is what separates >= from > (#263)
    if prefix == EqPrefix::Strip {
        let (cmp, n) = match t.strip_prefix('=') {
            Some(n) => (Cmp::Ge, n),
            None => (Cmp::Gt, t),
        };
        if let Some(node) = color_count_node(n.trim(), space, cmp) {
            return node;
        }
    }
    let t = t.strip_prefix('=').unwrap_or(t);
    // bare ci:2 is a count like ci=2 (upstream: ci:2 is:bear == ci=2 is:bear
    // == 281), not the ci: subset of an empty mask (#240)
    if prefix == EqPrefix::Reject && space == ColorSpace::Identity {
        if let Some(node) = color_count_node(t.trim(), space, Cmp::Eq) {
            return node;
        }
    }
    color_filter_node(t, op, space)
}

/// Single-digit colour count `N` as the union of the exact-colour buckets
/// whose bit count compares `cmp` N, in face-colour or identity space. None
/// if `t` is not one digit; 6-9 are dropped like upstream ("unknown color").
fn color_count_node(t: &str, space: ColorSpace, cmp: Cmp) -> Option<Node> {
    let &[d] = t.as_bytes() else { return None };
    let n = u32::from(d.checked_sub(b'0').filter(|n| *n <= 9)?);
    if n > 5 {
        let msg = format!("invalid color value '{t}'");
        return Some(Node::Filter(Filter::Ignored(msg)));
    }
    let identity = space == ColorSpace::Identity;
    let in_range = |bits: u32| match cmp {
        Cmp::Eq => bits == n,
        Cmp::Ne => bits != n,
        Cmp::Lt => bits < n,
        Cmp::Le => bits <= n,
        Cmp::Gt => bits > n,
        Cmp::Ge => bits >= n,
    };
    let exact = (0u8..32).filter(|m| in_range(m.count_ones())).map(|mask| {
        Node::Filter(Filter::Colors {
            mask,
            op: SubOp::Exact,
            identity,
        })
    });
    let buckets: Vec<Node> = exact.collect();
    if buckets.is_empty() {
        // c>5 / c<0: valid but empty range; an empty Or would be pruned
        // like an ignored term and match everything
        return Some(Node::Not(Box::new(Node::All)));
    }
    Some(Node::Or(buckets))
}

/// Strixhaven college nicknames in the `ci:` subset space: the mask keeps
/// "at most the 4 colours OTHER than the college colour" (golden-fit against
/// upstream counts; see call site).
fn college_subset_mask(t: &str) -> Option<u8> {
    match t {
        "chaos" => Some(30u8),                   // not white
        "aggression" | "altruism" => Some(29u8), // not blue
        "artifice" => Some(15u8),                // not green
        "growth" => Some(27u8),                  // golden-fit 26238 vs 26130 (0.4%)
        _ => None,
    }
}

/// Word-valued color specials; the branch sites name their intent instead
/// of testing `kind == 0/1/2`. `Filter::ColorSpecial.kind` (ast, out of
/// this file) is the u8 discriminant these map onto.
#[derive(Clone, Copy)]
enum ColorSpecial {
    /// Any non-colorless identity (`m`/`multicolor`/`multicoloured`/`gold`).
    Multicolor,
    /// Identity with no colors at all (`c`/`colorless`/`colourless`/`x`).
    Colorless,
    /// Identity holding all five colors (`rainbow`).
    Rainbow,
}

impl ColorSpecial {
    /// The `kind` discriminant carried on `Filter::ColorSpecial`.
    fn kind(self) -> u8 {
        match self {
            Self::Multicolor => 0,
            Self::Colorless => 1,
            Self::Rainbow => 2,
        }
    }
}

fn special_kind(t: &str) -> Option<ColorSpecial> {
    match t {
        "m" | "multicolor" | "multicoloured" | "gold" => Some(ColorSpecial::Multicolor),
        "c" | "colorless" | "colourless" | "x" => Some(ColorSpecial::Colorless),
        "rainbow" => Some(ColorSpecial::Rainbow),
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
/// still pass a boolean for the colour space; `From<bool>` adapts it to the
/// enum core in [`color_filter_node`].
pub(super) fn color_filter<S: Into<ColorSpace>>(v: &str, op: SubOp, identity: S) -> Node {
    color_filter_node(v, op, identity.into())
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
    // c<N / ci<N: a surviving '=' is the tail of `<=` (#263)
    let count_cmp = match (op, t.starts_with('=')) {
        (SubOp::Subset, true) => Cmp::Le,
        (SubOp::Subset, false) => Cmp::Lt,
        _ => Cmp::Eq,
    };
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
    if let Some(special) = special_kind(t) {
        return Node::Filter(Filter::ColorSpecial {
            identity,
            kind: special.kind(),
        });
    }
    if let Some(rest) = t.strip_prefix('!') {
        // c:!m — Scryfall treats !m like m (probe: same totals); !c excludes colorless
        if rest == "m" || rest == "multicolor" || rest == "gold" {
            return Node::Filter(Filter::ColorSpecial {
                identity,
                kind: ColorSpecial::Multicolor.kind(),
            });
        }
    }
    // digit count: c:2 (plain) == c=2, ci=2 counts identity colours
    // (docs/syntax: `c=2 is:bear` = exactly two colours; #240); c<N / c<=N
    // are ranges (#263). c>N is resolved in `color_filter_eq_node`.
    if matches!(op, SubOp::Include | SubOp::Exact | SubOp::Subset) {
        if let Some(node) = color_count_node(t, space, count_cmp) {
            return node;
        }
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
        ("azorius", 1 | 2),
        ("dimir", 2 | 4),
        ("rakdos", 4 | 8),
        ("gruul", 8 | 16),
        ("selesnya", 1 | 16),
        ("orzhov", 1 | 4),
        ("izzet", 2 | 8),
        ("golgari", 4 | 16),
        ("boros", 1 | 8),
        ("simic", 2 | 16),
        ("bant", 1 | 2 | 16),
        ("jeskai", 1 | 2 | 8),
        ("mardu", 4 | 8 | 16),
        ("abzan", 1 | 4 | 16),
        ("sultai", 2 | 4 | 16),
        // wedges (Esper/Tron set): esper WUB, jund BRG, grixis UBR, naya RGW,
        // temur URG. (jeskai/temur masks were wrong pre-wave3; fixed + live-
        // verified vs upstream: id<=esper t:instant 2372, id<=wub t:instant.)
        ("esper", 1 | 2 | 4),
        ("jund", 4 | 8 | 16),
        ("grixis", 2 | 4 | 8),
        ("naya", 1 | 8 | 16),
        ("protean", 1 | 2 | 8),
        ("edge", 1 | 4 | 8),
        ("temur", 2 | 8 | 16),
        ("quartet", 1 | 2 | 4),
        ("trinity", 1 | 4 | 8),
        ("chaos", 2 | 4 | 8 | 16),
        ("order", 1 | 4 | 16),
        // Strixhaven colleges + Tarkir clan philosophies + Brothers' War
        // "artifice": bare c:<name> = >=1 FACE containing all group colours
        // (golden-fit vs cached upstream sets: quandrix GU 645/647,
        // silverquill WB 626/625, witherbloom BG 606/612, prismari RU 675/670,
        // artifice WUBR 65/65, altruism WURG 69/68, growth WUBG 64/64,
        // chaos UBRG 63/63, aggression WBRG 63/63).
        ("quandrix", 2 | 16),
        ("silverquill", 1 | 4),
        ("witherbloom", 4 | 16),
        ("prismari", 2 | 8),
        ("lumra", 1 | 8),
        ("artifice", 1 | 2 | 4 | 8),
        ("aggression", 1 | 4 | 8 | 16),
        ("altruism", 1 | 2 | 8 | 16),
        ("growth", 1 | 2 | 4 | 16),
        ("white", 1),
        ("blue", 2),
        ("black", 4),
        ("red", 8),
        ("green", 16),
        ("w", 1),
        ("u", 2),
        ("b", 4),
        ("r", 8),
        ("g", 16),
    ];
    let t: String = v.chars().filter(char::is_ascii_alphabetic).collect();
    let tl = t.to_lowercase();
    NAMES
        .iter()
        .find(|(name, _)| *name == tl)
        .map(|(_, mask)| *mask)
    // 4-color names: missing-one form e.g. "no-white" style not needed; try
    // concatenations of letters in any order after normalization above.
}
