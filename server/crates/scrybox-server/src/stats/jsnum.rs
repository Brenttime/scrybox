//! JS numeric semantics (byte-parity traps reproducing the V8/Node steps
//! the stats body depends on).

use serde_json::Value;

use crate::collection::json_num;

/// `Number.prototype.toFixed(n)` for the finite doubles this route produces.
///
/// V8 rounds the EXACT binary value at the cut digit and breaks ties away
/// from zero ((0.125).toFixed(2) === "0.13", (2.675).toFixed(2) === "2.67"
/// because 2.675 is really 2.67499…). Rust's `format!("{:.2}")` rounds
/// half-to-even on ties, so it is only used at an expanded precision to get
/// the exact decimal digits; the rounding is done on the digit string.
/// A `>= '5'` cut is correct for both the strict-greater case and the tie
/// case, and an exact decimal expansion can never be ambiguous at this depth
/// (binary fractions terminate, so a '5' followed by all-zeros IS the tie).
/// `x >= 2^53` would need V8's `ToString` fallback; unreachable for prices.
fn js_to_fixed(x: f64, n: usize) -> String {
    if x == 0.0 {
        // Includes -0: (-0).toFixed(2) === "0.00" (no sign).
        return if n == 0 {
            "0".into()
        } else {
            format!("0.{}", "0".repeat(n))
        };
    }
    if !x.is_finite() {
        return if x.is_nan() {
            "NaN".into()
        } else if x > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        };
    }
    let neg = x < 0.0; // false for -0 (handled above)
    let expanded = format!("{:.80}", x.abs()); // correctly rounded, 80 fractional digits
    let (int_part, frac_part) = expanded.split_once('.').unwrap_or((&expanded, ""));
    let mut int_digits: Vec<u8> = int_part.bytes().collect();
    let mut frac_digits: Vec<u8> = frac_part.bytes().collect();
    // Cut at the (n+1)-th fractional digit; ties go away from zero → up.
    if frac_digits.get(n).copied().unwrap_or(b'0') >= b'5' {
        bump_fraction(&mut frac_digits, &mut int_digits, n);
    }
    frac_digits.truncate(n);
    // INFALLIBLE: int_digits only ever holds ASCII digit bytes — it is
    // built from the `{:.80}` rendering and the bump helpers below, which
    // write only b'0'..=b'9'.
    let int_str = String::from_utf8(int_digits).expect("ascii digits");
    // INFALLIBLE: same as int_str — frac_digits starts from the `{:.80}`
    // rendering and is only touched by bump_fraction's digit writes.
    let frac_str = String::from_utf8(frac_digits).expect("ascii digits");
    let mut out = String::with_capacity(1 + int_str.len() + n + 1);
    if neg {
        out.push('-');
    }
    out.push_str(&int_str);
    if n > 0 {
        out.push('.');
        out.push_str(&frac_str);
    }
    out
}

/// Add 1 to the fraction at position `n - 1` (the half-away-from-zero step
/// of `toFixed`), propagating a run of 9s down and into the integer part.
fn bump_fraction(frac_digits: &mut [u8], int_digits: &mut Vec<u8>, n: usize) {
    let mut cut = n as isize - 1;
    while cut >= 0 && frac_digits[cut as usize] == b'9' {
        frac_digits[cut as usize] = b'0';
        cut -= 1;
    }
    if cut >= 0 {
        frac_digits[cut as usize] += 1;
    } else {
        bump_integer(int_digits);
    }
}

/// Add 1 to the integer digits, propagating a run of 9s and growing a
/// leading `1` when the whole integer part was 9s.
fn bump_integer(int_digits: &mut Vec<u8>) {
    let mut carry_idx = int_digits.len() as isize - 1;
    while carry_idx >= 0 && int_digits[carry_idx as usize] == b'9' {
        int_digits[carry_idx as usize] = b'0';
        carry_idx -= 1;
    }
    if carry_idx < 0 {
        int_digits.insert(0, b'1');
    } else {
        int_digits[carry_idx as usize] += 1;
    }
}

/// `parseFloat(x.toFixed(n))`: round through the toFixed string, then parse
/// it back to the nearest double (Rust's `from_str` is correctly rounded, same
/// as V8's parseFloat). -0 (e.g. from "-0.00") becomes plain 0 in JSON via
/// `json_num`, matching JSON.stringify(-0) === "0".
pub(crate) fn js_fixed_parsed(x: f64, n: usize) -> Value {
    json_num(js_parse_float(&js_to_fixed(x, n)))
}

/// `parseFloat(s)` for strings we produced ourselves.
fn js_parse_float(s: &str) -> f64 {
    s.parse::<f64>().unwrap_or(f64::NAN)
}

