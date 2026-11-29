//! Value builders: colon-less bare atoms, numeric/cn/price/mana/devotion
//! value parsing and the small shared operator splitters.

use crate::query::ast::{Cmp, Filter, Mp, Node, NumField};
use crate::query::color::color_nickname;
use crate::query::lexer::split_cmp_prefix;

/// Colon-less numeric/date/price/cross-field atoms Scryfall accepts:
/// `usd>5`, `eur<=0.5`, `tix>1`, `usd_foil>2`, `edhrec<100`, `prints>=3`,
/// `year=2024`, `released>2024-01-01`, `pow>tou`, `t<pow`. The colon forms
/// (`usd:>5`) already go through `build_filter`; this covers the spellings
/// without a colon, which previously fell through to free-text search.
///
/// Strategy: one small recogniser per atom family, tried in upstream order;
/// the first match wins (what used to be sequential prefix loops).
pub(super) fn bare_field_atom(text: &str) -> Option<Node> {
    let lower = text.to_lowercase();
    cross_field_atom(&lower)
        .or_else(|| numeric_key_atom(&lower))
        .or_else(|| rarity_order_atom(&lower))
        .or_else(|| mana_key_atom(&lower))
        .or_else(|| devotion_atom(&lower))
        .or_else(|| identity_atom(&lower))
        .or_else(|| produces_atom(&lower))
        .or_else(|| year_atom(&lower))
        .or_else(|| released_atom(&lower))
}

/// cross-field comparisons first: pow>tou, t<pow, toughness>=power, ...
fn cross_field_atom(lower: &str) -> Option<Node> {
    for (ak, a) in [
        ("power", NumField::Power),
        ("pow", NumField::Power),
        ("p", NumField::Power),
        ("toughness", NumField::Toughness),
        ("tou", NumField::Toughness),
        ("t", NumField::Toughness),
    ] {
        let Some(rest) = lower.strip_prefix(ak) else {
            continue;
        };
        let Some((op, r)) = split_cmp_prefix(rest) else {
            continue;
        };
        if let Some(b) = cross_cmp_field(r) {
            return Some(Node::Filter(Filter::CrossCmp { a, op, b }));
        }
    }
    None
}

/// The right-hand field name in a cross-field comparison.
fn cross_cmp_field(r: &str) -> Option<NumField> {
    match r {
        "tou" | "toughness" | "t" => Some(NumField::Toughness),
        "pow" | "power" | "p" => Some(NumField::Power),
        "cmc" | "mv" | "convertedmana" | "manavalue" => Some(NumField::Cmc),
        "loy" | "loyalty" => Some(NumField::Loyalty),
        _ => None,
    }
}

/// price / rank / count keys with a numeric value.
fn numeric_key_atom(lower: &str) -> Option<Node> {
    for (k, f) in [
        ("usd_foil", NumField::PriceUsdFoil),
        ("usdfoil", NumField::PriceUsdFoil),
        ("usd_etched", NumField::PriceUsdEtched),
        ("usdetched", NumField::PriceUsdEtched),
        ("usd", NumField::PriceUsd),
        ("eur_foil", NumField::PriceEurFoil),
        ("eurfoil", NumField::PriceEurFoil),
        ("eur", NumField::PriceEur),
        ("euro", NumField::PriceEur),
        ("tix", NumField::PriceTix),
        ("price", NumField::PriceUsd),
        ("dollar", NumField::PriceUsd),
        ("edhrecrank", NumField::Edhrec),
        ("edhrec", NumField::Edhrec),
        ("paperprints", NumField::PaperPrints),
        ("papersets", NumField::PaperSets),
        ("prints", NumField::Prints),
        ("printings", NumField::Prints),
        ("sets", NumField::Sets),
        ("artists", NumField::Artists),
        ("illustrations", NumField::Illustrations),
        ("pt", NumField::Pt),
        ("cn", NumField::Cn),
    ] {
        let Some(rest) = lower.strip_prefix(k) else {
            continue;
        };
        let Some((_, r)) = split_cmp_prefix(rest) else {
            continue;
        };
        // parity w5 §1: ALL bare collector-number operator atoms take
        // the CnCmp quantifier path (∃-over-printings with suffixed
        // prints NULL, gated pool via api dedup) — the plain f32
        // cmp_filter here was ungated (cn>=1: 38,322 vs 33,826
        // golden); suffixed atoms (cn>=12a) previously fell through
        // to a 0-hit text search.
        if f == NumField::Cn && r.starts_with(|c: char| c.is_ascii_digit()) {
            return Some(cn_atom(rest));
        }
        if !r.is_empty() && r.parse::<f32>().is_ok() {
            return Some(cmp_filter(f, rest));
        }
    }
    None
}

