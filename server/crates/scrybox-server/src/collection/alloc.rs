//! The deck-checkout allocation walk (`checkedOutAllocation` from
//! `utils/collectionHelpers.js`, SQL expanded from `sqlCardKey` /
//! `sqlIsBasicLand` verbatim).

use std::collections::HashMap;

fn card_key(alias: &str) -> String {
    format!("LOWER(TRIM(COALESCE({alias}.name, '')))")
}

/// Step 1 of `checkedOutAllocation`: the per-card requirement totals of the
/// user's checked-out decks (basic lands excluded).
fn query_required_quantities(
    conn: &rusqlite::Connection,
    user_id: i64,
) -> rusqlite::Result<Vec<(String, f64)>> {
    let key = card_key("needed_cc");
    let required_sql = format!(
        "
    SELECT {key} AS card_key, SUM(dc.quantity) AS req
    FROM ({play_cards}) dc
    JOIN card_cache needed_cc ON needed_cc.id = dc.card_id
    JOIN decks d ON dc.deck_id = d.id
    WHERE d.user_id = ?
      AND d.checked_out = 1
      AND dc.quantity > 0
      AND NOT ((LOWER(COALESCE(needed_cc.supertype, '')) = 'land' OR INSTR(LOWER(COALESCE(needed_cc.subtypes, '')), '\"land\"') > 0) AND ({key} IN ('plains', 'island', 'swamp', 'mountain', 'forest', 'wastes') OR INSTR(LOWER(COALESCE(needed_cc.subtypes, '')), '\"basic\"') > 0))
    GROUP BY {key}
  ",
        play_cards = crate::decks_reads::PLAY_CARDS_SQL,
    );
    let mut stmt = conn.prepare_cached(&required_sql)?;
    let rows = stmt.query_map([user_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<f64>>(1)?.unwrap_or(0.0),
        ))
    })?;
    rows.collect()
}

/// Step 2 of `checkedOutAllocation`: walk the user's owned entries for the
/// required keys newest-first, greedily reserving quantity per entry until
/// each card's requirement is satisfied.
fn accumulate_allocation(
    conn: &rusqlite::Connection,
    user_id: i64,
    keys_json: &str,
    mut remaining: HashMap<String, f64>,
) -> rusqlite::Result<HashMap<i64, f64>> {
    let key = card_key("owned_cc");
    let entries_sql = format!(
        "
    SELECT
      c.id AS entry_id,
      c.quantity,
      {key} AS card_key
    FROM card_cache owned_cc
    CROSS JOIN collection c
    WHERE c.card_id = owned_cc.id
      AND c.user_id = ?
      AND c.quantity > 0
      AND {key} IN (SELECT value FROM json_each(?))
    ORDER BY c.added_at DESC, c.id DESC
  "
    );
    let mut stmt = conn.prepare_cached(&entries_sql)?;
    let rows = stmt.query_map(rusqlite::params![user_id, keys_json], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<f64>>(1)?.unwrap_or(0.0),
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut alloc = HashMap::new();
    for row in rows {
        let (entry_id, qty, key) = row?;
        let need = remaining.get(&key).copied().unwrap_or(0.0);
        if need <= 0.0 {
            continue;
        }
        let take = qty.min(need);
        if take <= 0.0 {
            continue;
        }
        remaining.insert(key, need - take);
        alloc.insert(entry_id, take);
    }
    Ok(alloc)
}

/// `checkedOutAllocation` from `utils/collectionHelpers.js` (SQL expanded
/// from `sqlCardKey`/`sqlIsBasicLand` verbatim).
pub(crate) fn checked_out_allocation(
    conn: &rusqlite::Connection,
    user_id: i64,
) -> rusqlite::Result<HashMap<i64, f64>> {
    let required = query_required_quantities(conn, user_id)?;
    if required.is_empty() {
        return Ok(HashMap::new());
    }
    let keys_json = serde_json::to_string(&required.iter().map(|(k, _)| k).collect::<Vec<_>>())
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    accumulate_allocation(conn, user_id, &keys_json, required.into_iter().collect())
}
