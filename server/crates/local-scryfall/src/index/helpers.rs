//! Small shared accessors over `serde_json` values and the enum/rank
//! conversions shared by the bulk parser, the side index and the loaders.

use super::flags::{L_BANNED, L_LEGAL, L_NOT_LEGAL, L_RESTRICTED, RARITY_OTHER};
use serde_json::Value;

pub(crate) fn legality_code(s: &str) -> u32 {
    match s {
        "legal" => L_LEGAL,
        "banned" => L_BANNED,
        "restricted" => L_RESTRICTED,
        _ => L_NOT_LEGAL,
    }
}

pub(crate) fn num_of(v: &Value) -> f32 {
    match v {
        Value::Number(n) => n.as_f64().map_or(f32::NAN, |f| f as f32),
        Value::String(s) => s.trim().parse::<f32>().unwrap_or(f32::NAN),
        _ => f32::NAN,
    }
}

pub(crate) fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(|x| x.as_str()).unwrap_or("")
}

pub(crate) fn parse_released(s: &str) -> u32 {
    // "2024-08-02" -> 20240802
    let b = s.as_bytes();
    if b.len() >= 10 && b[4] == b'-' && b[7] == b'-' {
        let digits: Option<u32> = [0, 1, 2, 3, 5, 6, 8, 9].iter().try_fold(0u32, |acc, &i| {
            b[i].is_ascii_digit()
                .then_some(acc * 10 + u32::from(b[i] - b'0'))
        });
        digits.unwrap_or(0)
    } else {
        0
    }
}

pub fn parse_cn(s: &str) -> u32 {
    let digits: String = s.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().unwrap_or(u32::MAX)
}
pub(crate) fn push_json_str(out: &mut String, s: &str) {
    use std::fmt::Write as _;
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            // INFALLIBLE: writing to a String never fails (no IO behind it).
            c if (u32::from(c) < 0x20) => {
                write!(out, "\\u{cp:04x}", cp = u32::from(c)).expect("String write");
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

pub(crate) fn fmt_f32(v: f32) -> String {
    // Exact comparison is intentional: an integral f32 has a zero fraction
    // exactly, and an epsilon window would flip near-integral prices (e.g.
    // 2.9999999) to integer rendering, changing JSON output.
    #[expect(clippy::float_cmp, reason = "exact integral test, not fuzzy")]
    if v == v.floor() {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}
pub(crate) fn str_of_rarity(r: u8) -> &'static str {
    match r {
        0 => "common",
        1 => "uncommon",
        2 => "rare",
        3 => "mythic",
        5 => "bonus",
        6 => "timeshifted",
        // 4 ("special") and any out-of-rank value render as "special".
        _ => "special",
    }
}

/// Rarity rank for a Scryfall rarity string (unknown -> `RARITY_OTHER`).
pub fn rarity_rank(s: &str) -> u8 {
    match s {
        "common" => 0,
        "uncommon" => 1,
        "rare" => 2,
        "mythic" | "mythic rare" | "mythic_rare" => 3,
        "special" => 4,
        "bonus" => 5,
        "timeshifted" => 6,
        _ => RARITY_OTHER,
    }
}

/// Colour bitmask (W=1 U=2 B=4 R=8 G=16) over Scryfall colour-name arrays.
pub(crate) fn color_mask(v: &[String]) -> u8 {
    let mut m = 0u8;
    for c in v {
        match c.as_str() {
            "W" => m |= 1,
            "U" => m |= 2,
            "B" => m |= 4,
            "R" => m |= 8,
            "G" => m |= 16,
            _ => {}
        }
    }
    m
}

/// `name` and `flavor_name` joined with a space so a stem can never cross the
/// boundary. `pow*` then answers as a plain substring test.
pub fn norm_name_text(name: &str, flavor_name: &str) -> String {
    let mut out = String::with_capacity(name.len() + flavor_name.len() + 1);
    for src in [name, flavor_name] {
        for ch in src.to_lowercase().chars() {
            if ch.is_ascii_alphanumeric() {
                out.push(ch);
            }
        }
        out.push(' ');
    }
    out
}

/// Sentinel for a P/T/loyalty box printed as '*' (distinct from NAN=absent).
/// Upstream compares it as 0 (#246): pow<=3, pow=0 and pow>=0 match a `*` power,
/// pow=3, pow>0 and pow<0 do not (golden pow<1 1064 vs numeric-only 807).
/// `?` shares the sentinel; its upstream comparison is unverified.
pub const STAR: f32 = -3.0;

pub(crate) fn pt_num(v: Option<&Value>) -> f32 {
    match v {
        None => f32::NAN,
        Some(x) => match x.as_str().map(str::trim) {
            Some("*" | "?") => STAR,
            Some(s) if s.contains('*') => star_expr_num(s),
            _ => num_of(x),
        },
    }
}

/// Comparison value of a `*` expression (`1+*`, `7-*`, `*+1`, `*²`): upstream
/// takes `*` as 0 (#246, probed: `!Tarmogoyf tou=1` matches its `1+*`,
/// Shapeshifter `7-*` matches tou=7). Unknown shapes stay NaN (never match).
/// `*-N` (none printed today) is only partly representable: top-level `*-3`
/// collides with STAR and face packs drop negatives.
pub(crate) fn star_expr_num(s: &str) -> f32 {
    let s = s.trim();
    if s == "*²" {
        return 0.0;
    }
    let num = |n: &str| n.trim().parse::<f32>().unwrap_or(f32::NAN);
    if let Some(n) = s.strip_suffix("+*").or_else(|| s.strip_suffix("-*")) {
        num(n)
    } else if let Some(n) = s.strip_prefix("*+") {
        num(n)
    } else if let Some(n) = s.strip_prefix("*-") {
        -num(n)
    } else {
        f32::NAN
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::pack_face_nums;
    use super::{pt_num, STAR};
    use serde_json::json;

    fn pt(s: &str) -> u32 {
        pt_num(Some(&json!(s))).to_bits()
    }

    /// #246: upstream compares `*` as 0, so `1+*` (Tarmogoyf) is 1.
    #[test]
    fn star_expressions_take_star_as_zero() {
        assert_eq!(pt("1+*"), 1.0_f32.to_bits());
        assert_eq!(pt("*+1"), 1.0_f32.to_bits());
        assert_eq!(pt("7-*"), 7.0_f32.to_bits());
        assert_eq!(pt("*-1"), (-1.0_f32).to_bits());
        assert_eq!(pt("*²"), 0.0_f32.to_bits());
        assert!(
            f32::from_bits(pt("1+*+*")).is_nan(),
            "unknown shapes never match"
        );
        assert_eq!(pt("*"), STAR.to_bits());
        assert_eq!(pt("3"), 3.0_f32.to_bits());
        assert!(pt_num(None).is_nan());
    }

    #[test]
    fn face_pack_keeps_star_expressions() {
        let (pow, tou, _, _) = pack_face_nums(&[json!({"power": "*", "toughness": "1+*"})]);
        assert_eq!(pow, 255, "bare * keeps its own code");
        assert_eq!(tou, 2, "1+* packs as value 1 (code = value + 1)");
    }
}