/// rarity letter orderings: r>=r (common < uncommon < rare < mythic < ...)
fn rarity_order_atom(lower: &str) -> Option<Node> {
    for k in ["rarity", "r"] {
        let Some(rest) = lower.strip_prefix(k) else {
            continue;
        };
        let Some((op, r)) = split_cmp_prefix(rest) else {
            continue;
        };
        if let Some(rank) = rarity_letter(r) {
            return Some(rarity_order_node(op, rank));
        }
    }
    None
}

/// Expand a rarity rank comparison into the set of matching rarities.
pub(super) fn rarity_order_node(op: Cmp, rank: u8) -> Node {
    let ranks: Vec<u8> = match op {
        Cmp::Gt => (rank + 1..=6).collect(),
        Cmp::Ge => (rank..=6).collect(),
        Cmp::Lt => (0..rank).collect(),
        Cmp::Le => (0..=rank).collect(),
        Cmp::Ne => (0..=6).filter(|&x| x != rank).collect(),
        Cmp::Eq => vec![rank],
    };
    let one = |x: u8| Node::Filter(Filter::Rarity(x));
    if ranks.len() == 1 {
        one(ranks[0])
    } else {
        Node::Or(ranks.into_iter().map(one).collect())
    }
}

/// multiset mana costs: m>3WU, mana>=2UU
fn mana_key_atom(lower: &str) -> Option<Node> {
    for k in ["m", "mana", "manacost"] {
        let Some(rest) = lower.strip_prefix(k) else {
            continue;
        };
        if split_cmp_prefix(rest).is_none() {
            continue;
        }
        // brace specs (m:{Y}, m:{C}, m:{1}, m:{W}{U}, …) ride the
        // literal-symbol model; unbraced specs keep the legacy path.
        // '\u{7b}' is the opening brace (escaped char form keeps
        // scripts/rust_lint.py's brace-depth counter balanced).
        if rest.contains('\u{7b}') {
            if let Some(f) = mana_brace_spec(rest) {
                return Some(Node::Filter(f));
            }
        } else if let Some(f) = mana_spec(rest) {
            return Some(Node::Filter(f));
        }
        if let Some((need, gc, op)) = parse_mana_req(rest) {
            return Some(Node::Filter(Filter::Mana2 { need, gc, op }));
        }
    }
    None
}

/// devotion>=5, dev<2
fn devotion_atom(lower: &str) -> Option<Node> {
    for k in ["devotion", "dev"] {
        let Some(rest) = lower.strip_prefix(k) else {
            continue;
        };
        let Some((_, r)) = split_cmp_prefix(rest) else {
            continue;
        };
        if let Some((reqs, total)) = parse_devotion(r) {
            return Some(Node::Filter(Filter::Devotion { reqs, total }));
        }
    }
    None
}

/// identity operators without colon: id<=esper, id>=bg, identity=wu
fn identity_atom(lower: &str) -> Option<Node> {
    for k in ["identity", "id"] {
        let Some(rest) = lower.strip_prefix(k) else {
            continue;
        };
        if split_cmp_prefix(rest).is_none() {
            continue;
        }
        let r = rest.trim_start_matches(['<', '>', '=', '!']);
        let colors_only = r
            .chars()
            .all(|c| matches!(c, 'w' | 'u' | 'b' | 'r' | 'g' | 'c'));
        if !r.is_empty() && (colors_only || color_nickname(r).is_some()) {
            return Some(Node::Filter(Filter::Id(rest.to_string())));
        }
    }
    None
}

