//! getDeckRequirements / getCheapestPrintings / computeMinimumValues
//! (utils/deckPricing.js) plus getDeckCommanders (utils/deckCommander.js,
//! verbatim SQL) and getDeckOwnership (utils/deckOwnership.js, verbatim SQL).

use std::collections::HashMap;

use rusqlite::types::Value as SqlValue;
use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::collection::json_num;

use super::js::{js_number, js_str_lt, js_to_string};
use super::pricing::{empty_deck_minimum_value, round_cents};
use super::rows::{chunked, rows_map, sql_card_key};

fn get_deck_requirements(
    conn: &Connection,
    deck_ids: &[i64],
) -> Result<Vec<Map<String, Value>>, rusqlite::Error> {
    let mut requirements = Vec::new();
    for ids in chunked(deck_ids, 500) {
        let placeholders = vec!["?"; ids.len()].join(", ");
        let sql = format!(
            "
      SELECT
        dc.deck_id,
        COALESCE(NULLIF({}, ''), 'missing:' || dc.card_id) AS card_key,
        SUM(dc.quantity) AS quantity
      FROM deck_cards dc
      LEFT JOIN card_cache deck_cc ON deck_cc.id = dc.card_id
      WHERE dc.deck_id IN ({placeholders})
        AND dc.quantity > 0
      GROUP BY dc.deck_id, card_key
    ",
            sql_card_key("deck_cc")
        );
        let params: Vec<SqlValue> = ids.iter().map(|i| SqlValue::Integer(*i)).collect();
        requirements.extend(rows_map(conn, &sql, &params)?);
    }
    Ok(requirements)
}

pub(crate) struct CheapestPrinting {
    pub(crate) card_id: Value,
    price: f64,
}

pub(crate) fn get_cheapest_printings(
    conn: &Connection,
    card_keys: &[String],
) -> Result<HashMap<String, CheapestPrinting>, rusqlite::Error> {
    let mut best: HashMap<String, CheapestPrinting> = HashMap::new();
    for keys in chunked(card_keys, 500) {
        let value_rows = vec!["(?)"; keys.len()].join(", ");
        let sql = format!(
            "
      WITH required(card_key) AS (VALUES {value_rows})
      SELECT
        {} AS card_key,
        priced_cc.id,
        priced_cc.price_normal,
        priced_cc.price_holofoil,
        priced_cc.price_etched,
        priced_cc.price_trend
      FROM required
      CROSS JOIN card_cache priced_cc INDEXED BY idx_card_cache_logical_key
      WHERE {} = required.card_key
        AND UPPER(COALESCE(priced_cc.price_currency, 'USD')) = 'USD'
        AND COALESCE(priced_cc.price_estimated, 0) = 0
    ",
            sql_card_key("priced_cc"),
            sql_card_key("priced_cc")
        );
        let params: Vec<SqlValue> = keys.iter().map(|k| SqlValue::Text(k.clone())).collect();
        for row in rows_map(conn, &sql, &params)? {
            let Some(price) = super::pricing::cheapest_eligible_price(&row) else {
                continue;
            };
            let key = match row.get("card_key") {
                Some(Value::String(s)) => s.clone(),
                _ => continue, // NULL key rows are never requested keys
            };
            let id = row.get("id").cloned().unwrap_or(Value::Null);
            // Tie-break on String(id) lexicographic (JS `<` = UTF-16 code
            // units — Rust's [u16] comparison is the same order). Prices here
            // are finite and > 0 (cheapest_eligible_price gate), so
            // total_cmp equality is exact JS `===` on the same f64 bits.
            let replace = match best.get(&key) {
                None => true,
                Some(cur) => {
                    price < cur.price
                        || (price.total_cmp(&cur.price) == std::cmp::Ordering::Equal
                            && js_str_lt(
                                &js_to_string(Some(&id)),
                                &js_to_string(Some(&cur.card_id)),
                            ))
                }
            };
            if replace {
                best.insert(key, CheapestPrinting { card_id: id, price });
            }
        }
    }
    Ok(best)
}

pub(crate) fn get_cheapest_prices(
    conn: &Connection,
    card_keys: &[String],
) -> Result<HashMap<String, f64>, rusqlite::Error> {
    Ok(get_cheapest_printings(conn, card_keys)?
        .into_iter()
        .map(|(k, p)| (k, p.price))
        .collect())
}

/// Unique truthy non-missing `card_key`s of the requirement rows, first-seen
/// order (the Node `new Set` over `row.card_key`).
fn unique_requirement_keys(requirements: &[Map<String, Value>]) -> Vec<String> {
    let mut card_keys: Vec<String> = Vec::new();
    for r in requirements {
        if let Some(Value::String(k)) = r.get("card_key") {
            if !k.is_empty() && !k.starts_with("missing:") && !card_keys.contains(k) {
                card_keys.push(k.clone());
            }
        }
    }
    card_keys
}

