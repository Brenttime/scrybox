//! GET /api/decks — buildDeckList + deckListCache.getOrBuild.

use std::collections::HashMap;

use rusqlite::types::Value as SqlValue;
use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::poison::LockExt;

use super::minimum_value::{get_deck_commanders, get_deck_minimum_values, get_deck_ownership};
use super::pricing::empty_deck_minimum_value;
use super::rows::rows_map;

const LIST_SQL: &str = "
      SELECT
        d.id,
        d.name,
        d.description,
        d.format,
        d.category,
        d.accent_color,
        d.target_size,
        d.created_at,
        d.checked_out,
        d.checked_out_at,
        d.source,
        d.moxfield_public_id,
        COUNT(DISTINCT CASE
          WHEN dc.quantity > 0 THEN CASE
            WHEN deck_cc.id IS NULL THEN 'missing:' || dc.card_id
            ELSE LOWER(TRIM(COALESCE(deck_cc.name, '')))
          END
        END) as total_card_types,
        COALESCE(SUM(CASE WHEN dc.quantity > 0 THEN dc.quantity ELSE 0 END), 0) as total_cards,
        COUNT(DISTINCT CASE WHEN dc.quantity > 0 AND deck_cc.id IS NULL THEN dc.card_id END) as unresolved_card_types
      FROM decks d
      LEFT JOIN deck_cards dc ON d.id = dc.deck_id
      LEFT JOIN card_cache deck_cc ON deck_cc.id = dc.card_id
      WHERE d.user_id = ?
      GROUP BY d.id
      ORDER BY d.created_at DESC
    ";

pub(super) fn current_revision(conn: &Connection) -> Result<Option<i64>, rusqlite::Error> {
    let mut stmt = conn.prepare_cached("SELECT revision FROM deck_list_revision WHERE id = 1")?;
    let mut rows = stmt.query([])?;
    match rows.next()? {
        Some(r) => Ok(r.get::<_, Option<i64>>(0)?),
        None => Ok(None),
    }
}

fn cache_enabled() -> bool {
    std::env::var("DECK_LIST_CACHE").map_or(true, |v| v != "0")
}

/// getOrBuild + buildDeckList; returns (body bytes, hit).
pub(super) fn build_deck_list_cached(
    conn: &Connection,
    user_id: i64,
    store: &std::sync::Mutex<HashMap<i64, (i64, Vec<u8>)>>,
) -> Result<(Vec<u8>, bool), rusqlite::Error> {
    build_deck_list_cached_with(conn, user_id, store, |c| build_deck_list(c, user_id))
}

/// Literal port of deckListCache.js getOrBuild (Node lines 19-24): the
/// revision is captured ONCE before the build; the body is stored only if
/// that same pre-build revision is still current afterwards. Reading the
/// revision twice after the build (the pre-fix shape) would happily cache a
/// body that was assembled while the data moved under it (H2). `build` is
/// injectable so tests can race a real revision-bumping write against the
/// build; production passes `build_deck_list`.
pub(super) fn build_deck_list_cached_with(
    conn: &Connection,
    user_id: i64,
    store: &std::sync::Mutex<HashMap<i64, (i64, Vec<u8>)>>,
    build: impl Fn(&Connection) -> Result<Vec<u8>, rusqlite::Error>,
) -> Result<(Vec<u8>, bool), rusqlite::Error> {
    // Node: `const revision = await currentRevision(conn);` before build().
    let revision = if cache_enabled() {
        current_revision(conn)?
    } else {
        None
    };
    if let Some(revision) = revision {
        if let Some(hit) = store.guard().get(&user_id) {
            if hit.0 == revision {
                return Ok((hit.1.clone(), true));
            }
        }
    }
    let body = build(conn)?;
    // "Only store if nothing moved while building": compare against the
    // PRE-build revision (Node: `revision != null && (await
    // currentRevision(conn)) === revision`), so a mid-build bump drops the body.
    if let Some(revision) = revision {
        if current_revision(conn)? == Some(revision) {
            store.guard().insert(user_id, (revision, body.clone()));
        }
    }
    Ok((body, false))
}

fn build_deck_list(conn: &Connection, user_id: i64) -> Result<Vec<u8>, rusqlite::Error> {
    let rows = rows_map(conn, LIST_SQL, &[SqlValue::Integer(user_id)])?;
    let ids: Vec<i64> = rows
        .iter()
        .filter_map(|r| r.get("id").and_then(Value::as_i64))
        .collect();
    let values = get_deck_minimum_values(conn, &ids)?;
    let commanders = get_deck_commanders(conn, user_id)?;
    let ownership = get_deck_ownership(conn, user_id)?;

    let out: Vec<Value> = rows
        .into_iter()
        .map(|mut row| {
            let id = row.get("id").and_then(Value::as_i64);
            enrich_deck_row(&mut row, id, &ownership, &values, &commanders);
            Value::Object(row)
        })
        .collect();
    Ok(serde_json::to_vec(&Value::Array(out)).unwrap_or_else(|_| b"[]".to_vec()))
}

/// Attach the ownership, minimum-value and commander fields the Node list
/// route spreads onto every deck row (insertion order = Node object-literal
/// order, preserved by `serde_json` `preserve_order`).
fn enrich_deck_row(
    row: &mut Map<String, Value>,
    id: Option<i64>,
    ownership: &HashMap<i64, (i64, i64)>,
    values: &HashMap<i64, Map<String, Value>>,
    commanders: &HashMap<i64, Map<String, Value>>,
) {
    let own = id
        .and_then(|i| ownership.get(&i))
        .copied()
        .unwrap_or((0, 0));
    row.insert("missing_card_types".into(), Value::from(own.0));
    row.insert("missing_copies".into(), Value::from(own.1));
    let mins = id
        .and_then(|i| values.get(&i))
        .cloned()
        .unwrap_or_else(empty_deck_minimum_value);
    for k in [
        "minimum_value",
        "minimum_value_currency",
        "unpriced_cards",
        "unpriced_card_types",
    ] {
        row.insert(k.into(), mins.get(k).cloned().unwrap_or(Value::Null));
    }
    let commander = id.and_then(|i| commanders.get(&i));
    for k in ["commander_name", "commander_image_url", "commander_card_id"] {
        row.insert(
            k.into(),
            commander
                .and_then(|c| c.get(k))
                .cloned()
                .unwrap_or(Value::Null),
        );
    }
}