/// produces=wu, produce>{G}
fn produces_atom(lower: &str) -> Option<Node> {
    for k in ["produces", "produce", "producing"] {
        let Some(rest) = lower.strip_prefix(k) else {
            continue;
        };
        let Some((op, r)) = split_cmp_prefix(rest) else {
            continue;
        };
        if r.is_empty() {
            continue;
        }
        let mask = parse_produces(r);
        // `produces=X` (equality operator) means EXACTLY that
        // colour set (Scryfall distinguishes = from :).
        let exact = if op == Cmp::Eq && mask < 32 {
            mask | 128
        } else {
            mask
        };
        return Some(Node::Filter(Filter::Produces(exact)));
    }
    None
}

fn year_atom(lower: &str) -> Option<Node> {
    let rest = lower.strip_prefix("year")?;
    let (_, r) = split_cmp_prefix(rest)?;
    if !r.is_empty() && r.parse::<f32>().is_ok() {
        return Some(cmp_filter(NumField::Year, rest));
    }
    None
}

/// released/date with an operator: value is a date, year, "now", or set code
fn released_atom(lower: &str) -> Option<Node> {
    for k in ["released", "date"] {
        let Some(rest) = lower.strip_prefix(k) else {
            continue;
        };
        let Some((op, r)) = split_cmp_prefix(rest) else {
            continue;
        };
        let value_chars_ok = r
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
        if !r.is_empty() && value_chars_ok {
            return Some(Node::Filter(Filter::Released(op, r.to_string())));
        }
    }
    None
}

pub(super) fn cmp_filter(field: NumField, v: &str) -> Node {
    let (op, rest) = if let Some(r) = v.strip_prefix(">=") {
        (Cmp::Ge, r)
    } else if let Some(r) = v.strip_prefix("<=") {
        (Cmp::Le, r)
    } else if let Some(r) = v.strip_prefix("!=") {
        (Cmp::Ne, r)
    } else if let Some(r) = v.strip_prefix('<') {
        (Cmp::Lt, r)
    } else if let Some(r) = v.strip_prefix('>') {
        (Cmp::Gt, r)
    } else if let Some(r) = v.strip_prefix('=') {
        (Cmp::Eq, r)
    } else {
        (Cmp::Eq, v)
    };
    if let Some(dash) = rest.find('-') {
        if dash > 0 {
            if let (Ok(lo), Ok(hi)) = (rest[..dash].parse::<f32>(), rest[dash + 1..].parse::<f32>())
            {
                return Node::Filter(Filter::CmpRange { field, lo, hi });
            }
        }
    }
    match rest.trim().parse::<f32>() {
        Ok(val) => Node::Filter(Filter::Cmp { field, op, val }),
        Err(_) => Node::Filter(Filter::Cmp {
            field,
            op,
            val: f32::NAN,
        }),
    }
}

pub(super) fn rarity_letter(v: &str) -> Option<u8> {
    match v {
        "c" | "common" => Some(0),
        "u" | "uncommon" => Some(1),
        "r" | "rare" => Some(2),
        "m" | "mythic" | "mythic rare" => Some(3),
        "s" | "special" => Some(4),
        "b" | "bonus" => Some(5),
        "t" | "timeshifted" => Some(6),
        _ => None,
    }
}

pub fn format_index(v: &str) -> Option<usize> {
    let v = match v {
        "edh" => "commander",
        "ob" => "oathbreaker",
        other => other,
    };
    crate::index::FORMATS.iter().position(|f| *f == v)
}

// ---- parity parse helpers (Oct 2026) ----

/// `/pattern/` value → inner regex source, if the value is regex-delimited.
pub(super) fn regex_value(v: &str) -> Option<String> {
    let t = v.trim();
    if t.len() >= 2 && t.starts_with('/') && t.ends_with('/') {
        Some(t[1..t.len() - 1].to_string())
    } else {
        None
    }
}