/// `getDeckMinimumValues` + `computeMinimumValues` (deck flavour).
pub(super) fn get_deck_minimum_values(
    conn: &Connection,
    deck_ids: &[i64],
) -> Result<HashMap<i64, Map<String, Value>>, rusqlite::Error> {
    // [...new Set(deckIds.map(Number).filter(Number.isSafeInteger))]
    let mut normalized: Vec<i64> = Vec::new();
    for id in deck_ids {
        if id.abs() <= 9_007_199_254_740_991 && !normalized.contains(id) {
            normalized.push(*id);
        }
    }
    let mut values: HashMap<i64, (f64, f64, i64)> =
        normalized.iter().map(|id| (*id, (0.0, 0.0, 0))).collect();
    if normalized.is_empty() {
        return Ok(HashMap::new());
    }
    let requirements = get_deck_requirements(conn, &normalized)?;
    let card_keys = unique_requirement_keys(&requirements);
    let cheapest = get_cheapest_prices(conn, &card_keys)?;

    for r in &requirements {
        let Some(owner) = r.get("deck_id").and_then(Value::as_i64) else {
            continue;
        };
        let Some(value) = values.get_mut(&owner) else {
            continue;
        };
        let quantity = {
            let q = js_number(r.get("quantity"));
            if q.is_nan() {
                0.0
            } else {
                q
            }
        };
        if quantity <= 0.0 {
            continue;
        }
        match r
            .get("card_key")
            .and_then(Value::as_str)
            .and_then(|k| cheapest.get(k))
        {
            None => {
                value.1 += quantity;
                value.2 += 1;
            }
            Some(price) => value.0 += quantity * price,
        }
    }

    Ok(values
        .into_iter()
        .map(|(id, (minimum, unpriced_cards, unpriced_types))| {
            let mut m = empty_deck_minimum_value();
            m.insert("minimum_value".into(), round_cents(minimum));
            m.insert("unpriced_cards".into(), json_num(unpriced_cards));
            m.insert("unpriced_card_types".into(), Value::from(unpriced_types));
            (id, m)
        })
        .collect())
}

// ---------------------------------------------------------------------------
// getDeckCommanders (utils/deckCommander.js, verbatim SQL)
// ---------------------------------------------------------------------------

fn word_match(word: &str) -> String {
    format!("INSTR(kind_json, '\"{word}\"')")
}

/// `getDeckCommanders`' full query, verbatim; the eight named holes are the
/// `word_match()` expansions spliced in by `commander_sql`.
const COMMANDER_SQL: &str = "
  WITH deck_rows AS (
    SELECT
      d.id                          AS deck_id,
      dc.card_id,
      COALESCE(dc.quantity, 0)      AS quantity,
      COALESCE(dc.is_commander, 0)  AS is_commander,
      cc.name,
      NULLIF(cc.image_url, '')      AS image_url,
      COALESCE(cc.cmc, 0)           AS cmc,
      CASE WHEN json_valid(COALESCE(cc.color_identity, '[]'))
           THEN COALESCE(cc.color_identity, '[]') ELSE '[]' END AS ci_json,
      LOWER(COALESCE(cc.types, '[]') || COALESCE(cc.subtypes, '[]')) AS kind_json
    FROM decks d
    JOIN deck_cards dc ON dc.deck_id = d.id
    JOIN card_cache cc ON cc.id = dc.card_id
    WHERE d.user_id = ?
  ),
  row_colors AS (
    SELECT DISTINCT
      deck_id,
      card_id,
      CASE UPPER(je.value)
        WHEN 'W' THEN 'W' WHEN 'WHITE' THEN 'W'
        WHEN 'U' THEN 'U' WHEN 'BLUE'  THEN 'U'
        WHEN 'B' THEN 'B' WHEN 'BLACK' THEN 'B'
        WHEN 'R' THEN 'R' WHEN 'RED'   THEN 'R'
        WHEN 'G' THEN 'G' WHEN 'GREEN' THEN 'G'
      END AS letter
    FROM deck_rows
    CROSS JOIN json_each(deck_rows.ci_json) je
  ),
  deck_colors AS (
    -- A deck's color identity is the union of its cards' identities.
    SELECT DISTINCT deck_id, letter FROM row_colors WHERE letter IS NOT NULL
  ),
  candidates AS (
    SELECT *
    FROM deck_rows
    WHERE is_commander = 1
       OR ({legendary} > 0 AND {creature} > 0)
       OR {companion} > 0
       OR {mate} > 0
       OR {mandate} > 0
       OR {council} > 0
       OR {carriage} > 0
       OR {agent} > 0
  ),
  overlap AS (
    -- How much of the candidate's identity the deck actually plays.
    SELECT c.deck_id, c.card_id, COUNT(DISTINCT rc.letter) AS color_overlap
    FROM candidates c
    JOIN row_colors  rc  ON rc.deck_id  = c.deck_id AND rc.card_id  = c.card_id
    JOIN deck_colors dc2 ON dc2.deck_id = c.deck_id AND dc2.letter  = rc.letter
    GROUP BY c.deck_id, c.card_id
  ),
  ranked AS (
    SELECT
      c.deck_id,
      c.card_id   AS commander_card_id,
      c.name      AS commander_name,
      c.image_url AS commander_image_url,
      ROW_NUMBER() OVER (
        PARTITION BY c.deck_id
        ORDER BY c.is_commander DESC,
                 CASE WHEN c.quantity > 0 THEN 0 ELSE 1 END,
                 COALESCE(o.color_overlap, 0) DESC,
                 c.quantity DESC,
                 c.cmc,
                 c.name,
                 c.card_id
      ) AS rn
    FROM candidates c
    LEFT JOIN overlap o ON o.deck_id = c.deck_id AND o.card_id = c.card_id
  )
  SELECT deck_id, commander_card_id, commander_name, commander_image_url
  FROM ranked
  WHERE rn = 1