/// `Math.round(x)`: half toward +Infinity. Implemented as floor + (frac >=
/// 0.5) — NOT `floor(x + 0.5)`, which mis-rounds 0.49999999999999994.
pub(crate) fn js_math_round(x: f64) -> f64 {
    if x.is_nan() || x == 0.0 || x.is_infinite() {
        return x;
    }
    let f = x.floor();
    if x - f >= 0.5 {
        f + 1.0
    } else {
        f
    }
}

/// `Math.min(a, 100)` — Rust's `f64::min` swallows NaN, JS's Math.min does not.
pub(super) fn js_math_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || a < b {
        a
    } else {
        b
    }
}

/// Shortest round-trip rendering of an f64 the way JSON.stringify does it.
/// Only used for the rare non-integer revision counter; prices serialize via
/// the `serde_json`/ryu path which matches ECMAScript `Number::toString` for the
/// magnitudes this route produces (search.rs relies on the same property).
pub(super) fn js_number_string(f: f64) -> String {
    if f == 0.0 {
        return "0".into();
    }
    if f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15 {
        return (f as i64).to_string();
    }
    let s = serde_json::to_string(&Value::from(f)).unwrap_or_else(|_| "0".into());
    s.trim_matches('"').to_string()
}

/// Raw driver number as JS sees it: node-sqlite3 hands back JS numbers for
/// INTEGER/REAL and null for NULL. `as_f64` mirrors the Number coercion the
/// handler's arithmetic performs; Null becomes None (comparisons then behave
/// like JS's `null > 0` === false, and the toFixed paths would throw — which
/// the handler maps to the same 500 Node's catch produces).
pub(super) fn js_num_opt(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

/// `Number(x)` in the arithmetic paths that JS does not throw on (division,
/// subtraction, `|| 0` guards): null/undefined-like → 0, bool → 0/1, numeric
/// string → parsed, anything else → NaN (which JSON.stringify renders null,
/// matching NaN propagation through toFixed/round).
pub(crate) fn js_to_num(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::Null => 0.0,
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                0.0
            } else {
                t.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
        _ => f64::NAN,
    }
}

/// `JSON.parse(x || '[]')` plus a normalization pass: SQLite's json_*
/// functions print integer-valued REALs as `12.0` while Node's
/// JSON.parse → `res.json` cycle would emit `12`. `serde_json` keeps the 12.0
/// form, so integral floats are normalized to integers to reproduce Node's
/// re-serialized bytes (types/rarities are SUMs — integers — but `color_values`
/// runs through `ROUND()` and `sets.value` is a SUM of REALs).
pub(super) fn js_parse_json_array(v: &Value, name: &str) -> Result<Value, String> {
    let text = match v {
        Value::Null => "[]".to_string(),
        Value::String(s) if s.is_empty() => "[]".to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(), // JS `|| '[]'` only fires on falsy; a number would hit JSON.parse(number) → that number. SQL gives text/null only.
    };
    let mut parsed: Value = serde_json::from_str(&text).map_err(|e| format!("{name} json: {e}"))?;
    normalize_integral_floats(&mut parsed);
    if !parsed.is_array() {
        return Err(format!("{name} is not an array"));
    }
    Ok(parsed)
}