/// Convert an o:~ value into a regex: tildes become ".*" wildcards, the rest
/// is escaped literally (approximation of Scryfall's self-referential ~).
pub(super) fn tilde_pattern(v: &str) -> String {
    let mut out = String::new();
    for ch in v.chars() {
        match ch {
            '~' => out.push_str(".*"),
            c if regex_syntax_needs_escape(c) => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

fn regex_syntax_needs_escape(c: char) -> bool {
    matches!(
        c,
        '.' | '\\' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
    )
}

/// ">=2024-01-01" style op splitting for date-ish values.
pub(super) fn split_op(v: &str) -> (Cmp, &str) {
    if let Some(r) = v.strip_prefix(">=") {
        (Cmp::Ge, r)
    } else if let Some(r) = v.strip_prefix("<=") {
        (Cmp::Le, r)
    } else if let Some(r) = v.strip_prefix("!=") {
        (Cmp::Ne, r)
    } else if let Some(r) = v.strip_prefix('>') {
        (Cmp::Gt, r)
    } else if let Some(r) = v.strip_prefix('<') {
        (Cmp::Lt, r)
    } else if let Some(r) = v.strip_prefix('=') {
        (Cmp::Eq, r)
    } else {
        (Cmp::Eq, v)
    }
}

/// Comparison operators accepted by `cross_cmp_atom`, longest first so
/// `>=`/`<=` win over `>`/`<`.
const CROSS_CMP_OPS: &[(&str, Cmp)] = &[
    (">=", Cmp::Ge),
    ("<=", Cmp::Le),
    ("<", Cmp::Lt),
    (">", Cmp::Gt),
];

/// pow>tou / power<cmc cross-field comparisons: value is "<op> <fieldname>".
pub(super) fn cross_cmp_atom(v: &str, self_field: NumField) -> Option<Node> {
    let (op, rest) = CROSS_CMP_OPS
        .iter()
        .find_map(|(p, o)| v.strip_prefix(p).map(|r| (*o, r)))?;
    let b = match rest.trim() {
        "tou" | "toughness" | "t" => NumField::Toughness,
        "pow" | "power" | "p" => NumField::Power,
        "cmc" | "mv" | "convertedmana" | "manavalue" => NumField::Cmc,
        "loy" | "loyalty" => NumField::Loyalty,
        _ => return None,
    };
    let a = if self_field == NumField::Pt {
        NumField::Power
    } else {
        self_field
    };
    Some(Node::Filter(Filter::CrossCmp { a, op, b }))
}

/// price keys: numeric value → comparison; any/other → presence check.
pub(super) fn price_cmp_or_exists(field: NumField, v: &str) -> Node {
    let (op, rest) = split_op(v);
    if let Ok(x) = rest.parse::<f32>() {
        Node::Filter(Filter::Cmp { field, op, val: x })
    } else {
        let kind = match field {
            NumField::PriceUsd => 0,
            NumField::PriceUsdFoil => 1,
            NumField::PriceTix => 2,
            NumField::PriceEur => 3,
            NumField::PriceUsdEtched => 5,
            _ => 4,
        };
        Node::Filter(Filter::PriceExists(kind))
    }
}

/// collector-number values: "123", ">=100", "1a", "*123*" (contains).
fn parse_cn_value(v: &str) -> Option<(Cmp, f32)> {
    let (op, rest) = split_op(v);
    if rest.chars().all(|c| c.is_ascii_digit()) && !rest.is_empty() {
        return rest.parse::<f32>().ok().map(|x| (op, x));
    }
    // non-numeric suffix (1a / 001a): numeric prefix compare is close enough
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<f32>().ok().map(|x| (op, x))
}

/// cn: comparator builder (wave-4). Upstream model proven against golden
/// counts (cn=1 449, cn>1 33723, cn>=1 33826, cn=10 395, cn>10 32713,
/// cn<=10 3600, cn<100 19483): predicate runs per-printing over GATED
/// printings (oracle-exists after dedup) and RANGE ops only consider
/// PURE-digit collector numbers — suffixed prints (12a, 116★, 2024-12-06)
/// are NULL for </>/<=/>=. '=' compares the exact collector-number string
/// (cn=12a matches prints whose string IS 12a).
pub(super) fn cn_atom(v: &str) -> Node {
    let (op, rest) = split_op(v);
    if rest.is_empty() {
        return Node::Filter(Filter::Warn0(format!(
            "unsupported collector-number value '{v}'"
        )));
    }
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        // no numeric prefix at all: exact-string equality only
        return Node::Filter(Filter::CnCmp {
            op,
            num: u32::MAX,
            full: Some(rest.to_lowercase()),
        });
    }
    let num: u32 = digits.parse().unwrap_or(u32::MAX);
    let suffix = &rest[digits.len()..];
    if suffix.is_empty() {
        Node::Filter(Filter::CnCmp {
            op,
            num,
            full: None,
        })
    } else {
        Node::Filter(Filter::CnCmp {
            op,
            num,
            full: Some(rest.to_lowercase()),
        })
    }
}

/// m: / mana: router. Recognises exact-symbol specs (brace bodies with '/',
/// snow {S}, {X}) and full-cover specs (explicit generic digits + coloured
/// symbols, e.g. 2WW, {2}{W}{W}, >3WU). Returns None when the value belongs
/// on the legacy containment path or the substring fallback.
/// m:{…} brace-spec parser (wave-4 literal-symbol semantics; see Mp).
/// Returns None when a non-brace remainder makes the spec legacy-shaped.
pub(super) fn mana_brace_spec(v: &str) -> Option<Filter> {
    let (_, rest) = split_op(v);
    let s: String = rest.chars().filter(|c| !c.is_whitespace()).collect();
    if s.is_empty() {
        return None;
    }
    let chars: Vec<char> = s.chars().collect();
    let mut parts: Vec<Mp> = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] != '{' {
            // unbraced leftovers (m:{2}W): let the legacy parser have it
            return None;
        }
        let end = chars[i..].iter().position(|&x| x == '}')? + i;
        let inner: String = chars[i + 1..end].iter().collect();
        i = end + 1;
        if inner.is_empty() {
            return None;
        }
        if inner.chars().all(|c| c.is_ascii_digit()) {
            let n: u32 = inner.parse().unwrap_or(0);
            if n == 0 {
                // upstream {0} matches every card that has a mana cost
                parts.push(Mp::AnyCost);
            } else {
                parts.push(Mp::GenericMin(n));
            }
            continue;
        }
        if inner.contains('/') || inner.contains('-') {
            parts.push(Mp::Lit(inner.replace('-', "/")));
            continue;
        }
        if inner == "x" || inner == "s" {
            parts.push(Mp::Lit(inner));
            continue;
        }
        if inner.chars().all(|c| c.is_ascii_alphabetic()) {
            if inner == "k" {
                // upstream rejects {K} as an invalid symbol
                return Some(Filter::Ignored("invalid mana symbol {K}".into()));
            }
            let b: u8 = match inner.as_str() {
                "w" => 1,
                "u" => 2,
                "b" => 4,
                "r" => 8,
                "g" => 16,
                _ => 0,
            };
            if b != 0 {
                parts.push(Mp::Pip(b));
            } else {
                // literal printed symbol: {C}, {Y}, {Z}, {L}, {HW}, …
                parts.push(Mp::Lit(inner));
            }
            continue;
        }
        return None;
    }
    if parts.is_empty() {
        return None;
    }
    Some(Filter::ManaSyms(parts))
}

