//! JS-coercion primitives of the cardscan port (truthiness, scryfall id
//! validation, `sanitize`, word-char test).

use serde_json::Value;

use crate::mfx_payload::js_to_string;

pub(super) fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_none_or(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true, // JS [] and {} are truthy
    }
}

pub(super) fn scry_id_ok(v: &Value) -> bool {
    // /^[0-9a-f]{8}-...{12}$/i against String(x). String(id||'') semantics:
    // falsy → '' fails the regex anyway.
    let s = js_to_string(v);
    let bytes = s.as_bytes();
    let groups = [8usize, 4, 4, 4, 12];
    let mut i = 0usize;
    for (gi, g) in groups.iter().enumerate() {
        if bytes.len() != 36 {
            return false;
        }
        let start = i;
        for b in &bytes[start..start + g] {
            if !b.is_ascii_hexdigit() {
                return false;
            }
        }
        i += g;
        if gi < 4 {
            if bytes.get(i) != Some(&b'-') {
                return false;
            }
            i += 1;
        }
    }
    i == 36
}

pub(super) fn sanitize(s: &str, pattern: &dyn Fn(char) -> bool, max: usize) -> String {
    // String(x||'').slice(0,max).replace(/[^\w...]/g,'') — slice BEFORE the
    // filter: the filter can only SHRINK the result, never cap at max.
    let cut: String = s.chars().take(max).collect();
    cut.chars().filter(|c| pattern(*c)).collect()
}

pub(super) fn is_word_or(c: char, extra: &[char]) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || extra.contains(&c)
}

