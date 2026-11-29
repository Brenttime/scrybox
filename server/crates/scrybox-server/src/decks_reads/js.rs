//! JS-semantics twins shared by the deck read routes (and, where noted, the
//! decklist importer). One behaviour per function, pinned by the unit tests
//! in the parent module.

use std::cmp::Ordering;

use serde_json::Value;

/// ECMAScript WhiteSpace + LineTerminator set used by `Number(String)`.
/// Identical to the JS regex `\s` class (used by the decklist importer).
pub(crate) fn js_trim(s: &str) -> &str {
    let is_ws = |c: char| {
        matches!(
            c,
            ' ' | '\t'
                | '\u{000b}'
                | '\u{000c}'
                | '\r'
                | '\n'
                | '\u{00a0}'
                | '\u{feff}'
                | '\u{1680}'
                | '\u{2000}'
                ..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
        )
    };
    let t = s.trim_start_matches(is_ws);
    t.trim_end_matches(is_ws)
}

/// JS `Number(x)` over a driver/JSON value (`ToPrimitive` first, so arrays
/// stringify through `join(',')`).
pub(crate) fn js_number(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN, // undefined
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(*b),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(other) => {
            let s = js_to_string(Some(other));
            let s = js_trim(&s);
            if s.is_empty() {
                return 0.0;
            }
            match s {
                "Infinity" | "+Infinity" => f64::INFINITY,
                "-Infinity" => f64::NEG_INFINITY,
                _ => {
                    let (sign, body) = match s.as_bytes()[0] {
                        b'-' => (-1.0, &s[1..]),
                        b'+' => (1.0, &s[1..]),
                        _ => (1.0, s),
                    };
                    if body.len() > 2 && body.starts_with("0x") {
                        return i64::from_str_radix(&body[2..], 16)
                            .map(|i| sign * i as f64)
                            .unwrap_or(f64::NAN);
                    }
                    js_decimal(body).map_or(f64::NAN, |f| sign * f)
                }
            }
        }
    }
}

/// Strict decimal/exponent grammar (Rust's f64 parser accepts `inf`/`_`/
/// leading `+`, JS's does not; we pre-validate the token).
pub(super) fn js_decimal(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    let mut i = 0;
    let mut digits = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
        digits += 1;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return None;
    }
    // Optional exponent (JS Number accepts 1e3 / 1e+3 / 1E-3).
    if i < b.len() && (b[i] | 0x20) == b'e' {
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        let mut exp_digits = 0;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
            exp_digits += 1;
        }
        if exp_digits == 0 {
            return None;
        }
    }
    if i != b.len() {
        return None;
    }
    s.parse::<f64>().ok()
}

/// JS `String(x)` for values the driver can return.
pub(super) fn js_to_string(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "null".to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|e| match e {
                Value::Null => String::new(),
                Value::Array(inner) => inner
                    .iter()
                    .map(|e2| match e2 {
                        Value::Null => String::new(),
                        _ => js_to_string(Some(e2)),
                    })
                    .collect::<Vec<_>>()
                    .join(","),
                _ => js_to_string(Some(e)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_string(),
    }
}

/// JS `x || y` over driver values (falsy: false, 0, -0, NaN, "", null, undefined).
pub(super) fn js_or<'a>(v: Option<&'a Value>, fallback: &'a Value) -> &'a Value {
    match v {
        None | Some(Value::Null | Value::Bool(false)) => fallback,
        Some(Value::String(s)) if s.is_empty() => fallback,
        Some(Value::Number(n)) => {
            if n.as_f64().is_none_or(|f| f == 0.0 || f.is_nan()) {
                fallback
            } else {
                // INFALLIBLE: this arm only matches Some(Value::Number)
                v.expect("matched Some above")
            }
        }
        Some(x) => x,
    }
}

/// JS `Math.round` (half up toward +Infinity = floor(x + 0.5) per spec).
pub(super) fn js_math_round(x: f64) -> f64 {
    if x.is_nan() {
        return f64::NAN;
    }
    (x + 0.5).floor()
}

/// Node's `String(a) < String(b)` boolean comparator. JS `<` on strings
/// compares UTF-16 code units — Rust's [u16] sequence comparison is the same
/// order.
pub(super) fn js_str_lt(a: &str, b: &str) -> bool {
    a.encode_utf16().cmp(b.encode_utf16()) == Ordering::Less
}
