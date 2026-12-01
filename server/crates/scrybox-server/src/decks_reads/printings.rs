//! applyOwnedPrintings (utils/deckDisplayPrintings.js) and the pinned root
//! collator used for Node's `String.prototype.localeCompare` twins.

use std::collections::HashMap;

use icu_collator::options::CollatorOptions;
use icu_collator::Collator;
use icu_collator::CollatorBorrowed;
use icu_collator::CollatorPreferences;
use rusqlite::types::Value as SqlValue;
use rusqlite::Connection;
use serde_json::{Map, Value};

use super::js::{js_number, js_to_string};
use super::rows::{rows_map, sql_card_key};

const PRINTING_FIELDS: [&str; 13] = [
    "id",
    "printed_name",
    "rarity",
    "set_id",
    "set_name",
    "number",
    "image_url",
    "price_trend",
    "price_normal",
    "price_holofoil",
    "price_etched",
    "price_currency",
    "price_estimated",
];

pub(crate) fn root_collator() -> CollatorBorrowed<'static> {
    // INFALLIBLE: "und" is a constant, always-valid bare subtag.
    let und =
        icu_locale::Locale::try_from_str("und").expect("the bare \"und\" subtag always parses");
    // INFALLIBLE: the root locale's collator preferences need no runtime data.
    let preferences = CollatorPreferences::from_locale_strict(&und)
        .expect("the root locale's collator preferences are compiled in");
    // INFALLIBLE: the root collator's data is compiled in, so try_new cannot fail.
    Collator::try_new(preferences, CollatorOptions::default())
        .expect("root collator data is compiled in")
}

/// Node's candidate ordering key: `(b.qty - a.qty) || localeCompare(card_id)`.
/// The sort's first element under that total order is the argmin, so a strict
/// "is c better than b" test picks the same winner.
#[expect(
    clippy::float_cmp,
    reason = "exact f64 equality mirrors Node's === zero test"
)]
fn preferred_candidate<'c>(
    coll: &CollatorBorrowed<'_>,
    best: &'c (Value, f64),
    other: &'c (Value, f64),
) -> &'c (Value, f64) {
    if other.1 > best.1
        || (other.1 == best.1
            && coll.compare(&js_to_string(Some(&other.0)), &js_to_string(Some(&best.0)))
                == std::cmp::Ordering::Less)
    {
        other
    } else {
        best
    }
}

fn choose_printings(
    rows: &[Map<String, Value>],
    owned: &[Map<String, Value>],
) -> HashMap<String, Value> {
    let mut by_key: HashMap<String, Vec<(Value, f64)>> = HashMap::new();
    for o in owned {
        if let Some(Value::String(k)) = o.get("card_key") {
            by_key.entry(k.clone()).or_default().push((
                o.get("card_id").cloned().unwrap_or(Value::Null),
                js_number(o.get("qty")),
            ));
        }
    }
    let coll = root_collator();
    let mut picks = HashMap::new();
    for row in rows {
        let Some(Value::String(key)) = row.get("card_key") else {
            continue;
        };
        let Some(candidates) = by_key.get(key) else {
            continue;
        };
        if candidates.is_empty() {
            continue;
        }
        if candidates.iter().any(|(id, _)| Some(id) == row.get("id")) {
            continue;
        }
        // [...candidates].sort((a,b)=>(b.qty-a.qty)||String(a.card_id).localeCompare(String(b.card_id)))[0]
        // — stable full sort's first element == argmin under that total order.
        let mut best: Option<&(Value, f64)> = None;
        for c in candidates {
            // Exact qty equality mirrors Node's (b.qty - a.qty) zero test:
            // NaN quantities must never compare equal.
            best = Some(match best {
                None => c,
                Some(b) => preferred_candidate(&coll, b, c),
            });
        }
        if let Some((id, _)) = best {
            picks.insert(key.clone(), id.clone());
        }
    }
    picks
}

