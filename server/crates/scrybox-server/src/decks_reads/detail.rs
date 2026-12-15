//! GET /api/decks/:id and GET /api/decks/:id/locations — buildDeckDetail and
//! the checkout-coverage rows (getDeckCoverageRows).

use std::collections::HashMap;

use rusqlite::types::Value as SqlValue;
use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::collection::json_num;
use crate::collection_writes::is_basic_land;

use super::js::{js_number, js_or, js_to_string};
use super::minimum_value::{get_cheapest_prices, get_deck_minimum_values};
use super::pricing::{current_printing_price, deck_current_print_values, empty_deck_minimum_value};
use super::printings::{apply_owned_printings, root_collator};
use super::rows::{one_row, parse_card_row, rows_map, sql_card_key};

#[derive(Debug)]
pub(super) enum DetailError {
    NotFound,
    Unresolved,
    Db,
}

/// Collapse a driver/serde failure into the route's generic 500 after logging
/// the real error (Node's catch logged before answering 500 too).
fn detail_db<E: std::fmt::Display>(err: E) -> DetailError {
    tracing::debug!(error = %err, "decks_reads: deck detail query failed");
    DetailError::Db
}

fn unresolved_count(conn: &Connection, deck_id: &str) -> Result<f64, rusqlite::Error> {
    let sql = format!("
    SELECT COUNT(*) AS count
    FROM ({play_cards}) dc
    LEFT JOIN card_cache cc ON cc.id = dc.card_id
    WHERE dc.deck_id = ? AND dc.quantity > 0 AND cc.id IS NULL
  ", play_cards = super::PLAY_CARDS_SQL);
    let row = one_row(conn, &sql, &[SqlValue::Text(deck_id.to_string())])?;
    // Number(row && row.count) || 0
    Ok(row
        .as_ref()
        .and_then(|r| r.get("count"))
        .and_then(Value::as_f64)
        .filter(|f| f.is_finite())
        .unwrap_or(0.0))
}

fn cards_query() -> String {
    format!(
        "
      WITH requested AS (
        SELECT
          {key} AS card_key,
          MIN(dc.card_id) AS representative_id,
          SUM(dc.quantity) AS quantity,
          MAX(COALESCE(dc.is_commander, 0)) AS is_commander
        FROM ({play_cards}) dc
        JOIN card_cache deck_cc ON deck_cc.id = dc.card_id
        WHERE dc.deck_id = ? AND dc.quantity > 0
        GROUP BY {key}
      ),
      owned AS (
        SELECT {key_o} AS card_key, SUM(owned.quantity) AS owned_qty
        FROM card_cache owned_cc
        CROSS JOIN collection owned
        WHERE owned.card_id = owned_cc.id AND owned.user_id = ? AND owned.quantity > 0
          AND {key_o} IN (SELECT card_key FROM requested)
        GROUP BY {key_o}
      )
      SELECT
        requested.quantity,
        requested.card_key,
        requested.is_commander,
        cc.cmc,
        cc.color_identity,
        cc.oracle_text,
        cc.oracle_faces,
        cc.id,
        cc.name, cc.printed_name,
        cc.supertype,
        cc.subtypes,
        cc.types,
        cc.rarity,
        cc.set_id,
        cc.set_name,
        cc.number,
        cc.image_url,
        cc.price_trend,
        cc.price_normal,
        cc.price_holofoil,
        cc.price_etched,
        cc.price_currency,
        cc.price_estimated,
        COALESCE(owned.owned_qty, 0) AS owned_qty
      FROM requested
      JOIN card_cache cc ON cc.id = requested.representative_id
      LEFT JOIN owned ON owned.card_key = requested.card_key
      ORDER BY cc.name
    ",
        key = sql_card_key("deck_cc"),
        key_o = sql_card_key("owned_cc"),
    )
}

fn board_query(table: &str, commander: &str) -> String {
    format!(
        "
      WITH owned AS (
        SELECT {key_o} AS card_key, SUM(owned.quantity) AS owned_qty
        FROM card_cache owned_cc
        CROSS JOIN collection owned
        WHERE owned.card_id = owned_cc.id AND owned.user_id = ? AND owned.quantity > 0
          AND {key_o} IN (
            SELECT {key_m} FROM {table} maybe_dm
            JOIN card_cache maybe_cc ON maybe_cc.id = maybe_dm.card_id
            WHERE maybe_dm.deck_id = ?)
        GROUP BY {key_o}
      )
      SELECT dm.quantity, {commander} AS is_commander, {key} AS card_key,
        cc.id, cc.name, cc.printed_name, cc.supertype, cc.subtypes, cc.types, cc.rarity,
        cc.set_id, cc.set_name, cc.number, cc.image_url, cc.cmc, cc.color_identity,
        cc.price_trend, cc.price_normal, cc.price_holofoil, cc.price_etched, cc.price_currency, cc.price_estimated,
        COALESCE(owned.owned_qty, 0) AS owned_qty
      FROM {table} dm
      JOIN card_cache cc ON cc.id = dm.card_id
      LEFT JOIN owned ON owned.card_key = {key}
      WHERE dm.deck_id = ? AND dm.quantity > 0
      ORDER BY cc.name
    ",
        key_o = sql_card_key("owned_cc"),
        key_m = sql_card_key("maybe_cc"),
        key = sql_card_key("cc"),
    )
}

pub(super) fn build_deck_detail(
    conn: &Connection,
    deck_id: &str,
    user_id: i64,
) -> Result<Vec<u8>, DetailError> {
    let deck = one_row(
        conn,
        "SELECT * FROM decks WHERE id = ? AND user_id = ?",
        &[
            SqlValue::Text(deck_id.to_string()),
            SqlValue::Integer(user_id),
        ],
    )
    .map_err(detail_db)?;
    let Some(deck) = deck else {
        return Err(DetailError::NotFound);
    };
    if unresolved_count(conn, deck_id).map_err(detail_db)? > 0.0 {
        return Err(DetailError::Unresolved);
    }

    let cards_rows = rows_map(
        conn,
        &cards_query(),
        &[
            SqlValue::Text(deck_id.to_string()),
            SqlValue::Integer(user_id),
        ],
    )
    .map_err(detail_db)?;
    // Show the user's own copy, not the deck list's printing.
    let cards = apply_owned_printings(conn, user_id, cards_rows).map_err(detail_db)?;

    let keys = collect_card_keys(&cards);
    let cheapest = get_cheapest_prices(conn, &keys).map_err(detail_db)?;
    let formatted: Vec<Map<String, Value>> = cards
        .iter()
        .map(|row| format_detail_card(row, &cheapest))
        .collect::<Result<_, _>>()?;

    let deck_id_num = deck.get("id").and_then(Value::as_i64);
    let values = deck_id_num
        .map(|i| get_deck_minimum_values(conn, &[i]).map_err(detail_db))
        .transpose()?
        .unwrap_or_default();
    let current_values = deck_current_print_values(&formatted);
    let mainboard = fetch_board(conn, deck_id, user_id, "deck_cards", "COALESCE(dm.is_commander, 0)")?;
    let sideboard = fetch_board(conn, deck_id, user_id, "deck_sideboard_cards", "0")?;
    let maybeboard = fetch_board(conn, deck_id, user_id, "deck_maybe_cards", "0")?;

    let mut body = deck;
    for key in ["sideboard_enabled", "maybeboard_enabled"] {
        let enabled = body.get(key).and_then(Value::as_i64).unwrap_or(0) != 0;
        body.insert(key.into(), Value::Bool(enabled));
    }
    body.insert("mainboard".into(), Value::Array(mainboard));
    body.insert("sideboard".into(), Value::Array(sideboard));
    DetailTail {
        deck_id_num,
        values: &values,
        current_values: &current_values,
        formatted,
        maybeboard,
    }
    .attach(&mut body);
    Ok(serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec()))
}

