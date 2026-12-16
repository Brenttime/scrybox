//! Parameter binding and row helpers shared by the Moxfield sync engine.
//!
//! node-sqlite3 binds JS values; we bind serde Values with the same coercion
//! (undefined/Null → NULL, objects → NULL, bools → 0/1).

use rusqlite::types::{ToSqlOutput, Value as SqlValue};
use rusqlite::{Connection, ToSql};
use serde_json::{Map, Value};

use crate::db::PooledConn;
use crate::mfx_payload::{js_to_string, js_truthy};
use crate::AppState;

use super::error::SyncError;

/// A JSON object row, column order following the SELECT list.
pub(super) type Row = Map<String, Value>;

#[derive(Clone)]
pub(super) enum P {
    Val(Value),
    Int(i64),
    OptInt(Option<i64>),
}

impl From<i64> for P {
    fn from(v: i64) -> Self {
        P::Int(v)
    }
}

impl From<Option<i64>> for P {
    fn from(v: Option<i64>) -> Self {
        P::OptInt(v)
    }
}

impl From<&str> for P {
    fn from(v: &str) -> Self {
        P::Val(Value::String(v.to_string()))
    }
}

impl From<String> for P {
    fn from(v: String) -> Self {
        P::Val(Value::String(v))
    }
}

impl From<Value> for P {
    fn from(v: Value) -> Self {
        P::Val(v)
    }
}

impl From<&Value> for P {
    fn from(v: &Value) -> Self {
        P::Val(v.clone())
    }
}

impl From<Option<&Value>> for P {
    fn from(v: Option<&Value>) -> Self {
        P::Val(v.cloned().unwrap_or(Value::Null))
    }
}

impl ToSql for P {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        let owned = match self {
            P::Int(i) | P::OptInt(Some(i)) => SqlValue::Integer(*i),
            P::Val(Value::Bool(b)) => SqlValue::Integer(i64::from(*b)),
            P::Val(Value::Number(n)) => match n.as_i64() {
                Some(i) => SqlValue::Integer(i),
                None => SqlValue::Real(n.as_f64().unwrap_or(0.0)),
            },
            P::Val(Value::String(s)) => SqlValue::Text(s.clone()),
            // NULL, a missing int, and every shape node-sqlite3 cannot bind
            // (arrays, objects) all bind as NULL.
            _ => SqlValue::Null,
        };
        Ok(ToSqlOutput::Owned(owned))
    }
}

pub(super) fn params_of(list: Vec<P>) -> Vec<P> {
    list
}

fn q_params(list: &[P]) -> Vec<&dyn ToSql> {
    list.iter()
        .map(|p| {
            let bound: &dyn ToSql = p;
            bound
        })
        .collect()
}

/// A pooled connection, or the engine's "no db" / pool error.
pub(super) fn db(st: &AppState) -> Result<PooledConn<'_>, SyncError> {
    st.db
        .as_ref()
        .ok_or_else(|| SyncError::plain("no db"))?
        .get()
        .map_err(|e| SyncError::plain(e.to_string()))
}

pub(super) fn row_val<'a>(row: &'a Row, key: &str) -> Option<&'a Value> {
    row.get(key).filter(|v| !v.is_null())
}

/// `row[key]`, or JSON null when the column is missing or NULL.
pub(super) fn row_val_or_null(row: &Row, key: &str) -> Value {
    row_val(row, key).cloned().unwrap_or(Value::Null)
}

pub(super) fn row_str(row: &Row, key: &str) -> Option<String> {
    match row.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(js_to_string(other)),
    }
}

pub(super) fn row_i64(row: &Row, key: &str) -> Option<i64> {
    match row.get(key) {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.parse().ok(),
        Some(Value::Bool(b)) => Some(i64::from(*b)),
        _ => None,
    }
}

fn sql_to_json(v: SqlValue) -> Value {
    match v {
        SqlValue::Integer(i) => Value::from(i),
        SqlValue::Real(f) => serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number),
        SqlValue::Text(t) => Value::String(t),
        SqlValue::Null | SqlValue::Blob(_) => Value::Null,
    }
}