fn normalize_integral_floats(v: &mut Value) {
    match v {
        Value::Array(items) => items.iter_mut().for_each(normalize_integral_floats),
        Value::Object(map) => map.values_mut().for_each(normalize_integral_floats),
        Value::Number(n) => {
            if let Some(f) = n.as_f64() {
                if f.fract() == 0.0 && f.is_finite() && f.abs() < 9.007_199_254_740_992e15 {
                    *v = Value::from(f as i64);
                }
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Unit tests for the JS-numeric core. Every expected value below was
// GENERATED with `~/.hermes/node/bin/node -e` (V8), never computed by hand:
//
//   (0.125).toFixed(2)   === "0.13"   (exact tie → away from zero)
//   (-0.125).toFixed(2)  === "-0.13"
//   (0.375).toFixed(2)   === "0.38"
//   (1.005).toFixed(2)   === "1.00"   (binary 1.00499…, not a tie)
//   (2.675).toFixed(2)   === "2.67"   (binary 2.67499…)
//   (8.005).toFixed(2)   === "8.01"   (binary 8.00500…044)
//   (-2.675).toFixed(2)  === "-2.67"
//   (-1.005).toFixed(2)  === "-1.00"
//   (0.145).toFixed(2)   === "0.14"   (binary 0.14499…)
//   (9.495).toFixed(2)   === "9.49"
//   (0.005).toFixed(2)   === "0.01"
//   (0.015).toFixed(2)   === "0.01"
//   (0.025).toFixed(2)   === "0.03"
//   (21.0).toFixed(2)    === "21.00"  parseFloat → JSON "21"
//   (-0.001).toFixed(2)  === "-0.00"  parseFloat → -0 → JSON "0"
//   (-0.0).toFixed(2)    === "0.00"
//   (123.456).toFixed(2) === "123.46" (-123.456 → "-123.46")
//   (28074.695).toFixed(2) === "28074.69"
//   (0.25).toFixed(1)    === "0.3"    (exact tie → away)
//   (0.35).toFixed(1)    === "0.3"    (binary 0.3499…)
//   (0.45).toFixed(1)    === "0.5"
//   (1.15).toFixed(1)    === "1.1"
//   (99.75).toFixed(1)   === "99.8"
//   (0.05).toFixed(1)    === "0.1"    (-0.05 → "-0.1")
//   (18.35).toFixed(1)   === "18.4"
//   (99.85).toFixed(1)   === "99.8"
//   (-0.04).toFixed(1)   === "-0.0"   parseFloat → -0 → JSON "0"
//   (0.5).toFixed(0)     === "1"      (-0.5 → "-1")
//   (2.5).toFixed(0)     === "3"      (-2.5 → "-3")
//   (3.5).toFixed(0)     === "4"; (1.5).toFixed(0) === "2"; (-1.5) → "-2"
//   Math.round(0.5) === 1; Math.round(-0.5) === -0 (JSON "0");
//   Math.round(2.5) === 3; Math.round(-2.5) === -2;
//   Math.round(0.49999999999999994) === 0 (floor(x+0.5) would give 1);
//   (1/3)*100 → 33; (2/3)*100 → 67; 12.5 → 13; -12.5 → -12;
//   (1/8)*100 → 13; 99.5 → 100; 98.5 → 99; Math.round(-0.4) === -0.
//   JSON.stringify(-0) === "0"; JSON.stringify(21.0) === "21".
// ---------------------------------------------------------------------------

#[cfg(test)]
mod js_number_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn to_fixed_matches_v8_vectors() {
        let cases: &[(f64, usize, &str)] = &[
            (0.125, 2, "0.13"),
            (-0.125, 2, "-0.13"),
            (0.375, 2, "0.38"),
            (1.005, 2, "1.00"),
            (2.675, 2, "2.67"),
            (8.005, 2, "8.01"),
            (-2.675, 2, "-2.67"),
            (-1.005, 2, "-1.00"),
            (0.145, 2, "0.14"),
            (9.495, 2, "9.49"),
            (0.005, 2, "0.01"),
            (0.015, 2, "0.01"),
            (0.025, 2, "0.03"),
            (21.0, 2, "21.00"),
            (-0.001, 2, "-0.00"),
            (-0.0, 2, "0.00"),
            (0.0, 2, "0.00"),
            (123.456, 2, "123.46"),
            (-123.456, 2, "-123.46"),
            (28074.695, 2, "28074.69"),
            (1.000_000_000_000_000_2, 2, "1.00"),
            (-0.145, 2, "-0.14"),
            (0.25, 1, "0.3"),
            (0.35, 1, "0.3"),
            (0.45, 1, "0.5"),
            (1.15, 1, "1.1"),
            (99.75, 1, "99.8"),
            (0.05, 1, "0.1"),
            (-0.05, 1, "-0.1"),
            (18.35, 1, "18.4"),
            (99.85, 1, "99.8"),
            (-0.04, 1, "-0.0"),
            (0.5, 0, "1"),
            (-0.5, 0, "-1"),
            (2.5, 0, "3"),
            (-2.5, 0, "-3"),
            (3.5, 0, "4"),
            (1.5, 0, "2"),
            (-1.5, 0, "-2"),
        ];
        for (x, n, want) in cases {
            assert_eq!(&js_to_fixed(*x, *n), want, "({x}).toFixed({n})");
        }
    }

    #[test]
    fn to_fixed_carry_cases() {
        assert_eq!(js_to_fixed(99.999, 2), "100.00");
        assert_eq!(js_to_fixed(0.999, 2), "1.00");
        assert_eq!(js_to_fixed(-9.9999, 2), "-10.00");
        assert_eq!(js_to_fixed(9.5, 0), "10");
        assert_eq!(js_to_fixed(-0.4, 0), "-0"); // sign kept, magnitude rounds to 0
    }

    #[test]
    fn fixed_parsed_values() {
        // parseFloat(x.toFixed(n)) end-to-end, then JSON via json_num.
        let v = |x: f64, n: usize| serde_json::to_string(&js_fixed_parsed(x, n)).unwrap();
        assert_eq!(v(1.005, 2), "1"); // "1.00" → 1 → integer → "1" (JS: JSON.stringify(parseFloat("1.00")) === "1")
        assert_eq!(v(-1.005, 2), "-1");
        assert_eq!(v(-0.001, 2), "0"); // "-0.00" → -0 → "0" (JSON.stringify(-0))
        assert_eq!(v(21.0, 2), "21");
        assert_eq!(v(2.675, 2), "2.67");
        assert_eq!(v(0.125, 2), "0.13");
        assert_eq!(v(28074.695, 2), "28074.69");
        assert_eq!(v(99.85, 1), "99.8");
    }

    #[test]
    fn math_round_half_toward_infinity() {
        assert_eq!(js_math_round(0.5), 1.0);
        assert_eq!(js_math_round(-0.5), 0.0);
        assert_eq!(js_math_round(2.5), 3.0);
        assert_eq!(js_math_round(-2.5), -2.0);
        assert_eq!(js_math_round(0.499_999_999_999_999_94), 0.0);
        assert_eq!(js_math_round(1.0 / 3.0 * 100.0), 33.0);
        assert_eq!(js_math_round(2.0 / 3.0 * 100.0), 67.0);
        assert_eq!(js_math_round(12.5), 13.0);
        assert_eq!(js_math_round(-12.5), -12.0);
        assert_eq!(js_math_round(1.0 / 8.0 * 100.0), 13.0);
        assert_eq!(js_math_round(99.5), 100.0);
        assert_eq!(js_math_round(98.5), 99.0);
        assert_eq!(js_math_round(-0.4), 0.0);
    }

    #[test]
    fn math_min_propagates_nan_like_js() {
        assert!(js_math_min(f64::NAN, 100.0).is_nan());
        assert_eq!(js_math_min(150.0, 100.0), 100.0);
        assert_eq!(js_math_min(1.0, 100.0), 1.0);
    }

    #[test]
    fn integral_floats_serialize_without_fraction() {
        // The Node byte contract: JSON.stringify(21.0) === "21", and
        // non-integral values keep shortest round-trip digits.
        assert_eq!(serde_json::to_string(&json_num(21.0)).unwrap(), "21");
        assert_eq!(serde_json::to_string(&json_num(4.01)).unwrap(), "4.01");
        assert_eq!(serde_json::to_string(&json_num(-0.0)).unwrap(), "0");
        assert_eq!(serde_json::to_string(&json_num(0.0)).unwrap(), "0");
        assert_eq!(serde_json::to_string(&json_num(12.34)).unwrap(), "12.34");
        assert_eq!(serde_json::to_string(&json_num(36.13)).unwrap(), "36.13");
        // NaN → null, like JSON.stringify(NaN).
        assert_eq!(serde_json::to_string(&json_num(f64::NAN)).unwrap(), "null");
    }

    #[test]
    fn normalized_json_parses_sqlite_float_integers() {
        // SQLite json emits 12.0 for integer REALs; Node's parse→stringify
        // cycle emits 12 — normalization reproduces Node's bytes.
        let v = js_parse_json_array(
            &Value::String(r#"[{"name":"X","value":12.0,"count":3.0}]"#.into()),
            "x",
        )
        .unwrap();
        assert_eq!(
            serde_json::to_string(&v).unwrap(),
            r#"[{"name":"X","value":12,"count":3}]"#
        );
        // null / empty-string → the `|| '[]'` fallback.
        let v = js_parse_json_array(&Value::Null, "x").unwrap();
        assert_eq!(serde_json::to_string(&v).unwrap(), "[]");
        let v = js_parse_json_array(&Value::String(String::new()), "x").unwrap();
        assert_eq!(serde_json::to_string(&v).unwrap(), "[]");
        // Non-numeric value 24.68 survives unchanged (shortest round-trip).
        let v = js_parse_json_array(&Value::String(r#"[{"value":24.68}]"#.into()), "x").unwrap();
        assert_eq!(serde_json::to_string(&v).unwrap(), r#"[{"value":24.68}]"#);
    }

    #[test]
    fn js_to_num_coercions() {
        assert_eq!(js_to_num(&Value::Null), 0.0);
        assert_eq!(js_to_num(&json!(3)), 3.0);
        assert_eq!(js_to_num(&json!(2.5)), 2.5);
        assert_eq!(js_to_num(&json!(true)), 1.0);
        assert_eq!(js_to_num(&json!("7.5")), 7.5);
        assert_eq!(js_to_num(&json!("")), 0.0);
        assert!(js_to_num(&json!("abc")).is_nan());
    }
}
