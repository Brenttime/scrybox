//! SQL value -> JSON coercion, mirroring Node's sqlite3 driver +
//! `JSON.stringify` semantics exactly (NaN vs 0 is observable).

use rusqlite::types::ValueRef;
use rusqlite::Row;
use serde_json::{Map, Number, Value};

pub(crate) fn sqlite_value(row: &Row<'_>, idx: usize) -> rusqlite::Result<Value> {
    Ok(match row.get_ref(idx)? {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::from(i),
        ValueRef::Real(f) => json_num(f),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        // No selected column is a BLOB; render Buffer JSON the way Node's
        // sqlite3 driver + JSON.stringify would, rather than silently 500.
        ValueRef::Blob(b) => Value::Object(Map::from_iter([
            ("type".to_string(), Value::String("Buffer".into())),
            (
                "data".to_string(),
                Value::Array(b.iter().map(|&x| Value::from(u64::from(x))).collect()),
            ),
        ])),
    })
}

/// `JSON.stringify` formatting for doubles: integral values print without a
/// fraction ("-0" prints as "0", NaN/Infinity as null — like Node).
pub(crate) fn json_num(f: f64) -> Value {
    if f.is_nan() || f.is_infinite() {
        return Value::Null;
    }
    if f == 0.0 {
        return Value::from(0);
    }
    if f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15 {
        return Value::from(f as i64);
    }
    Number::from_f64(f).map_or(Value::Null, Value::Number)
}

/// JS truthiness for the raw SQLite values this route touches.
pub(crate) fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0 && !f.is_nan()
            } else {
                true
            }
        }
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// JS `Number(x) > 0` style comparison used by `resolveCardPrice`.
pub(crate) fn gt_zero(v: &Value) -> bool {
    match v {
        Value::Number(n) => n.as_f64().is_some_and(|f| f > 0.0 && !f.is_nan()),
        Value::String(s) => !s.trim().is_empty() && s.trim().parse::<f64>().is_ok_and(|f| f > 0.0),
        _ => false,
    }
}

/// `resolveCardPrice(row)` from `utils/priceHelpers.js`, over raw row values.
pub(crate) fn resolve_card_price(
    is_proxy: &Value,
    printing: &Value,
    pt: &Value,
    pn: &Value,
    ph: &Value,
) -> Value {
    if truthy(is_proxy) {
        return Value::from(0);
    }
    if printing.as_str() == Some("Holofoil") && !ph.is_null() && gt_zero(ph) {
        return ph.clone();
    }
    if printing.as_str() == Some("Normal") && !pn.is_null() && gt_zero(pn) {
        return pn.clone();
    }
    if truthy(pt) {
        pt.clone()
    } else {
        Value::from(0)
    }
}

/// `JSON.parse(row.col || '[]')` from `parseCardRow`.
pub(crate) fn parse_array_col(v: &Value) -> Result<Value, String> {
    if v.is_null() {
        return Ok(Value::Array(Vec::new()));
    }
    let text = match v {
        Value::String(s) if s.is_empty() => return Ok(Value::Array(Vec::new())),
        Value::String(s) => s.clone(),
        other => other.to_string(), // JSON.parse coerces non-strings via String()
    };
    serde_json::from_str(&text).map_err(|e| format!("bad array column: {e}"))
}