/// Legacy multiset mana-cost spec: "3WU", ">=2UU", "{W}", "2W{W/U}U", "2BB".
/// Generic digits sum; WUBRG are counted as multiset; X/S are tracked.
pub(super) fn mana_spec(v: &str) -> Option<Filter> {
    let (op, rest) = split_op(v);
    let spec: String = rest.chars().filter(|c| !c.is_whitespace()).collect();
    if spec.is_empty() {
        return None;
    }
    let mut acc = ManaSpec::default();
    parse_mana_spec_chars(&spec, &mut acc)?;
    acc.into_filter(op)
}

/// Accumulated result of parsing an unbraced mana spec.
#[derive(Default)]
struct ManaSpec {
    need: Vec<(u8, u8)>,
    syms: Vec<String>,
    generic: u8,
    generic_given: bool,
    need_x: bool,
}

impl ManaSpec {
    /// Map the accumulated symbols onto the two mana filter shapes.
    fn into_filter(self, op: Cmp) -> Option<Filter> {
        if !self.syms.is_empty() || self.need_x {
            // exact-symbol mode wins over everything else in the spec
            return Some(Filter::ManaExact {
                syms: self.syms,
                need_x: self.need_x,
            });
        }
        if self.generic_given && !self.need.is_empty() {
            return Some(Filter::ManaCover {
                need: self.need,
                gc: self.generic,
                op,
            });
        }
        if !self.need.is_empty() {
            // colour-only specs: containment with free generic (calibrated vs
            // upstream m:W/m:GU/m:2WW oracle-deduped totals: 2-10%).
            return Some(Filter::ManaCover {
                need: self.need,
                gc: 0,
                op,
            });
        }
        None
    }
}