/// `SELECT ...` as ordered maps (column order follows the SELECT list,
/// matching what `res.json` serialises).
pub(super) fn query_rows(conn: &Connection, sql: &str, args: &[P]) -> Result<Vec<Row>, String> {
    let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
    let cols: Vec<String> = stmt
        .column_names()
        .iter()
        .map(ToString::to_string)
        .collect();
    let rows = stmt
        .query_map(rusqlite::params_from_iter(q_params(args)), |r| {
            let mut m = Map::new();
            for (i, name) in cols.iter().enumerate() {
                let v: SqlValue = r.get(i)?;
                m.insert(name.clone(), sql_to_json(v));
            }
            Ok(m)
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

pub(super) fn query_one(conn: &Connection, sql: &str, args: &[P]) -> Result<Option<Row>, String> {
    Ok(query_rows(conn, sql, args)?.into_iter().next())
}

pub(super) fn exec(conn: &Connection, sql: &str, args: &[P]) -> Result<usize, String> {
    conn.execute(sql, rusqlite::params_from_iter(q_params(args)))
        .map_err(|e| e.to_string())
}

/// JS `a || b` over raw Values: returns `a` when truthy, else `b`.
pub(super) fn js_or<'a>(a: Option<&'a Value>, b: &'a Value) -> &'a Value {
    match a {
        Some(v) if js_truthy(Some(v)) => v,
        _ => b,
    }
}

/// `summary.X != null ? parseInt(summary.X, 10) : null` — NaN binds NULL,
/// exactly like node-sqlite3 binding a NaN.
pub(super) fn count_param(v: Option<&Value>) -> P {
    match v {
        None | Some(Value::Null) => P::OptInt(None),
        Some(v) => P::OptInt(crate::mfx_payload::js_parse_int(Some(v))),
    }
}

/// `String(v)` for a present, non-null value; empty otherwise.
pub(super) fn row_str_of(v: Option<&Value>) -> String {
    match v {
        Some(v) if !v.is_null() => js_to_string(v),
        _ => String::new(),
    }
}

/// An `Option<String>` as a JSON string or null.
pub(super) fn opt_string(v: Option<&String>) -> Value {
    v.map_or(Value::Null, |s| Value::String(s.clone()))
}

/// Build a JSON object from `(key, value)` pairs in insertion order.
pub(super) fn report<const N: usize>(fields: [(&str, Value); N]) -> Row {
    let mut m = Map::new();
    for (k, v) in fields {
        m.insert(k.to_string(), v);
    }
    m
}

/// Drop a local mirror deck and its card rows (main/side and maybeboard).
pub(super) fn delete_mirror(conn: &Connection, bind: &Value) -> Result<(), SyncError> {
    exec(
        conn,
        "DELETE FROM deck_cards WHERE deck_id = ?",
        &params_of(vec![bind.into()]),
    )
    .map_err(SyncError::plain)?;
    exec(
        conn,
        "DELETE FROM deck_maybe_cards WHERE deck_id = ?",
        &params_of(vec![bind.into()]),
    )
    .map_err(SyncError::plain)?;
    exec(
        conn,
        "DELETE FROM deck_sideboard_cards WHERE deck_id = ?",
        &params_of(vec![bind.into()]),
    )
    .map_err(SyncError::plain)?;
    exec(
        conn,
        "DELETE FROM decks WHERE id = ? AND source = 'moxfield'",
        &params_of(vec![bind.into()]),
    )
    .map_err(SyncError::plain)?;
    Ok(())
}

/// Record a per-deck sync error on its tracking row.
pub(super) fn set_deck_error(
    conn: &Connection,
    tracking_id: Option<i64>,
    message: &str,
) -> Result<(), SyncError> {
    exec(
        conn,
        "UPDATE moxfield_decks SET last_error = ? WHERE id = ?",
        &params_of(vec![
            Value::String(message.to_string()).into(),
            tracking_id.into(),
        ]),
    )
    .map_err(SyncError::plain)?;
    Ok(())
}