/// Node's detail response tail: the value lookups plus the formatted card
/// and maybeboard rows, spread onto the deck row in Node's object-literal
/// order (P-9: one parameter object instead of six positional arguments at
/// the route edge).
struct DetailTail<'a> {
    deck_id_num: Option<i64>,
    values: &'a HashMap<i64, Map<String, Value>>,
    current_values: &'a Map<String, Value>,
    formatted: Vec<Map<String, Value>>,
    maybeboard: Vec<Value>,
}

impl DetailTail<'_> {
    fn attach(self, body: &mut Map<String, Value>) {
        const MIN_KEYS: [&str; 4] = [
            "minimum_value",
            "minimum_value_currency",
            "unpriced_cards",
            "unpriced_card_types",
        ];
        const CURRENT_KEYS: [&str; 3] = [
            "current_printing_value",
            "current_unpriced_cards",
            "current_estimated_cards",
        ];
        let mins = self
            .deck_id_num
            .and_then(|i| self.values.get(&i))
            .cloned()
            .unwrap_or_else(empty_deck_minimum_value);
        for k in MIN_KEYS {
            body.insert(k.into(), mins.get(k).cloned().unwrap_or(Value::Null));
        }
        for k in CURRENT_KEYS {
            body.insert(
                k.into(),
                self.current_values.get(k).cloned().unwrap_or(Value::Null),
            );
        }
        body.insert(
            "cards".into(),
            Value::Array(self.formatted.into_iter().map(Value::Object).collect()),
        );
        body.insert("maybeboard".into(), Value::Array(self.maybeboard));
    }
}

