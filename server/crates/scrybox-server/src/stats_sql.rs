//! Dashboard queries, originally generated from the retired Node backend.

use std::sync::LazyLock;

/// Only the summary counts logical cards. Keep `card_stats` and price history
/// keyed by printing so each copy contributes to its own set and value.
pub(crate) static AGGREGATE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        r"
      WITH owned AS MATERIALIZED (
        SELECT c.id, c.card_id, {card_key} AS card_key,
               ROW_NUMBER() OVER (ORDER BY c.added_at DESC, c.id DESC) AS source_order,
               CASE WHEN c.quantity IS NULL OR c.quantity = 0 THEN 1 ELSE c.quantity END AS qty,
               COALESCE(c.purchase_price, 0) AS purchase_price,
               c.condition, c.added_at, c.printing, COALESCE(c.is_proxy, 0) AS is_proxy,
               COALESCE(NULLIF(cc.types, ''), '[]') AS types,
               COALESCE(NULLIF(cc.subtypes, ''), '[]') AS subtypes,
               cc.supertype, CASE WHEN COALESCE(c.is_proxy, 0) = 1 THEN 'Proxy' ELSE cc.rarity END AS rarity,
               cc.set_name, cc.set_id,
               CASE
                 WHEN COALESCE(c.is_proxy, 0) = 1 THEN 0
                 WHEN c.printing = 'Holofoil' AND cc.price_holofoil IS NOT NULL AND cc.price_holofoil > 0 THEN cc.price_holofoil
                 WHEN c.printing = 'Normal' AND cc.price_normal IS NOT NULL AND cc.price_normal > 0 THEN cc.price_normal
                 ELSE COALESCE(cc.price_trend, 0)
               END AS current_price,
               COALESCE(cc.price_estimated, 0) AS price_estimated
        FROM collection c
        JOIN card_cache cc ON c.card_id = cc.id
        WHERE c.user_id = ?
      ),
      card_stats AS MATERIALIZED (
        SELECT card_id, types, subtypes, supertype, rarity, set_name, set_id,
               SUM(qty) AS qty, SUM(qty * current_price) AS current_value,
               MIN(source_order) AS first_order
        FROM owned
        GROUP BY card_id
      ),
      rarity_stats AS (
        -- From the owned rows, not card_stats: one card can hold both real and
        -- proxy copies, and the proxies count under their own 'Proxy' rarity.
        SELECT COALESCE(NULLIF(rarity, ''), 'Unknown') AS name, SUM(qty) AS value,
               MIN(source_order) AS first_order
        FROM owned
        GROUP BY COALESCE(NULLIF(rarity, ''), 'Unknown')
      ),
      set_cards AS MATERIALIZED (
        SELECT cs.*,
               ROW_NUMBER() OVER (PARTITION BY set_id ORDER BY first_order) AS set_order
        FROM card_stats cs
      ),
      set_stats AS (
        SELECT COALESCE(CAST(sc.set_id AS TEXT), 'null') AS id,
               COALESCE(NULLIF(MAX(CASE WHEN sc.set_order = 1 THEN sc.set_name END), ''), 'Other') AS name,
               SUM(sc.qty) AS count, SUM(sc.current_value) AS value,
               COUNT(*) AS owned_unique,
               MAX(COALESCE(NULLIF(s.printed_total, 0), NULLIF(s.total, 0))) AS size,
               MIN(sc.first_order) AS first_order
        FROM set_cards sc
        LEFT JOIN sets s ON s.id = sc.set_id
        GROUP BY sc.set_id
      ),
      typed_cards AS MATERIALIZED (
        SELECT cs.*,
               CASE
                 WHEN EXISTS (SELECT 1 FROM json_each(COALESCE(cs.subtypes, '[]')) WHERE value = 'Land')
                   OR cs.supertype = 'Land'
                   OR (json_array_length(COALESCE(cs.types, '[]')) = 0
                       AND EXISTS (SELECT 1 FROM json_each(COALESCE(cs.subtypes, '[]'))
                                   WHERE value IN ('Plains', 'Island', 'Swamp', 'Mountain', 'Forest', 'Land')))
                   THEN 'land'
                 WHEN json_array_length(COALESCE(cs.types, '[]')) = 0 THEN 'colorless'
                 ELSE 'typed'
               END AS type_class
        FROM card_stats cs
      ),
      type_rows AS (
        SELECT card_id, qty, 'Land' AS name, first_order, 0 AS type_order
        FROM typed_cards WHERE type_class = 'land'
        UNION ALL
        SELECT card_id, qty, 'Colorless', first_order, 0 FROM typed_cards WHERE type_class = 'colorless'
        UNION ALL
        SELECT tc.card_id, tc.qty, jt.value, tc.first_order, CAST(jt.key AS INTEGER)
        FROM typed_cards tc, json_each(COALESCE(tc.types, '[]')) jt
        WHERE tc.type_class = 'typed'
      ),
      type_stats AS (
        SELECT name, SUM(qty) AS value,
               MIN((first_order * 1000) + type_order) AS first_position
        FROM type_rows
        GROUP BY name
      ),
      color_value_stats AS (
        -- Collection value by colour: every card counted once so the slices
        -- add up to the total (gold cards are 'Multicolor').
        SELECT CASE
                 WHEN type_class = 'land' THEN 'Land'
                 WHEN type_class = 'colorless' THEN 'Colorless'
                 WHEN json_array_length(types) > 1 THEN 'Multicolor'
                 ELSE json_extract(types, '$[0]')
               END AS name,
               SUM(current_value) AS value, SUM(qty) AS count
        FROM typed_cards
        GROUP BY 1
      ),
      change_owned AS (
        SELECT card_id,
               SUM(CASE WHEN julianday(added_at) <= julianday(?) THEN qty ELSE 0 END) AS qty7,
               SUM(CASE WHEN julianday(added_at) <= julianday(?) THEN qty ELSE 0 END) AS qty30
        FROM owned
        WHERE is_proxy = 0
        GROUP BY card_id
      ),
      change_prices AS MATERIALIZED (
        SELECT co.*,
               (SELECT price FROM price_history ph
                WHERE ph.card_id = co.card_id
                ORDER BY ph.recorded_at DESC LIMIT 1) AS current_history,
               (SELECT price FROM price_history ph
                WHERE ph.card_id = co.card_id AND julianday(ph.recorded_at) <= julianday(?)
                ORDER BY ph.recorded_at DESC LIMIT 1) AS history7,
               (SELECT price FROM price_history ph
                WHERE ph.card_id = co.card_id AND julianday(ph.recorded_at) <= julianday(?)
                ORDER BY ph.recorded_at DESC LIMIT 1) AS history30
        FROM change_owned co
      )
      SELECT COALESCE(SUM(qty), 0) AS total_cards,
             COUNT(DISTINCT card_key) AS unique_cards,
             COALESCE(SUM(qty * current_price), 0) AS total_value,
             COALESCE(SUM(CASE WHEN price_estimated = 1 AND current_price > 0 THEN qty ELSE 0 END), 0) AS estimated_cards,
             COALESCE(SUM(qty * purchase_price), 0) AS total_spent,
             COALESCE(SUM(CASE WHEN condition = 'Near Mint' THEN qty ELSE 0 END), 0) AS near_mint_count,
             (SELECT json_group_array(json_object('name', name, 'value', value))
                FROM (SELECT name, value FROM rarity_stats ORDER BY first_order)) AS rarities,
             (SELECT json_group_array(json_object('id', id, 'name', name, 'count', count,
                                                   'value', value, 'ownedUnique', owned_unique, 'size', size))
                FROM (SELECT id, name, count, value, owned_unique, size
                      FROM set_stats ORDER BY first_order)) AS sets,
             (SELECT json_group_array(json_object('name', name, 'value', value))
                FROM (SELECT name, value FROM type_stats ORDER BY first_position)) AS types,
             (SELECT json_group_array(json_object('name', name, 'value', ROUND(value, 2), 'count', count))
                FROM (SELECT name, value, count FROM color_value_stats WHERE value > 0 ORDER BY value DESC)) AS color_values,
             (SELECT COALESCE(SUM(CASE WHEN qty7 <> 0 AND history7 IS NOT NULL AND current_history IS NOT NULL
                                      THEN qty7 * history7 ELSE 0 END), 0) FROM change_prices) AS value7_ago,
             (SELECT COALESCE(SUM(CASE WHEN qty7 <> 0 AND history7 IS NOT NULL AND current_history IS NOT NULL
                                      THEN qty7 * current_history ELSE 0 END), 0) FROM change_prices) AS value7_now,
             (SELECT COALESCE(SUM(CASE WHEN qty30 <> 0 AND history30 IS NOT NULL AND current_history IS NOT NULL
                                      THEN qty30 * history30 ELSE 0 END), 0) FROM change_prices) AS value30_ago,
             (SELECT COALESCE(SUM(CASE WHEN qty30 <> 0 AND history30 IS NOT NULL AND current_history IS NOT NULL
                                      THEN qty30 * current_history ELSE 0 END), 0) FROM change_prices) AS value30_now
      FROM owned
    ",
        card_key = crate::card_cache::card_key_sql("cc"),
    )
});