";

fn commander_sql() -> String {
    // Named .replace() instead of format!(): format! needs a literal, and
    // each placeholder occurs exactly once in COMMANDER_SQL (and the
    // word_match() expansions introduce no braces), so this is exact.
    COMMANDER_SQL
        .replace("{legendary}", &word_match("legendary"))
        .replace("{creature}", &word_match("creature"))
        .replace("{companion}", &word_match("companion"))
        .replace("{mate}", &word_match("mate"))
        .replace("{mandate}", &word_match("mandate"))
        .replace("{council}", &word_match("council"))
        .replace("{carriage}", &word_match("carriage"))
        .replace("{agent}", &word_match("agent"))
}

pub(super) fn get_deck_commanders(
    conn: &Connection,
    user_id: i64,
) -> Result<HashMap<i64, Map<String, Value>>, rusqlite::Error> {
    let rows = rows_map(conn, &commander_sql(), &[SqlValue::Integer(user_id)])?;
    let mut out = HashMap::new();
    for r in rows {
        if let Some(id) = r.get("deck_id").and_then(Value::as_i64) {
            let mut m = Map::new();
            for k in ["commander_card_id", "commander_name", "commander_image_url"] {
                m.insert(k.into(), r.get(k).cloned().unwrap_or(Value::Null));
            }
            out.insert(id, m);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// getDeckOwnership (utils/deckOwnership.js, verbatim SQL)
// ---------------------------------------------------------------------------

pub(super) fn get_deck_ownership(
    conn: &Connection,
    user_id: i64,
) -> Result<HashMap<i64, (i64, i64)>, rusqlite::Error> {
    let sql = format!(
        "
  WITH need AS (
    SELECT
      dc.deck_id,
      {key} AS card_key,
      SUM(dc.quantity) AS need_qty,
      MAX({basic}) AS is_basic
    FROM deck_cards dc
    JOIN decks d ON d.id = dc.deck_id
    JOIN card_cache cc ON cc.id = dc.card_id
    WHERE d.user_id = ? AND dc.quantity > 0
    GROUP BY dc.deck_id, {key}
  ),
  owned AS (
    SELECT {key_o} AS card_key, SUM(o.quantity) AS owned_qty
    FROM card_cache occ
    CROSS JOIN collection o
    WHERE o.card_id = occ.id AND o.user_id = ? AND o.quantity > 0
      AND {key_o} IN (SELECT card_key FROM need)
    GROUP BY {key_o}
  )
  SELECT
    need.deck_id,
    SUM(CASE WHEN need.is_basic = 0 AND COALESCE(owned.owned_qty, 0) < need.need_qty
             THEN 1 ELSE 0 END) AS missing_card_types,
    SUM(CASE WHEN need.is_basic = 0 AND COALESCE(owned.owned_qty, 0) < need.need_qty
             THEN need.need_qty - COALESCE(owned.owned_qty, 0) ELSE 0 END) AS missing_copies
  FROM need
  LEFT JOIN owned ON owned.card_key = need.card_key
  GROUP BY need.deck_id
",
        key = sql_card_key("cc"),
        basic = crate::collection_writes::sql_is_basic_land_expr("cc"),
        key_o = sql_card_key("occ"),
    );
    let rows = rows_map(
        conn,
        &sql,
        &[SqlValue::Integer(user_id), SqlValue::Integer(user_id)],
    )?;
    let mut out = HashMap::new();
    for r in rows {
        if let Some(id) = r.get("deck_id").and_then(Value::as_i64) {
            // Number(x) || 0
            let num = |k: &str| {
                r.get(k)
                    .and_then(Value::as_f64)
                    .filter(|f| f.is_finite())
                    .unwrap_or(0.0) as i64
            };
            out.insert(id, (num("missing_card_types"), num("missing_copies")));
        }
    }
    Ok(out)
}
