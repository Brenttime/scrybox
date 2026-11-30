//! DB row plumbing — node-sqlite3 row objects (duplicate column names keep the
//! first position, last value — `serde_json`'s `preserve_order` Map insert has the
//! same semantics) — plus the `parseCardRow` twin from utils/priceHelpers.js.

use rusqlite::types::Value as SqlValue;
use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::collection::sqlite_value;
use crate::stats::apply_proxy_rarity;

pub(crate) fn sql_card_key(alias: &str) -> String {
    format!("LOWER(TRIM(COALESCE({alias}.name, '')))")
}

pub(crate) fn chunked<T>(values: &[T], size: usize) -> Vec<&[T]> {
    values.chunks(size).collect()
}

pub(crate) fn rows_map(
    conn: &Connection,
    sql: &str,
    params: &[SqlValue],
) -> Result<Vec<Map<String, Value>>, rusqlite::Error> {
    let mut stmt = conn.prepare_cached(sql)?;
    let cols: Vec<String> = stmt
        .column_names()
        .into_iter()
        .map(str::to_string)
        .collect();
    let mut rows = stmt.query(rusqlite::params_from_iter(params.iter()))?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let mut m = Map::with_capacity(cols.len());
        for (i, c) in cols.iter().enumerate() {
            m.insert(c.clone(), sqlite_value(r, i)?);
        }
        out.push(m);
    }
    Ok(out)
}

pub(crate) fn one_row(
    conn: &Connection,
    sql: &str,
    params: &[SqlValue],
) -> Result<Option<Map<String, Value>>, rusqlite::Error> {
    Ok(rows_map(conn, sql, params)?.into_iter().next())
}

/// JSON.parse(row.col || '[]') — ANY JSON value (Node only throws later on
/// `.forEach` of a non-array, which these routes never call). Err = JSON.parse
/// threw -> the route's catch answered 500. (Same twin as shared.rs; noted
/// deviation: JSON.parse's Infinity/NaN literals, unreachable for cached rows.)
pub(super) fn parse_array_col(v: Option<&Value>) -> Result<Value, serde_json::Error> {
    match v {
        None | Some(Value::Null) => Ok(Value::Array(Vec::new())),
        Some(Value::String(s)) if s.is_empty() => Ok(Value::Array(Vec::new())),
        Some(Value::String(s)) => serde_json::from_str(s),
        Some(other) => Ok(other.clone()),
    }
}

pub(crate) fn parse_card_row(
    row: &Map<String, Value>,
) -> Result<Map<String, Value>, serde_json::Error> {
    let mut out = apply_proxy_rarity(row.clone());
    out.insert("subtypes".into(), parse_array_col(row.get("subtypes"))?);
    out.insert("types".into(), parse_array_col(row.get("types"))?);
    out.insert(
        "color_identity".into(),
        parse_array_col(row.get("color_identity"))?,
    );
    Ok(out)
}