/// topValuableQuery from stats.js.
pub(crate) const TOP_VALUABLE_SQL: &str = r"
      SELECT
        c.id AS entry_id,
        c.quantity, c.condition, c.printing, c.language, c.purchase_price, c.is_trade, c.is_proxy,
        cc.id as card_id, cc.name, cc.printed_name, cc.rarity, cc.set_name, cc.set_id, cc.number, cc.image_url,
        cc.supertype, cc.subtypes, cc.types, cc.cmc, cc.color_identity, cc.price_trend,
        cc.price_normal, cc.price_holofoil, cc.price_estimated
      FROM collection c
      JOIN card_cache cc ON c.card_id = cc.id
      WHERE c.user_id = ?
      ORDER BY CASE
        WHEN COALESCE(c.is_proxy, 0) = 1 THEN 0
        WHEN c.printing = 'Holofoil' AND cc.price_holofoil IS NOT NULL AND cc.price_holofoil > 0 THEN cc.price_holofoil
        WHEN c.printing = 'Normal' AND cc.price_normal IS NOT NULL AND cc.price_normal > 0 THEN cc.price_normal
        ELSE cc.price_trend
      END DESC
      LIMIT 6
    ";

/// recentRows query from stats.js.
pub(crate) const RECENT_ADDED_SQL: &str = r"
      SELECT c.id AS entry_id,
             c.quantity, c.condition, c.printing, c.language, c.added_at, c.is_trade, c.is_proxy,
             cc.id as card_id, cc.name, cc.printed_name, cc.rarity, cc.set_name, cc.set_id, cc.number, cc.image_url,
             cc.supertype, cc.subtypes, cc.types, cc.cmc, cc.color_identity,
             cc.price_trend, cc.price_normal, cc.price_holofoil, cc.price_estimated
      FROM collection c
      JOIN card_cache cc ON c.card_id = cc.id
      WHERE c.user_id = ?
      ORDER BY c.added_at DESC
      LIMIT 6
    ";