/// Non-empty string `card_keys` of the formatted card rows, first-seen order.
fn collect_card_keys(cards: &[Map<String, Value>]) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for c in cards {
        if let Some(Value::String(k)) = c.get("card_key") {
            if !k.is_empty() {
                keys.push(k.clone());
            }
        }
    }
    keys
}

/// parseCardRow + the current/cheapest price twins, in Node's insert order.
fn format_detail_card(
    row: &Map<String, Value>,
    cheapest: &HashMap<String, f64>,
) -> Result<Map<String, Value>, DetailError> {
    let mut parsed = parse_card_row(row).map_err(detail_db)?;
    parsed.insert(
        "current_price".into(),
        current_printing_price(row).map_or(Value::Null, json_num),
    );
    parsed.insert(
        "cheapest_price".into(),
        match row
            .get("card_key")
            .and_then(Value::as_str)
            .and_then(|k| cheapest.get(k))
        {
            Some(p) => json_num(*p),
            None => Value::Null,
        },
    );
    Ok(parsed)
}

/// Sideboard rows: `parseCardRow` + `current_price` only (Node adds no
/// `cheapest_price` to the maybeboard).
fn fetch_board(
    conn: &Connection,
    deck_id: &str,
    user_id: i64,
    table: &str,
    commander: &str,
) -> Result<Vec<Value>, DetailError> {
    let missing: i64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM {table} dm LEFT JOIN card_cache cc ON cc.id = dm.card_id WHERE dm.deck_id = ? AND dm.quantity > 0 AND cc.id IS NULL"),
        [deck_id],
        |r| r.get(0),
    ).map_err(detail_db)?;
    if missing > 0 {
        return Err(DetailError::Unresolved);
    }
    let maybe_rows = rows_map(
        conn,
        &board_query(table, commander),
        &[
            SqlValue::Integer(user_id),
            SqlValue::Text(deck_id.to_string()),
            SqlValue::Text(deck_id.to_string()),
        ],
    )
    .map_err(detail_db)?;
    maybe_rows
        .iter()
        .map(|row| {
            let mut parsed = parse_card_row(row).map_err(detail_db)?;
            parsed.insert(
                "current_price".into(),
                current_printing_price(row).map_or(Value::Null, json_num),
            );
            Ok(Value::Object(parsed))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// GET /api/decks/:id/locations — getDeckCoverageRows
// ---------------------------------------------------------------------------

pub(crate) fn coverage_sql() -> String {
    format!(
        "
    WITH requested AS (
      SELECT
        {key_d} AS card_key,
        MIN(dc.card_id) AS representative_id,
        SUM(dc.quantity) AS required_qty
      FROM deck_cards dc
      JOIN card_cache deck_cc ON deck_cc.id = dc.card_id
      WHERE dc.deck_id = ? AND dc.quantity > 0
      GROUP BY {key_d}
    ),
    owned AS (
      SELECT {key_o} AS card_key, SUM(owned.quantity) AS owned_qty
      FROM card_cache owned_cc
      CROSS JOIN collection owned
      WHERE owned.card_id = owned_cc.id AND owned.user_id = ? AND owned.quantity > 0
        AND {key_o} IN (SELECT card_key FROM requested)
      GROUP BY {key_o}
    ),
    locked AS (
      SELECT {key_l} AS card_key, SUM(locked_dc.quantity) AS locked_qty
      FROM ({play_cards}) locked_dc
      JOIN card_cache locked_cc ON locked_cc.id = locked_dc.card_id
      JOIN decks locked_deck ON locked_deck.id = locked_dc.deck_id
      WHERE locked_deck.checked_out = 1
        AND locked_dc.quantity > 0
        AND locked_deck.user_id = ?
        AND locked_deck.id != ?
      GROUP BY {key_l}
    )
    SELECT
      requested.representative_id AS card_id,
      cc.name, cc.printed_name, cc.supertype, cc.subtypes,
      cc.set_name, cc.number, cc.image_url,
      requested.required_qty,
      COALESCE(owned.owned_qty, 0) AS owned_qty,
      COALESCE(locked.locked_qty, 0) AS locked_qty
    FROM requested
    JOIN card_cache cc ON cc.id = requested.representative_id
    LEFT JOIN owned ON owned.card_key = requested.card_key
    LEFT JOIN locked ON locked.card_key = requested.card_key
  ",
        key_d = sql_card_key("deck_cc"),
        key_o = sql_card_key("owned_cc"),
        key_l = sql_card_key("locked_cc"),
        play_cards = super::PLAY_CARDS_SQL,
    )
}

pub(super) fn build_deck_locations(
    conn: &Connection,
    deck_id: &str,
    user_id: i64,
) -> Result<Vec<u8>, DetailError> {
    let deck = one_row(
        conn,
        "SELECT id FROM decks WHERE id = ? AND user_id = ?",
        &[
            SqlValue::Text(deck_id.to_string()),
            SqlValue::Integer(user_id),
        ],
    )
    .map_err(detail_db)?;
    if deck.is_none() {
        return Err(DetailError::NotFound);
    }
    if unresolved_count(conn, deck_id).map_err(detail_db)? > 0.0 {
        return Err(DetailError::Unresolved);
    }
    let cards = rows_map(
        conn,
        &coverage_sql(),
        &[
            SqlValue::Text(deck_id.to_string()),
            SqlValue::Integer(user_id),
            SqlValue::Integer(user_id),
            SqlValue::Text(deck_id.to_string()),
        ],
    )
    .map_err(detail_db)?;

    let mut results: Vec<(f64, Value /*name*/, Map<String, Value>)> =
        cards.iter().map(coverage_row).collect();

    // results.sort((a, b) => (b.missing - a.missing) || a.name.localeCompare(b.name));
    // Node throws (TypeError on a null name) when the comparator is invoked
    // with a null name; a 2+ row deck with a null name always hits that in
    // practice — mirror by erroring to the route's 500.
    if results.len() >= 2
        && results
            .iter()
            .any(|(_, n, _)| !matches!(n, Value::String(_)))
    {
        return Err(DetailError::Db);
    }
    let coll = root_collator();
    results.sort_by(
        |a, b| match b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal) {
            std::cmp::Ordering::Equal => {
                let an = js_to_string(Some(&a.1));
                let bn = js_to_string(Some(&b.1));
                coll.compare(&an, &bn)
            }
            other => other,
        },
    );
    let out: Vec<Value> = results
        .into_iter()
        .map(|(_, _, m)| Value::Object(m))
        .collect();
    Ok(serde_json::to_vec(&Value::Array(out)).unwrap_or_else(|_| b"[]".to_vec()))
}

/// One coverage row: (missing, name, body) with Node's field insert order.
fn coverage_row(card: &Map<String, Value>) -> (f64, Value, Map<String, Value>) {
    let required = js_number(card.get("required_qty"));
    let owned = js_number(card.get("owned_qty"));
    let locked = js_number(card.get("locked_qty"));
    let available = owned - locked;
    let missing = (required - available).max(0.0);
    let mut m = Map::new();
    m.insert(
        "card_id".into(),
        card.get("card_id").cloned().unwrap_or(Value::Null),
    );
    m.insert(
        "name".into(),
        card.get("name").cloned().unwrap_or(Value::Null),
    );
    m.insert(
        "card_name".into(),
        js_or(
            card.get("printed_name"),
            card.get("name").unwrap_or(&Value::Null),
        )
        .clone(),
    );
    m.insert(
        "set_name".into(),
        card.get("set_name").cloned().unwrap_or(Value::Null),
    );
    m.insert(
        "number".into(),
        card.get("number").cloned().unwrap_or(Value::Null),
    );
    m.insert(
        "image_url".into(),
        card.get("image_url").cloned().unwrap_or(Value::Null),
    );
    m.insert("required".into(), json_num(required));
    m.insert("owned".into(), json_num(owned));
    m.insert("in_use".into(), json_num(locked));
    m.insert("available".into(), json_num(available.max(0.0)));
    m.insert("missing".into(), json_num(missing));
    m.insert("covered".into(), Value::Bool(missing == 0.0));
    // Basic lands are exempt exactly where checkout exempts them
    // (deckRules.isBasicLand over the raw driver row values).
    let probe = {
        let mut p = Map::new();
        p.insert(
            "name".into(),
            card.get("name").cloned().unwrap_or(Value::Null),
        );
        p.insert(
            "supertype".into(),
            card.get("supertype").cloned().unwrap_or(Value::Null),
        );
        p.insert(
            "subtypes".into(),
            card.get("subtypes").cloned().unwrap_or(Value::Null),
        );
        p
    };
    m.insert("is_basic_land".into(), Value::Bool(is_basic_land(&probe)));
    (missing, card.get("name").cloned().unwrap_or(Value::Null), m)
}