pub(super) fn apply_owned_printings(
    conn: &Connection,
    user_id: i64,
    rows: Vec<Map<String, Value>>,
) -> Result<Vec<Map<String, Value>>, rusqlite::Error> {
    let mut keys: Vec<String> = Vec::new();
    for r in &rows {
        if let Some(Value::String(k)) = r.get("card_key") {
            if !k.is_empty() && !keys.contains(k) {
                keys.push(k.clone());
            }
        }
    }
    if keys.is_empty() {
        return Ok(rows);
    }
    let owned = fetch_owned_candidates(conn, user_id, &keys)?;
    let picks = choose_printings(&rows, &owned);
    if picks.is_empty() {
        return Ok(rows);
    }

    let printings = fetch_printing_rows(conn, &picks)?;
    let mut by_id: HashMap<String, Map<String, Value>> = HashMap::new();
    for p in printings {
        if let Some(id) = p.get("id").map(|v| js_to_string(Some(v))) {
            by_id.insert(id, p);
        }
    }
    Ok(rows
        .into_iter()
        .map(|row| merge_printing(row, &picks, &by_id))
        .collect())
}

/// getCheapestDisplayPrintings' owned-candidate query: every collection copy
/// of a requested card key with its total quantity.
fn fetch_owned_candidates(
    conn: &Connection,
    user_id: i64,
    keys: &[String],
) -> Result<Vec<Map<String, Value>>, rusqlite::Error> {
    let marks = vec!["?"; keys.len()].join(",");
    let owned_sql = format!(
        "
    SELECT {} AS card_key, c.card_id, SUM(c.quantity) AS qty
    FROM card_cache cc
    CROSS JOIN collection c
    WHERE c.card_id = cc.id AND c.user_id = ? AND c.quantity > 0
      AND {} IN ({marks})
    GROUP BY c.card_id
  ",
        sql_card_key("cc"),
        sql_card_key("cc")
    );
    let mut params: Vec<SqlValue> = vec![SqlValue::Integer(user_id)];
    params.extend(keys.iter().map(|k| SqlValue::Text(k.clone())));
    rows_map(conn, &owned_sql, &params)
}

/// The deckDisplayPrintings field rows for the picked card ids.
fn fetch_printing_rows(
    conn: &Connection,
    picks: &HashMap<String, Value>,
) -> Result<Vec<Map<String, Value>>, rusqlite::Error> {
    let mut ids: Vec<String> = Vec::new();
    for id in picks.values() {
        let s = js_to_string(Some(id));
        if !ids.contains(&s) {
            ids.push(s);
        }
    }
    let marks = vec!["?"; ids.len()].join(",");
    let printings_sql = format!(
        "SELECT {} FROM card_cache WHERE id IN ({marks})",
        PRINTING_FIELDS.join(", ")
    );
    let params: Vec<SqlValue> = ids.iter().map(|i| SqlValue::Text(i.clone())).collect();
    rows_map(conn, &printings_sql, &params)
}

/// Overlay the picked printing's fields onto the deck-list row, keeping the
/// deck row's id under `deck_list_card_id` (first-position insert order of
/// the Node spread).
fn merge_printing(
    row: Map<String, Value>,
    picks: &HashMap<String, Value>,
    by_id: &HashMap<String, Map<String, Value>>,
) -> Map<String, Value> {
    let key = match row.get("card_key") {
        Some(Value::String(k)) => k.clone(),
        _ => return row,
    };
    let Some(pick) = picks.get(&key) else {
        return row;
    };
    let Some(printing) = by_id.get(&js_to_string(Some(pick))) else {
        return row;
    };
    let mut merged = row.clone();
    for f in PRINTING_FIELDS {
        if let Some(v) = printing.get(f) {
            merged.insert(f.into(), v.clone());
        }
    }
    merged.insert(
        "deck_list_card_id".into(),
        row.get("id").cloned().unwrap_or(Value::Null),
    );
    merged
}
