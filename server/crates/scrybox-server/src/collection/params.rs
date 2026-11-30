//! Query parsing (mirrors express `req.query` handling for this route) and
//! the exact SQL text the Node port runs.

// ---------------------------------------------------------------------------
// Query parsing (mirrors express req.query handling for this route)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CollectionParams {
    // Fields and shape helpers are pub(crate): the build/cache/refresher
    // layers (and their tests) consume them; the route only ever constructs
    // via parse_params.
    pub(crate) user_id: i64,
    /// `req.query.is_trade !== undefined` + the 'true'/'1' coercion.
    pub(crate) is_trade: Option<i64>,
    /// `if (req.query.card_id)` — only when present and non-empty.
    pub(crate) card_id: Option<String>,
    pub(crate) paginated: bool,
    pub(crate) limit: i64,
    pub(crate) offset: i64,
    pub(crate) alloc: bool,
    pub(crate) count_zero: bool,
    /// Raw (percent-encoded) query string, as the client sent it — hashed for
    /// the `ETag` exactly like Node hashes `req.originalUrl`.
    pub(crate) qs: String,
}

/// JS `parseInt(x, 10)`: leading whitespace, optional sign, ASCII digits,
/// stop at the first non-digit; None for NaN. Shared implementation lives in
/// `crate::util` (iter-41 consolidation).
pub(crate) use crate::util::js_parse_int;

pub fn parse_params(user_id: i64, raw_query: Option<&str>) -> CollectionParams {
    let pairs: Vec<(String, String)> = raw_query
        .map(|q| form_urlencoded::parse(q.as_bytes()).into_owned().collect())
        .unwrap_or_default();
    let first = |k: &str| pairs.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.clone());

    let is_trade = first("is_trade").map(|v| i64::from(v == "true" || v == "1"));
    let card_id = first("card_id").filter(|v| !v.is_empty());
    let paginated = pairs.iter().any(|(k, _)| k == "limit" || k == "offset");
    // Math.min(2000, Math.max(1, parseInt(limit,10) || 100))
    let limit_raw = first("limit").and_then(|v| js_parse_int(&v)).unwrap_or(0);
    let limit = if limit_raw == 0 { 100 } else { limit_raw }.clamp(1, 2000);
    // Math.max(0, parseInt(offset,10) || 0)
    let offset = first("offset")
        .and_then(|v| js_parse_int(&v))
        .unwrap_or(0)
        .max(0);
    let alloc = first("include_allocation").as_deref() == Some("1");
    let count_zero = first("count").as_deref() == Some("0");
    let qs = raw_query.unwrap_or("").to_string();
    CollectionParams {
        user_id,
        is_trade,
        card_id,
        paginated,
        limit,
        offset,
        alloc,
        count_zero,
        qs,
    }
}

impl CollectionParams {
    /// Shapes whose body embeds `checked_out_qty`: the full (unpaginated)
    /// shape always, the paginated shape only with `include_allocation=1`.
    /// These cache entries carry a second validity key
    /// (`deck_list_revision`) — review 2026-11-13 C1.
    pub(crate) fn needs_alloc(&self) -> bool {
        !self.paginated || self.alloc
    }

    pub(crate) fn cache_key(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}|{}|{}",
            self.user_id,
            self.is_trade.map_or('-'.to_string(), |v| v.to_string()),
            self.card_id.as_deref().unwrap_or(""),
            self.alloc,
            self.count_zero,
            self.paginated,
            self.limit,
            self.offset,
        )
    }
}

// ---------------------------------------------------------------------------
// Row building — parity-critical JSON shaping
// ---------------------------------------------------------------------------

/// The SELECT list, in Node's exact order (collection part).
const COLLECT_COLS: &[&str] = &[
    "entry_id",
    "card_id",
    "quantity",
    "condition",
    "printing",
    "language",
    "purchase_price",
    "added_at",
    "is_trade",
    "notes",
    "is_proxy",
];
/// The SELECT list, in Node's exact order (the `card_cache` part).
const CARD_COLS: &[&str] = &[
    "name",
    "printed_name",
    "supertype",
    "subtypes",
    "types",
    "cmc",
    "color_identity",
    "rarity",
    "set_id",
    "set_name",
    "number",
    "image_url",
    "price_trend",
    "price_normal",
    "price_holofoil",
    "price_currency",
    "price_source",
    "price_estimated",
    "tcgplayer_url",
    "cardmarket_url",
    "tcgplayer_product_id",
];
pub(crate) const ALL_COLS: &[&str] = &{
    let mut cols: [&str; COLLECT_COLS.len() + CARD_COLS.len()] =
        [""; COLLECT_COLS.len() + CARD_COLS.len()];
    let mut i = 0;
    while i < COLLECT_COLS.len() {
        cols[i] = COLLECT_COLS[i];
        i += 1;
    }
    let mut j = 0;
    while j < CARD_COLS.len() {
        cols[COLLECT_COLS.len() + j] = CARD_COLS[j];
        j += 1;
    }
    cols
};

pub(crate) const SELECT_BODY: &str = "
      SELECT
        c.id as entry_id,
        c.card_id,
        c.quantity,
        c.condition,
        c.printing,
        c.language,
        c.purchase_price,
        c.added_at,
        c.is_trade,
        c.notes,
        c.is_proxy,
        cc.name,
        -- The localized name for a non-English printing, so every view that
        -- renders a collection card can show it as the card actually reads.
        cc.printed_name,
        cc.supertype,
        cc.subtypes,
        cc.types,
        cc.cmc,
        cc.color_identity,
        cc.rarity,
        cc.set_id,
        cc.set_name,
        cc.number,
        cc.image_url,
        cc.price_trend,
        cc.price_normal,
        cc.price_holofoil,
        cc.price_currency,
        cc.price_source,
        cc.price_estimated,
        cc.tcgplayer_url,
        cc.cardmarket_url,
        cc.tcgplayer_product_id
      FROM collection c
      JOIN card_cache cc ON c.card_id = cc.id";

pub(crate) fn filter_clause(p: &CollectionParams) -> (String, Vec<rusqlite::types::Value>) {
    let mut sql = String::from("WHERE c.user_id = ?");
    let mut params = vec![rusqlite::types::Value::Integer(p.user_id)];
    if let Some(t) = p.is_trade {
        sql.push_str(" AND c.is_trade = ?");
        params.push(rusqlite::types::Value::Integer(t));
    }
    if let Some(cid) = &p.card_id {
        sql.push_str(" AND c.card_id = ?");
        params.push(rusqlite::types::Value::Text(cid.clone()));
    }
    (sql, params)
}