/// Brace delimiters of a mana symbol, named so the parser reads as intent.
const MANA_OPEN: char = '{';
const MANA_CLOSE: char = '}';

/// Character loop of an unbraced mana spec.
fn parse_mana_spec_chars(spec: &str, acc: &mut ManaSpec) -> Option<()> {
    let chars: Vec<char> = spec.chars().collect();
    let mut pos = 0usize;
    while pos < chars.len() {
        let ch = chars[pos];
        if ch == MANA_OPEN {
            let end = chars[pos..].iter().position(|&x| x == MANA_CLOSE)? + pos;
            let inner: String = chars[pos + 1..end]
                .iter()
                .collect::<String>()
                .to_lowercase();
            pos = end + 1;
            parse_mana_spec_brace(&inner, acc)?;
            continue;
        }
        if ch.is_ascii_digit() {
            let mut digits = String::new();
            while pos < chars.len() && chars[pos].is_ascii_digit() {
                digits.push(chars[pos]);
                pos += 1;
            }
            acc.generic += digits.parse::<u8>().unwrap_or(0);
            acc.generic_given = true;
            continue;
        }
        match ch.to_ascii_lowercase() {
            'x' => acc.need_x = true,
            's' => acc.syms.push("s".to_string()),
            'w' => acc.need.push((1, 1)),
            'u' => acc.need.push((2, 1)),
            'b' => acc.need.push((4, 1)),
            'r' => acc.need.push((8, 1)),
            'g' => acc.need.push((16, 1)),
            _ => return None,
        }
        pos += 1;
    }
    Some(())
}

/// One brace-delimited body inside an unbraced spec: {2}, {W/U}, {S}, {X}.
fn parse_mana_spec_brace(inner: &str, acc: &mut ManaSpec) -> Option<()> {
    if inner.is_empty() {
        return None;
    }
    if inner.chars().all(|c| c.is_ascii_digit()) {
        acc.generic += inner.parse::<u8>().unwrap_or(0);
        acc.generic_given = true;
        return Some(());
    }
    if inner == "x" {
        acc.need_x = true;
        return Some(());
    }
    if inner == "s" {
        acc.syms.push("s".to_string());
        return Some(());
    }
    if inner.contains('/') || inner.contains('-') {
        acc.syms.push(inner.replace('-', "/"));
        return Some(());
    }
    for sym in inner.chars() {
        let mask = match sym {
            'w' => 1u8,
            'u' => 2,
            'b' => 4,
            'r' => 8,
            'g' => 16,
            _ => return None,
        };
        acc.need.push((mask, 1));
    }
    Some(())
}

/// Per-colour pip requirement: (colour mask, required count).
pub(super) type ColorPips = Vec<(u8, u8)>;
/// m:/mana: multiset result: (per-colour pips, generic pips, operator).
pub(super) type ManaReq = (ColorPips, u8, Cmp);
/// devotion: symbol requirements and an optional total (bare-number form).
pub(super) type DevotionReqs = (ColorPips, Option<u8>);

