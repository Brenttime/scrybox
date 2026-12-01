//! Row shaping (parseCardRow-lite: raw driver values, column order
//! preserved — the JSON field names must match the Node handler exactly).

use rusqlite::types::Value as SqlValue;
use rusqlite::Connection;
use rusqlite::Row;
use serde_json::Map;
use serde_json::Value;

use crate::collection::resolve_card_price;
use crate::collection::sqlite_value;
use crate::collection::truthy;

pub(crate) fn row_to_object(row: &Row<'_>) -> rusqlite::Result<Map<String, Value>> {
    let ncols = row.as_ref().column_count();
    let mut obj = Map::with_capacity(ncols);
    for i in 0..ncols {
        let name = row.as_ref().column_name(i).unwrap_or("").to_owned();
        obj.insert(name, sqlite_value(row, i)?);
    }
    Ok(obj)
}

/// applyProxyRarity from utils/priceHelpers.js. Every column the handler
/// selects exists, so the `row.is_proxy === undefined` early-return never
/// fires here (kept for the row-missing parity). Spread semantics: existing
/// keys keep their SELECT position; `base_rarity` is brand-new for these
/// queries and appends at the end (insertion-ordered Map).
pub(crate) fn apply_proxy_rarity(mut row: Map<String, Value>) -> Map<String, Value> {
    let Some(_is_proxy_raw) = row.get("is_proxy").cloned() else {
        return row;
    };
    let base = match row.get("base_rarity") {
        Some(v) => v.clone(),
        None => row.get("rarity").cloned().unwrap_or(Value::Null),
    };
    let is_proxy = truthy(row.get("is_proxy").unwrap_or(&Value::Null));
    row.insert("is_proxy".into(), Value::from(i64::from(is_proxy)));
    row.insert("base_rarity".into(), base.clone());
    row.insert(
        "rarity".into(),
        if is_proxy {
            Value::String("Proxy".into())
        } else {
            base
        },
    );
    row
}

/// `{ ...applyProxyRarity(row), price_trend: resolveCardPrice(row) }` — the
/// two-step the handler applies to topValuable and recentAdditions rows.
/// resolveCardPrice reads the RAW row (pre-applyProxyRarity); `price_trend`
/// already exists as a selected column, so the literal overwrite keeps its
/// position.
pub(super) fn shape_price_row(row: Map<String, Value>) -> Map<String, Value> {
    let price = resolve_card_price(
        row.get("is_proxy").unwrap_or(&Value::Null),
        row.get("printing").unwrap_or(&Value::Null),
        row.get("price_trend").unwrap_or(&Value::Null),
        row.get("price_normal").unwrap_or(&Value::Null),
        row.get("price_holofoil").unwrap_or(&Value::Null),
    );
    let mut out = apply_proxy_rarity(row);
    out.insert("price_trend".into(), price);
    out
}

pub(super) fn all_rows(
    conn: &Connection,
    sql: &str,
    params: &[SqlValue],
) -> Result<Vec<Map<String, Value>>, String> {
    let t = std::time::Instant::now();
    let mut stmt = conn.prepare_cached(sql).map_err(|e| e.to_string())?;
    let mut rows = stmt
        .query(rusqlite::params_from_iter(params.iter()))
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        out.push(row_to_object(row).map_err(|e| e.to_string())?);
    }
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    // Slow-query breadcrumb for build-cost forensics (stats rebuild audit,
    // iter 12). Thresholded so hot cache-miss paths can't turn this into a
    // log storm.
    if ms >= 5.0 {
        tracing::info!(
            elapsed_ms = ms,
            rows = out.len(),
            sql = &sql[..sql.len().min(60)],
            "slow all_rows"
        );
    }
    Ok(out)
}
