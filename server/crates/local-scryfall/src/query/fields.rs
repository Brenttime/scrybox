//! Value builders: colon-less bare atoms, numeric/cn/price/mana/devotion
//! value parsing and the small shared operator splitters.

use crate::query::ast::{Cmp, Filter, Mp, Node, NumField};
use crate::query::color::color_nickname;
use crate::query::lexer::split_cmp_prefix;

/// Colon-less numeric/date/price/cross-field atoms Scryfall accepts:
/// `usd>5`, `eur<=0.5`, `tix>1`, `usd_foil>2`, `edhrec<100`, `prints>=3`,
/// `year=2024`, `released>2024-01-01`, `pow>tou`, `t<pow`. The colon forms
/// (`usd:>5`) already go through build_filter; this covers the spellings
/// without a colon, which previously fell through to free-text search.
pub(super) fn bare_field_atom(text: &str) -> Option<Node> {
    let lower = text.to_lowercase();
    // cross-field comparisons first: pow>tou, t<pow, toughness>=power, ...
    for (ak, a) in [
        ("power", NumField::Power),
        ("pow", NumField::Power),
        ("p", NumField::Power),
        ("toughness", NumField::Toughness),
        ("tou", NumField::Toughness),
        ("t", NumField::Toughness),
    ] {
        if let Some(rest) = lower.strip_prefix(ak) {
            if let Some((op, r)) = split_cmp_prefix(rest) {
                let b = match r {
                    "tou" | "toughness" | "t" => NumField::Toughness,
                    "pow" | "power" | "p" => NumField::Power,
                    "cmc" | "mv" | "convertedmana" | "manavalue" => NumField::Cmc,
                    "loy" | "loyalty" => NumField::Loyalty,
                    _ => continue,
                };
                return Some(Node::Filter(Filter::CrossCmp { a, op, b }));
            }
        }
    }
    // price / rank / count keys with a numeric value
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
        if let Some(rest) = lower.strip_prefix(k) {
            if let Some((_, r)) = split_cmp_prefix(rest) {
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
        }
    }
    // rarity letter orderings: r>=r (common < uncommon < rare < mythic < ...)
    for k in ["rarity", "r"] {
        if let Some(rest) = lower.strip_prefix(k) {
            if let Some((op, r)) = split_cmp_prefix(rest) {
                if let Some(rank) = rarity_letter(r) {
                    let ranks: Vec<u8> = match op {
                        Cmp::Gt => (rank + 1..=6).collect(),
                        Cmp::Ge => (rank..=6).collect(),
                        Cmp::Lt => (0..rank).collect(),
                        Cmp::Le => (0..=rank).collect(),
                        Cmp::Ne => (0..=6).filter(|&x| x != rank).collect(),
                        Cmp::Eq => vec![rank],
                    };
                    return Some(if ranks.len() == 1 {
                        Node::Filter(Filter::Rarity(ranks[0]))
                    } else {
                        Node::Or(
                            ranks
                                .into_iter()
                                .map(|x| Node::Filter(Filter::Rarity(x)))
                                .collect(),
                        )
                    });
                }
            }
        }
    }
    // multiset mana costs: m>3WU, mana>=2UU
    for k in ["m", "mana", "manacost"] {
        if let Some(rest) = lower.strip_prefix(k) {
            if split_cmp_prefix(rest).is_some() {
                // brace specs (m:{Y}, m:{C}, m:{1}, m:{W}{U}, …) ride the
                // literal-symbol model; unbraced specs keep the legacy path.
                if rest.contains('{') {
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
        }
    }
    // devotion>=5, dev<2
    for k in ["devotion", "dev"] {
        if let Some(rest) = lower.strip_prefix(k) {
            if let Some((_, r)) = split_cmp_prefix(rest) {
                if let Some((reqs, total)) = parse_devotion(r) {
                    return Some(Node::Filter(Filter::Devotion { reqs, total }));
                }
            }
        }
    }
    // identity operators without colon: id<=esper, id>=bg, identity=wu
    for k in ["identity", "id"] {
        if let Some(rest) = lower.strip_prefix(k) {
            if split_cmp_prefix(rest).is_some() {
                let r = rest.trim_start_matches(['<', '>', '=', '!']);
                if !r.is_empty()
                    && (r.chars().all(|c| matches!(c, 'w' | 'u' | 'b' | 'r' | 'g' | 'c'))
                        || color_nickname(r).is_some())
                {
                    return Some(Node::Filter(Filter::Id(rest.to_string())));
                }
            }
        }
    }
    // produces=wu, produce>{G}
    for k in ["produces", "produce", "producing"] {
        if let Some(rest) = lower.strip_prefix(k) {
            if let Some((op, r)) = split_cmp_prefix(rest) {
                if !r.is_empty() {
                    let mask = parse_produces(r);
                    // `produces=X` (equality operator) means EXACTLY that
                    // colour set (Scryfall distinguishes = from :).
                    return Some(Node::Filter(Filter::Produces(if op == Cmp::Eq && mask < 32 {
                        mask | 128
                    } else {
                        mask
                    })));
                }
            }
        }
    }
    if let Some(rest) = lower.strip_prefix("year") {
        if let Some((_, r)) = split_cmp_prefix(rest) {
            if !r.is_empty() && r.parse::<f32>().is_ok() {
                return Some(cmp_filter(NumField::Year, rest));
            }
        }
    }
    // released/date with an operator: value is a date, year, "now", or set code
    for k in ["released", "date"] {
        if let Some(rest) = lower.strip_prefix(k) {
            if let Some((op, r)) = split_cmp_prefix(rest) {
                if !r.is_empty()
                    && r.chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
                {
                    return Some(Node::Filter(Filter::Released(op, r.to_string())));
                }
            }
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
        Err(_) => Node::Filter(Filter::Cmp { field, op, val: f32::NAN }),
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
        '.' | '\\' | '+' | '*' | '?' | '(' | ')' | '|' | '(' | ')' | '[' | ']' | '{' | '}' | '^' | '$'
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

/// pow>tou / power<cmc cross-field comparisons: value is "<op> <fieldname>".
pub(super) fn cross_cmp_atom(v: &str, self_field: NumField) -> Option<Node> {
    let (op, rest) = if let Some(r) = v.strip_prefix(">=") {
        (Cmp::Ge, r)
    } else if let Some(r) = v.strip_prefix("<=") {
        (Cmp::Le, r)
    } else if let Some(r) = v.strip_prefix('<') {
        (Cmp::Lt, r)
    } else if let Some(r) = v.strip_prefix('>') {
        (Cmp::Gt, r)
    } else {
        return None;
    };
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
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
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

pub(super) fn mana_spec(v: &str) -> Option<Filter> {
    let (op, rest) = split_op(v);
    let s: String = rest.chars().filter(|c| !c.is_whitespace()).collect();
    if s.is_empty() {
        return None;
    }
    let chars: Vec<char> = s.chars().collect();
    let mut need: Vec<(u8, u8)> = Vec::new();
    let mut syms: Vec<String> = Vec::new();
    let mut gc = 0u8;
    let mut gc_given = false;
    let mut need_x = false;
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == '{' {
            let end = chars[i..].iter().position(|&x| x == '}')? + i;
            let inner: String = chars[i + 1..end].iter().collect::<String>().to_lowercase();
            i = end + 1;
            if inner.is_empty() {
                return None;
            }
            if inner.chars().all(|x| x.is_ascii_digit()) {
                gc += inner.parse::<u8>().unwrap_or(0);
                gc_given = true;
                continue;
            }
            if inner == "x" {
                need_x = true;
                continue;
            }
            if inner == "s" {
                syms.push("s".to_string());
                continue;
            }
            if inner.contains('/') || inner.contains('-') {
                syms.push(inner.replace('-', "/"));
                continue;
            }
            for ch in inner.chars() {
                let m = match ch {
                    'w' => 1u8,
                    'u' => 2,
                    'b' => 4,
                    'r' => 8,
                    'g' => 16,
                    _ => return None,
                };
                need.push((m, 1));
            }
            continue;
        }
        if c.is_ascii_digit() {
            let mut num = String::new();
            while i < chars.len() && chars[i].is_ascii_digit() {
                num.push(chars[i]);
                i += 1;
            }
            gc += num.parse::<u8>().unwrap_or(0);
            gc_given = true;
            continue;
        }
        match c.to_ascii_lowercase() {
            'x' => need_x = true,
            's' => syms.push("s".to_string()),
            'w' => need.push((1, 1)),
            'u' => need.push((2, 1)),
            'b' => need.push((4, 1)),
            'r' => need.push((8, 1)),
            'g' => need.push((16, 1)),
            _ => return None,
        }
        i += 1;
    }
    if !syms.is_empty() || need_x {
        // exact-symbol mode wins over everything else in the spec
        return Some(Filter::ManaExact { syms, need_x });
    }
    if gc_given && !need.is_empty() {
        return Some(Filter::ManaCover { need, gc, op });
    }
    if !need.is_empty() {
        // colour-only specs: containment with free generic (calibrated vs
        // upstream m:W/m:GU/m:2WW oracle-deduped totals: 2-10%).
        return Some(Filter::ManaCover { need, gc: 0, op });
    }
    None
}

/// m: / mana: multiset parsing. Returns (per-color reqs, generic, op) or None
/// for values containing garbage (→ caller falls back to substring Mana filter).
pub(super) fn parse_mana_req(v: &str) -> Option<(Vec<(u8, u8)>, u8, Cmp)> {
    let (op, rest) = split_op(v);
    let mut need: Vec<(u8, u8)> = Vec::new();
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
            'S' | 'P' => {}
            '/' | '-' => {}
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
pub(super) fn parse_devotion(v: &str) -> Option<(Vec<(u8, u8)>, Option<u8>)> {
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
    let t = v.replace('{', "").replace('}', "").replace(' ', "");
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