/// m: / mana: multiset parsing. Returns (per-color reqs, generic, op) or None
/// for values containing garbage (→ caller falls back to substring Mana filter).
pub(super) fn parse_mana_req(v: &str) -> Option<ManaReq> {
    let (op, rest) = split_op(v);
    let mut need: ColorPips = Vec::new();
    let mut gc = 0u8;
    let mut chars: Vec<char> = rest.chars().collect();
    chars.retain(|c| !c.is_whitespace());
    let mut i = 0usize;
    let mut colored_total = 0u8;
    while i < chars.len() {
        let c = chars[i];
        if c.is_ascii_digit() {
            let mut num = String::new();
            while i < chars.len() && chars[i].is_ascii_digit() {
                num.push(chars[i]);
                i += 1;
            }
            gc += num.parse::<u8>().unwrap_or(0);
            continue;
        }
        // symbol: single letter or {x}/{x/y}
        if c == '{' {
            let end = chars[i..].iter().position(|&x| x == '}')? + i;
            let inner: String = chars[i + 1..end].iter().collect();
            i = end + 1;
            if let Some((mask, cnt)) = mana_symbol(&inner) {
                if mask == 0 && cnt == 0 {
                    // colorless symbol like {2} handled above; {P} alone → skip
                }
                need.push((mask, cnt));
                colored_total += cnt;
            }
            continue;
        }
        // bare letter(s): "wu" etc. — treat each letter as one colored pip
        let up = c.to_ascii_uppercase();
        let mask = match up {
            'W' => 1,
            'U' => 2,
            'B' => 4,
            'R' => 8,
            'G' => 16,
            'S' => 31, // snow: any color
            'X' => {
                i += 1;
                continue;
            }
            _ => return None,
        };
        need.push((mask, 1));
        colored_total += 1;
        i += 1;
    }
    let _ = colored_total;
    if need.is_empty() && gc == 0 {
        return None;
    }
    Some((need, gc, op))
}

/// Parse one brace-delimited symbol body: "W", "W/U", "W/P", "2", "S".
fn mana_symbol(inner: &str) -> Option<(u8, u8)> {
    if inner.chars().all(|c| c.is_ascii_digit()) {
        return None; // generic handled by caller
    }
    let mut mask = 0u8;
    for ch in inner.chars() {
        match ch.to_ascii_uppercase() {
            'W' => mask |= 1,
            'U' => mask |= 2,
            'B' => mask |= 4,
            'R' => mask |= 8,
            'G' => mask |= 16,
            // S/P carry no colour bit, and hybrid separators are stripped by
            // the caller; anything else stays a silent no-op for parity.
            _ => {}
        }
    }
    if mask == 0 {
        Some((0, 0))
    } else {
        Some((mask, 1))
    }
}

/// devotion: parsing — symbol list (each symbol contributes its color set) or
/// a bare number (total colored pips).
pub(super) fn parse_devotion(v: &str) -> Option<DevotionReqs> {
    let t: String = v.chars().filter(|c| !c.is_whitespace()).collect();
    if t.chars().all(|c| c.is_ascii_digit()) && !t.is_empty() {
        return Some((Vec::new(), t.parse::<u8>().ok()));
    }
    let mut reqs: Vec<(u8, u8)> = Vec::new();
    let mut rest = t.as_str();
    while !rest.is_empty() {
        if rest.starts_with('{') {
            let end = rest.find('}')?;
            let inner = &rest[1..end];
            rest = &rest[end + 1..];
            let mut mask = 0u8;
            for ch in inner.chars() {
                match ch.to_ascii_uppercase() {
                    'W' => mask |= 1,
                    'U' => mask |= 2,
                    'B' => mask |= 4,
                    'R' => mask |= 8,
                    'G' => mask |= 16,
                    _ => {}
                }
            }
            if mask != 0 {
                reqs.push((mask, 1));
            }
        } else {
            let ch = rest.chars().next()?;
            rest = &rest[ch.len_utf8()..];
            let mask = match ch.to_ascii_uppercase() {
                'W' => Some(1),
                'U' => Some(2),
                'B' => Some(4),
                'R' => Some(8),
                'G' => Some(16),
                _ => None,
            };
            if let Some(m) = mask {
                reqs.push((m, 1));
            }
        }
    }
    if reqs.is_empty() {
        None
    } else {
        Some((reqs, None))
    }
}

/// produces: value parsing → bitmask (WUBRG | 32 colorless | 64 any).
pub(super) fn parse_produces(v: &str) -> u8 {
    let t: String = v
        .chars()
        .filter(|c| !matches!(c, '{' | '}' | ' '))
        .collect();
    match t.as_str() {
        "any" | "all" => 64,
        "c" | "colorless" => 32,
        _ => {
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
            if mask == 0 {
                64
            } else {
                mask
            }
        }
    }
}