/// Deck tile rows from stats.js.
pub(crate) const DECK_ROWS_SQL: &str = r"SELECT id, checked_out FROM decks WHERE user_id = ?";

/// `OWNERSHIP_SQL` from `utils/deckOwnership.js`.
pub(crate) const OWNERSHIP_SQL: &str = r#"
  WITH need AS (
    SELECT
      dc.deck_id,
      LOWER(TRIM(COALESCE(cc.name, ''))) AS card_key,
      SUM(dc.quantity) AS need_qty,
      MAX(((LOWER(COALESCE(cc.supertype, '')) = 'land' OR INSTR(LOWER(COALESCE(cc.subtypes, '')), '"land"') > 0) AND (LOWER(TRIM(COALESCE(cc.name, ''))) IN ('plains', 'island', 'swamp', 'mountain', 'forest', 'wastes') OR INSTR(LOWER(COALESCE(cc.subtypes, '')), '"basic"') > 0))) AS is_basic
    FROM deck_cards dc
    JOIN decks d ON d.id = dc.deck_id
    JOIN card_cache cc ON cc.id = dc.card_id
    WHERE d.user_id = ? AND dc.quantity > 0
    GROUP BY dc.deck_id, LOWER(TRIM(COALESCE(cc.name, '')))
  ),
  owned AS (
    SELECT LOWER(TRIM(COALESCE(occ.name, ''))) AS card_key, SUM(o.quantity) AS owned_qty
    -- Only keys some deck needs; card_cache first so collection is probed by
    -- idx_collection_card_user instead of aggregated whole.
    FROM card_cache occ
    CROSS JOIN collection o
    WHERE o.card_id = occ.id AND o.user_id = ? AND o.quantity > 0
      AND LOWER(TRIM(COALESCE(occ.name, ''))) IN (SELECT card_key FROM need)
    GROUP BY LOWER(TRIM(COALESCE(occ.name, '')))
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
"#;
