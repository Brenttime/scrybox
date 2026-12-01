//! Rust ports of the two Scryfall background jobs (Lane B unit 1):
//! `fetchAndCacheSets` (set sync) and `updateCollectionPrices` (price
//! sweep) from `backend/src/scryfallApi.js`, plus the server.js timer
//! schedule. Gated by `RUST_JOBS=scryfall`; when a job is enabled here the
//! Node twin in the test container is disabled via
//! `SCRYBOX_DISABLE_SETS_REFRESH` / `SCRYBOX_DISABLE_PRICE_SWEEP` (`server.js`).

use std::collections::HashMap;

use rusqlite::{params, Connection};
use serde_json::{Map, Value};

use crate::card_cache::{
    cache_normalized_cards, cache_prepared_cards, mark_prices_swept, prepare_card, record_price,
    refresh_all_estimates, should_sweep_prices, PreparedCard, UNPRICED_SQL,
};
use crate::card_norm::{normalize_card, scryfall_uuid};
use crate::scryfall::{Scry, ScryEnv, ScryOpts};

/// Scryfall's bulk lookup takes at most 75 identifiers per request.
const COLLECTION_BATCH: usize = 75;

/// Node's `force` flag for the jobs: whether the freshness gate is honoured.
/// `From<bool>` keeps the bool call sites (CLI bin, integration tests)
/// compiling unchanged while the job internals speak the enum (SB011).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Force {
    /// Ignore the gate: sync/fetch even when already populated or recently swept.
    Always,
    /// Respect the gate: skip when sets exist / the sweep interval has not elapsed.
    IfStale,
}

/// FOLLOW-UP (review round 2): `From<bool>` is a temporary bridge for
/// callers outside this lane (CLI bin, integration tests pass bare bools,
/// e.g. `fetch_and_cache_sets(conn, &scry, true)`). Migrate them to
/// `Force::{Always, IfStale}` and delete this impl so SB011 holds at the
/// call sites too.
impl From<bool> for Force {
    fn from(v: bool) -> Self {
        if v {
            Force::Always
        } else {
            Force::IfStale
        }
    }
}

/// Whether this install runs every job family itself (Node-free image) or
/// leaves the Node-owned families to the Node twin. `From<bool>` keeps the
/// bool call sites compiling unchanged (SB011).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standalone {
    /// No Node upstream: `scryfall` implies oracle + sessions too.
    Yes,
    /// Pair mode: unlisted families stay with Node.
    No,
}

/// FOLLOW-UP (review round 2): same temporary `From<bool>` bridge as
/// [`Force`]; move the out-of-lane callers to `Standalone::{Yes, No}` and
/// delete this impl.
impl From<bool> for Standalone {
    fn from(v: bool) -> Self {
        if v {
            Standalone::Yes
        } else {
            Standalone::No
        }
    }
}

/// `fetchAndCacheSets(force)`: pull the Scryfall /sets list into the shared
/// `sets` table. Skips when already populated unless forced. Set ids carry
/// the `mtg-` prefix so a Scryfall code is unambiguous on the PK.
pub async fn fetch_and_cache_sets(
    conn: &Connection,
    scry: &Scry,
    force: impl Into<Force>,
) -> Result<usize, String> {
    if sets_fetch_skipped(conn, force.into())? {
        return Ok(0);
    }
    tracing::info!("Fetching sets from Scryfall...");
    let sets = fetch_sets_list(scry).await?;
    for s in &sets {
        upsert_set(conn, s)?;
    }
    tracing::info!("Cached {} MTG sets.", sets.len());
    Ok(sets.len())
}

/// The unforced skip gate of `fetchAndCacheSets`: true (logged) when the
/// `sets` table is already populated.
fn sets_fetch_skipped(conn: &Connection, force: Force) -> Result<bool, String> {
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM sets", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if force == Force::IfStale && count > 0 {
        tracing::info!("MTG sets already populated ({count} sets). Skipping fetch.");
        return Ok(true);
    }
    Ok(false)
}

/// The `data` array of the Scryfall /sets list (missing/non-array -> empty).
async fn fetch_sets_list(scry: &Scry) -> Result<Vec<Value>, String> {
    let resp = scry
        .get("/sets", &ScryOpts::default())
        .await
        .map_err(|e| e.to_string())?;
    Ok(resp
        .as_ref()
        .and_then(|v| v.get("data"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

/// One /sets row into the shared `sets` table (Node's INSERT OR REPLACE).
fn upsert_set(conn: &Connection, s: &Value) -> Result<(), String> {
    let g = |k: &str| s.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let count_num = s.get("card_count").and_then(Value::as_i64).unwrap_or(0);
    let code = g("code");
    conn.execute(
        "INSERT OR REPLACE INTO sets (id, name, series, printed_total, total, release_date, set_code, symbol_url, logo_url)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            format!("mtg-{code}"),
            g("name"),
            g("set_type"),
            count_num,
            count_num,
            g("released_at"),
            code,
            g("icon_svg_uri"),
            g("icon_svg_uri")
        ],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// A sweep row: the `card_id` being priced plus its identity columns.
#[derive(Debug, Clone)]
pub struct SweepRow {
    pub card_id: String,
    pub set_id: String,
    pub number: String,
    pub name: String,
}

const SWEEP_SQL: &str = r"
  WITH deck_card_keys AS (
    SELECT DISTINCT LOWER(TRIM(COALESCE(deck_cc.name, ''))) AS card_key
    FROM deck_cards dc
    JOIN card_cache deck_cc ON deck_cc.id = dc.card_id
    WHERE dc.quantity > 0
  )
  SELECT DISTINCT c.card_id, cc.set_id, cc.number, cc.name
  FROM collection c
  JOIN card_cache cc ON c.card_id = cc.id
  WHERE c.quantity > 0
  UNION
  SELECT DISTINCT cc.id AS card_id, cc.set_id, cc.number, cc.name
  FROM card_cache cc INDEXED BY idx_card_cache_logical_key
  JOIN deck_card_keys deck_key ON deck_key.card_key = LOWER(TRIM(COALESCE(cc.name, '')))
";

/// The sweep row set (exposed for tests; same query the job runs).
pub fn sweep_rows(conn: &Connection) -> rusqlite::Result<Vec<SweepRow>> {
    let mut stmt = conn.prepare(SWEEP_SQL)?;
    let rows = stmt.query_map([], |r| {
        Ok(SweepRow {
            card_id: r.get::<_, String>(0)?,
            set_id: r
                .get::<_, Option<String>>(1)
                .ok()
                .flatten()
                .unwrap_or_default(),
            number: r
                .get::<_, Option<String>>(2)
                .ok()
                .flatten()
                .unwrap_or_default(),
            name: r
                .get::<_, Option<String>>(3)
                .ok()
                .flatten()
                .unwrap_or_default(),
        })
    })?;
    rows.collect()
}

/// Outcome of a sweep, for logs and the DB-diff harness.
#[derive(Debug, Default)]
pub struct SweepOutcome {
    pub swept: bool,
    pub asked: usize,
    pub priced: usize,
    pub not_found: usize,
    pub estimates_changed: usize,
    pub floors_filled: usize,
}

/// `bulkFetchByIdentifier(rows)` — POST /cards/collection in batches of 75
/// against the REAL API (sidecar or not: only Scryfall carries live
/// `TCGplayer` prices). Match by `id:<uuid>`, `sn:<set>:<num>`, `n:<name>`
/// exactly like Node, so a row never lands on another printing's price.
async fn bulk_fetch_by_identifier(
    scry: &Scry,
    rows: &[SweepRow],
) -> Result<(Vec<PreparedCard>, Vec<(SweepRow, f64)>, usize), String> {
    // Gate D (iter-20): the Node twin accumulates every card's object for the
    // whole collection before writing. Rust pre-binds each chunk's rows into
    // their SQLite params (PreparedCard) and keeps only (row, price) per
    // pair, so the JSON trees die with their chunk instead of piling up to
    // ~259 MB peak at 20k cards (measured; tests/sweep_memory.rs).
    let mut cards: Vec<PreparedCard> = Vec::new();
    let mut pairs: Vec<(SweepRow, f64)> = Vec::new();
    let mut not_found = 0usize;
    for chunk in rows.chunks(COLLECTION_BATCH) {
        let resp = post_collection_chunk(scry, chunk).await?;
        let batch: &[Value] = response_items(resp.as_ref(), "data");
        let fresh: Vec<Map<String, Value>> = normalize_items(batch);
        // Pre-bind the cacheable cards NOW (Node filters price_source before
        // cacheNormalizedCards; the id filter lives in prepare_card) so this
        // chunk's trees are droppable once the pairing below has run.
        cards.extend(
            fresh
                .iter()
                .filter(|c| matches!(c.get("price_source"), Some(Value::String(_))))
                .filter_map(prepare_card),
        );
        pairs.extend(paired_rows(chunk, batch, &fresh));
        not_found += response_items(resp.as_ref(), "not_found").len();
    }
    Ok((cards, pairs, not_found))
}

/// POST one batch of ≤75 identifiers to /cards/collection (Node's
/// scryPostRetried default retries = 4: re-queue on 429, each retry lining
/// up behind the shared cooldown).
async fn post_collection_chunk(scry: &Scry, chunk: &[SweepRow]) -> Result<Option<Value>, String> {
    // Node's exact contract: identifiers are OBJECTS — {id} | {set,
    // collector_number} | {name}. Strings are rejected by the real API,
    // so the mock mirrors that too (see tests/mock_scryfall.rs).
    let identifiers: Vec<Value> = chunk.iter().map(collection_identifier).collect();
    scry.post_retried(
        "/cards/collection",
        Value::Object({
            let mut m = Map::new();
            m.insert("identifiers".into(), Value::Array(identifiers));
            m
        }),
        &ScryOpts {
            upstream: true,
            ..Default::default()
        },
        4,
    )
    .await
    .map_err(|e| e.to_string())
}

/// The one identifier object a sweep row asks with (uuid → set+number → name).
fn collection_identifier(r: &SweepRow) -> Value {
    if let Some(u) = scryfall_uuid(Some(&r.card_id)) {
        serde_json::json!({ "id": u })
    } else if !r.set_id.is_empty() && !r.number.is_empty() {
        serde_json::json!({ "set": r.set_id.to_lowercase(), "collector_number": r.number })
    } else {
        serde_json::json!({ "name": r.name })
    }
}

/// `resp[key]` when it is a JSON array, else empty.
fn response_items<'a>(resp: Option<&'a Value>, key: &str) -> &'a [Value] {
    resp.and_then(|v| v.get(key))
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// Normalize a response batch to owned card objects (Node's map step).
fn normalize_items(batch: &[Value]) -> Vec<Map<String, Value>> {
    batch
        .iter()
        .map(|raw| normalize_card(raw, None))
        .filter_map(|v| v.as_object().cloned())
        .collect()
}

/// Node's pairing: `byKey` is keyed from the REQUEST rows (`id:`/`sn:`/`n:`), and
/// each response card resolves its row through the same fallback chain —
/// `id:`, then `sn:` (norm set|number), then `n:` (norm name). Yields the
/// (`row`, `price_trend`) arguments Node hands to `recordPrice`.
fn paired_rows(
    chunk: &[SweepRow],
    batch: &[Value],
    fresh: &[Map<String, Value>],
) -> Vec<(SweepRow, f64)> {
    let mut by_key: Vec<(String, &SweepRow)> = Vec::new();
    for row in chunk {
        if let Some(u) = scryfall_uuid(Some(&row.card_id)) {
            by_key.push((format!("id:{}", u.to_lowercase()), row));
        }
        if !row.set_id.is_empty() && !row.number.is_empty() {
            by_key.push((
                format!(
                    "sn:{}|{}",
                    row.set_id.to_lowercase(),
                    row.number.to_lowercase()
                ),
                row,
            ));
        }
        by_key.push((format!("n:{}", row.name.to_lowercase()), row));
    }
    let mut pairs = Vec::new();
    for (raw, norm) in batch.iter().zip(fresh.iter()) {
        let key_id = raw
            .get("id")
            .and_then(Value::as_str)
            .map(|s| format!("id:{}", s.to_lowercase()));
        let key_sn = format!(
            "sn:{}|{}",
            norm.get("set_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase(),
            norm.get("number")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase()
        );
        let key_n = format!(
            "n:{}",
            norm.get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase()
        );
        let row = key_id
            .as_deref()
            .and_then(|k| by_key.iter().find(|(bk, _)| bk == k))
            .or_else(|| by_key.iter().find(|(bk, _)| bk == &key_sn))
            .or_else(|| by_key.iter().find(|(bk, _)| bk == &key_n))
            .map(|(_, row)| (*row).clone());
        if let Some(row) = row {
            // The recordPrice argument, extracted while the tree is
            // still alive (recordPrice itself rejects 0/NaN/non-finite).
            pairs.push((
                row,
                norm.get("price_trend")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
            ));
        }
    }
    pairs
}

/// `updateCollectionPrices(force)`: refresh every owned printing plus every
/// cached printing of a logical card used by a deck (deck minimums compare
/// alternate printings). The hourly tick asks UNFORCED — `should_sweep_prices`
/// decides from the admin's `price_refresh_days`.
pub async fn update_collection_prices(
    conn: &Connection,
    scry: &Scry,
    force: impl Into<Force>,
) -> Result<SweepOutcome, String> {
    update_collection_prices_chunked(
        conn,
        scry,
        force.into(),
        parse_sweep_chunk(&std::env::var("SCRYBOX_SWEEP_CHUNK").unwrap_or_default()),
    )
    .await
}

/// Write-transaction size for the price sweep (cj L3), from
/// `SCRYBOX_SWEEP_CHUNK`. Unset/0/garbage -> None: every write is its own
/// autocommit statement, Node's exact `recordPrice` shape (REVIEW
/// concurrency-jobs L3 — the row autocommits fire `stats_aux_revision`
/// through the `card_cache` triggers plus the `collection_read_revision`
/// bumps ~20k times per full sweep, churning every 250 ms cache tick).
/// A positive value runs the per-chunk WRITE phase (cachePreparedCards +
/// the recordPrice loop) inside one `BEGIN IMMEDIATE … COMMIT`, like Node's
/// `db.withTransaction`. Intermediate revision values then advance per
/// chunk instead of per row; the FINAL DB state is identical (verified by
/// the end-state DB-diff test). The default is deliberately None —
/// enabling this globally is an orchestrator decision, not a lane default.
pub fn parse_sweep_chunk(raw: &str) -> Option<usize> {
    match raw.trim().parse::<usize>() {
        Ok(0) | Err(_) => None,
        Ok(n) => Some(n),
    }
}

/// `update_collection_prices` with the write-transaction shape injected
/// (None = Node row-autocommit; Some(n) = one transaction per n writes).
/// The fetch leg — batch sizes, identifier shapes, retries — never changes.
pub async fn update_collection_prices_chunked(
    conn: &Connection,
    scry: &Scry,
    force: impl Into<Force>,
    write_tx_rows: Option<usize>,
) -> Result<SweepOutcome, String> {
    let cards = sweep_rows(conn).map_err(|e| e.to_string())?;
    if cards.is_empty() {
        return Ok(SweepOutcome::default());
    }
    if sweep_not_due(conn, force.into()) {
        return Ok(SweepOutcome::default());
    }
    tracing::info!(
        "Starting MTG price update for {} unique cards...",
        cards.len()
    );
    let (fresh, pairs, not_found) = fetch_sweep_data(scry, &cards).await?;
    write_sweep_phase(conn, &fresh, &pairs, write_tx_rows)?;
    mark_prices_swept(conn, "mtg").map_err(|e| e.to_string())?;
    tracing::info!(
        "MTG price update complete: {} priced, {not_found} not found on Scryfall.",
        pairs.len()
    );
    let outcome = refresh_price_estimates(conn, scry).await?;
    Ok(SweepOutcome {
        swept: true,
        asked: cards.len(),
        priced: pairs.len(),
        not_found,
        estimates_changed: outcome.estimates_changed,
        floors_filled: outcome.floors_filled,
    })
}

/// The unforced interval gate (shouldSweepPrices): true (logged) when the
/// last sweep is still within the admin's interval.
fn sweep_not_due(conn: &Connection, force: Force) -> bool {
    if force == Force::IfStale && !should_sweep_prices(conn, "mtg") {
        tracing::info!("Skipping MTG price update: already swept within the interval (Scryfall updates prices daily).");
        return true;
    }
    false
}

/// The fetch leg of the sweep; a failed bulk fetch is logged and propagated
/// exactly as before.
async fn fetch_sweep_data(
    scry: &Scry,
    cards: &[SweepRow],
) -> Result<(Vec<PreparedCard>, Vec<(SweepRow, f64)>, usize), String> {
    // Verified /cards/collection contract: { data, not_found }.
    bulk_fetch_by_identifier(scry, cards).await.map_err(|e| {
        tracing::error!("MTG price update failed: {e}");
        e
    })
}

/// The write leg, dispatching on the injected transaction shape.
fn write_sweep_phase(
    conn: &Connection,
    fresh: &[PreparedCard],
    pairs: &[(SweepRow, f64)],
    write_tx_rows: Option<usize>,
) -> Result<(), String> {
    if fresh.is_empty() && pairs.is_empty() {
        return Ok(());
    }
    match write_tx_rows {
        // Node twin, verbatim: one autocommit UPSERT for the whole set
        // (cachePreparedCards), then a per-row recordPrice autocommit.
        None => write_sweep_autocommits(conn, fresh, pairs),
        // cj L3: the same writes, grouped (see write_sweep_grouped).
        Some(n) => write_sweep_grouped(conn, fresh, pairs, n),
    }
}

/// Write phase, Node row-autocommit shape: one UPSERT batch, then a
/// per-row recordPrice autocommit.
fn write_sweep_autocommits(
    conn: &Connection,
    fresh: &[PreparedCard],
    pairs: &[(SweepRow, f64)],
) -> Result<(), String> {
    if !fresh.is_empty() {
        cache_prepared_cards(conn, fresh).map_err(|e| e.to_string())?;
    }
    for (row, price) in pairs {
        record_price(conn, &row.card_id, *price).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Write phase, cj L3 grouped shape. One BEGIN IMMEDIATE … COMMIT
/// (the `Node`-side `db.withTransaction` verb) per `write_tx_rows` priced rows:
/// the chunk's `card_cache` `UPSERT` rows + its `recordPrice` rows land
/// atomically, so ~20k row autocommits — each firing the
/// stats/collection revision triggers — collapse to ceil(n/chunk)
/// commits. Final DB state is identical to the autocommit path
/// (end-state DB-diff test); intermediate revision values advance per
/// chunk. A failed sub-chunk rolls back whole; committed prefix is
/// chunk-granular. recordPrice runs in pair order, cache writes in
/// data order per sub-chunk; cache-only cards (data rows that
/// paired to no sweep row) commit last, in one transaction.
fn write_sweep_grouped(
    conn: &Connection,
    fresh: &[PreparedCard],
    pairs: &[(SweepRow, f64)],
    n: usize,
) -> Result<(), String> {
    let mut by_idx: HashMap<&str, usize> = HashMap::with_capacity(fresh.len());
    for (i, p) in fresh.iter().enumerate() {
        by_idx.entry(p.id.as_str()).or_insert(i);
    }
    let mut written = vec![false; fresh.len()];
    for sub in pairs.chunks(n) {
        let mut group: Vec<usize> = Vec::with_capacity(sub.len());
        for (row, _) in sub {
            // Register each cacheable card once, at its first priced pair.
            let Some(idx) = by_idx.get(row.card_id.as_str()) else {
                continue;
            };
            if written[*idx] {
                continue;
            }
            written[*idx] = true;
            group.push(*idx);
        }
        commit_sub_chunk(conn, fresh, &group, sub)?;
    }
    let leftover: Vec<PreparedCard> = fresh
        .iter()
        .enumerate()
        .filter(|(i, _)| !written[*i])
        .map(|(_, p)| p.clone())
        .collect();
    if leftover.is_empty() {
        return Ok(());
    }
    conn.execute_batch("BEGIN IMMEDIATE TRANSACTION")
        .map_err(|e| e.to_string())?;
    if let Err(e) =
        cache_prepared_cards(conn, &leftover).and_then(|()| conn.execute_batch("COMMIT"))
    {
        rollback_or_log(conn);
        return Err(e.to_string());
    }
    Ok(())
}

/// One grouped sub-chunk: its cache UPSERTs + recordPrice rows inside a
/// single BEGIN IMMEDIATE … COMMIT, rolled back whole on any failure.
fn commit_sub_chunk(
    conn: &Connection,
    fresh: &[PreparedCard],
    group: &[usize],
    sub: &[(SweepRow, f64)],
) -> Result<(), String> {
    conn.execute_batch("BEGIN IMMEDIATE TRANSACTION")
        .map_err(|e| e.to_string())?;
    let writes = || -> rusqlite::Result<()> {
        if !group.is_empty() {
            let group: Vec<PreparedCard> = group.iter().map(|i| fresh[*i].clone()).collect();
            cache_prepared_cards(conn, &group)?;
        }
        for (row, price) in sub {
            record_price(conn, &row.card_id, *price)?;
        }
        Ok(())
    };
    if let Err(e) = writes().and_then(|()| conn.execute_batch("COMMIT")) {
        rollback_or_log(conn);
        return Err(e.to_string());
    }
    Ok(())
}

/// Best-effort ROLLBACK after a failed grouped write: the primary error is
/// what gets reported, but a rollback that ALSO fails is worth a log.
fn rollback_or_log(conn: &Connection) {
    if let Err(e) = conn.execute_batch("ROLLBACK") {
        tracing::warn!("price sweep: ROLLBACK after failed write transaction failed: {e}");
    }
}

/// `refreshPriceEstimates()`: fill floorless owned cards from the real API,
/// then re-estimate the whole cache.
pub async fn refresh_price_estimates(
    conn: &Connection,
    scry: &Scry,
) -> Result<SweepOutcome, String> {
    let floors_filled = fill_missing_floors(conn, scry).await?;
    let estimates_changed = refresh_all_estimates(conn).map_err(|e| e.to_string())?;
    tracing::info!("Price estimates: {floors_filled} cards looked up upstream, {estimates_changed} rows estimated.");
    Ok(SweepOutcome {
        estimates_changed,
        floors_filled,
        ..Default::default()
    })
}

/// `cardsMissingFloor(db, 150)`: printings the user holds that are unpriced
/// AND have no priced sibling cached.
fn cards_missing_floor(conn: &Connection, limit: i64) -> rusqlite::Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(&format!(
        r"WITH used AS (
             SELECT card_id FROM collection WHERE quantity > 0
             UNION SELECT card_id FROM deck_cards WHERE quantity > 0
             UNION SELECT card_id FROM list_cards WHERE quantity > 0
           )
           SELECT DISTINCT cc.oracle_id, LOWER(TRIM(COALESCE(cc.name, ''))) AS card_key
           FROM used JOIN card_cache cc ON cc.id = used.card_id
           WHERE cc.oracle_id IS NOT NULL AND {UNPRICED_SQL}
             AND COALESCE(cc.price_estimated, 0) = 0
           LIMIT ?1"
    ))?;
    let rows = stmt.query_map(params![limit], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    rows.collect()
}

/// Outcome of the paged `/cards/search` leg for one oracle id.
enum FloorLeg {
    /// Pages drained (or the 5-page cap reached): count the lookup.
    Completed,
    /// 404 — the oracle id is no longer known upstream.
    NotFound,
    /// Rate-limited or down: stop the whole sweep (Node breaks the outer loop).
    Stopped,
}

/// Page through every printing of one floorless card, caching price-carrying
/// ones as they arrive.
async fn fetch_oracle_printings(
    conn: &Connection,
    scry: &Scry,
    oid: &str,
    gap_ms: u64,
) -> Result<FloorLeg, String> {
    let mut url = format!(
        "/cards/search?q={}&unique=prints&include_extras=true",
        urlencode(&format!("oracleid:{oid}"))
    );
    let mut page = 0;
    while !url.is_empty() && page < 5 {
        if gap_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(gap_ms)).await;
        }
        match scry
            .get(
                &url,
                &ScryOpts {
                    upstream: true,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(resp) => {
                let raw_printings = resp
                    .as_ref()
                    .and_then(|v| v.get("data"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let cards: Vec<Map<String, Value>> = raw_printings
                    .iter()
                    .map(|raw| normalize_card(raw, None))
                    .filter_map(|v| v.as_object().cloned())
                    .filter(|c| matches!(c.get("price_source"), Some(Value::String(_))))
                    .collect();
                if !cards.is_empty() {
                    cache_normalized_cards(conn, &cards).map_err(|e| e.to_string())?;
                }
                let has_more = resp
                    .as_ref()
                    .and_then(|v| v.get("has_more"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                url = if has_more {
                    resp.as_ref()
                        .and_then(|v| v.get("next_page"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                } else {
                    String::new()
                };
            }
            Err(e) if e.is_status(404) => return Ok(FloorLeg::NotFound),
            Err(e) => {
                // Rate-limited or down: stop and let the next sweep pick
                // up the rest (Node breaks the whole loop, not the card).
                tracing::error!("price floor lookup stopped at {oid}: {e}");
                return Ok(FloorLeg::Stopped);
            }
        }
        page += 1;
    }
    Ok(FloorLeg::Completed)
}

/// `fillMissingFloors`: pull every printing of each floorless card from the
/// real API (sidecar serves no prices), cache, then estimate. Paced by the
/// shared queue; 1500 ms between lookups like Node's `gapMs`. Remembered per
/// process (`askedOracle`) so a never-priced card is not re-asked per sweep.
async fn fill_missing_floors(conn: &Connection, scry: &Scry) -> Result<usize, String> {
    let missing: Vec<(String, String)> = cards_missing_floor(conn, 150)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|(oid, _)| !Scry::asked_oracle_taken(oid))
        .collect();
    if missing.is_empty() {
        return Ok(0);
    }
    let mut asked = 0usize;
    let gap_ms = if scry.env().local { 0u64 } else { 1500 };
    for (oid, _key) in &missing {
        match fetch_oracle_printings(conn, scry, oid, gap_ms).await? {
            FloorLeg::Completed => {
                asked += 1;
                Scry::mark_asked_oracle(oid);
            }
            FloorLeg::NotFound => Scry::mark_asked_oracle(oid),
            FloorLeg::Stopped => return Ok(asked),
        }
    }
    let keys: Vec<String> = missing.iter().map(|(_, k)| k.clone()).collect();
    crate::card_cache::estimate_keys(conn, &keys).map_err(|e| e.to_string())
}

/// Minimal percent-encoding for the Scryfall query parameter.
fn urlencode(s: &str) -> String {
    const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::new();
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char);
            }
            _ => {
                out.push('%');
                out.push(HEX_UPPER[(b >> 4) as usize] as char);
                out.push(HEX_UPPER[(b & 0xF) as usize] as char);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Scheduler (server.js timer twin). Started from main only when
// RUST_JOBS=scryfall; Node's twin timers are disabled via the
// SCRYBOX_DISABLE_* env flags in the test container.
// ---------------------------------------------------------------------------

/// Spawn the job timers: weekly sets refresh, hourly (gated) price sweep,
/// and the boot catch-up 30 s after start. `db_path` is the same
/// `SCRYBOX_DB_PATH` copy the routes read. The jobs hold a rusqlite
/// Connection across awaits (Scryfall fetches in the middle of a write
/// transaction sequence), so they live on a dedicated thread with a
/// current-thread runtime + `LocalSet` — the future is !Send by design and
/// never crosses threads.
pub fn start_job_timers(db_path: std::path::PathBuf, memo: crate::sets::ScryfallSetsMemo) {
    start_job_timers_with(
        db_path,
        memo,
        JobSet {
            scryfall: true,
            oracle: false,
            sessions: false,
        },
    );
}

/// Which job families the jobs thread runs. `scryfall` = sets + prices
/// (`RUST_JOBS=scryfall`); `oracle` = `oracleTags.startOracleTagsService` +
/// the boot catch-up's runMaintenance leg; `sessions` = server.js's daily
/// `PRAGMA optimize` + expired-session purge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobSet {
    pub scryfall: bool,
    pub oracle: bool,
    pub sessions: bool,
}

impl JobSet {
    /// Parse `RUST_JOBS` (comma list). Explicit tokens: `scryfall`,
    /// `oracle`, `sessions`, `all`. Node-free (`Standalone::Yes`, empty
    /// `SCRYBOX_NODE_UPSTREAM`) installs have no Node left to run oracle tags
    /// or the session purge, so `scryfall` there implies both — the
    /// Dockerfile.rust image sets only `RUST_JOBS=scryfall`. In pair mode
    /// (Node upstream present) they stay with Node unless named.
    pub fn parse(raw: &str, standalone: impl Into<Standalone>) -> Self {
        let standalone = standalone.into() == Standalone::Yes;
        let has = |t: &str| raw.split(',').any(|s| s.trim() == t || s.trim() == "all");
        let scryfall = has("scryfall");
        JobSet {
            scryfall,
            oracle: has("oracle") || (standalone && scryfall),
            sessions: has("sessions") || (standalone && scryfall),
        }
    }
    pub fn any(self) -> bool {
        self.scryfall || self.oracle || self.sessions
    }
}

/// `SCRYBOX_JOB_INTERVAL_SCALE` (float, default 1): multiplies every jobs-
/// thread delay/interval (30 s boot catch-up, hourly, daily, weekly). Ops/
/// test knob only — Node has no equivalent; unset keeps Node's schedule.
pub fn interval_scale() -> f64 {
    std::env::var("SCRYBOX_JOB_INTERVAL_SCALE")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(1.0)
}

fn scaled(secs: u64) -> std::time::Duration {
    std::time::Duration::from_secs_f64((secs as f64 * interval_scale()).max(0.001))
}

pub fn start_job_timers_with(
    db_path: std::path::PathBuf,
    memo: crate::sets::ScryfallSetsMemo,
    jobs: JobSet,
) {
    // A thread-spawn or runtime-build failure is an OS resource exhaustion
    // at boot; aborting the whole server (the old .expect) is worse than
    // running job-less with a loud error (no panicking in production, SB002).
    let spawned = std::thread::Builder::new()
        .name("scry-jobs".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    tracing::error!(
                        "scry-jobs: could not build the jobs runtime — jobs disabled: {e}"
                    );
                    return;
                }
            };
            let local = tokio::task::LocalSet::new();
            // REVIEW concurrency-jobs L4: boot_catchup and hourly_loop share
            // one running flag — a sweep longer than an hour (floor fills on
            // a slow network exceed 225 s easily) can no longer overlap its
            // successor tick.
            let sweeping = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let maint = std::rc::Rc::new(tokio::sync::Mutex::new(()));
            if jobs.scryfall {
                local.spawn_local(boot_sets_sync(db_path.clone()));
                local.spawn_local(weekly_loop(db_path.clone(), memo));
                local.spawn_local(hourly_loop(
                    db_path.clone(),
                    std::sync::Arc::clone(&sweeping),
                ));
            }
            if jobs.oracle {
                local.spawn_local(oracle_loop(db_path.clone(), std::rc::Rc::clone(&maint)));
            }
            if jobs.sessions {
                local.spawn_local(sessions_loop(db_path.clone()));
            }
            if jobs.scryfall || jobs.oracle {
                local.spawn_local(boot_catchup(db_path, sweeping, jobs, maint));
            }
            rt.block_on(local);
        });
    if let Err(e) = spawned {
        tracing::error!("scry-jobs: could not spawn the jobs thread — jobs disabled: {e}");
    }
}

/// oracleTags.runMaintenance de-dup: a call while one is running waits for
/// it and returns (Node hands back the in-flight promise) instead of
/// running a second pass.
async fn oracle_maintenance(db: &std::path::Path, maint: &tokio::sync::Mutex<()>) {
    let Ok(_running) = maint.try_lock() else {
        // Someone is mid-maintenance: wait for it, then return.
        let _in_flight = maint.lock().await;
        return;
    };
    let scry = Scry::new(ScryEnv::from_env());
    let http = crate::oracle_tags::BulkHttp::from_scry(&scry);
    match open_conn(db) {
        Ok(conn) => {
            crate::oracle_tags::run_maintenance(&conn, &http, &scry).await;
        }
        Err(e) => tracing::error!("Oracle Tags maintenance: db open failed: {e}"),
    }
}

/// `startOracleTagsService`: first run `START_DELAY` (30 s), then hourly.
async fn oracle_loop(db: std::path::PathBuf, maint: std::rc::Rc<tokio::sync::Mutex<()>>) {
    tokio::time::sleep(scaled(crate::oracle_tags::START_DELAY_MS / 1000)).await;
    oracle_maintenance(&db, &maint).await;
    loop {
        tokio::time::sleep(scaled(crate::oracle_tags::MAINTENANCE_POLL_MS / 1000)).await;
        oracle_maintenance(&db, &maint).await;
    }
}

/// server.js daily timer: `PRAGMA optimize` + purge expired sessions.
pub fn purge_sessions(conn: &Connection) -> rusqlite::Result<usize> {
    // Best-effort Node-twin hint: a failing PRAGMA must not fail the purge.
    conn.execute_batch("PRAGMA optimize").ok();
    conn.execute(
        "DELETE FROM sessions WHERE expires_at <= DATETIME('now')",
        [],
    )
}

async fn sessions_loop(db: std::path::PathBuf) {
    loop {
        tokio::time::sleep(scaled(24 * 3600)).await;
        match open_conn(&db).and_then(|c| purge_sessions(&c).map_err(|e| e.to_string())) {
            Ok(n) => tracing::info!("Session purge: {n} expired sessions removed."),
            Err(e) => tracing::error!("Failed to purge expired sessions: {e}"),
        }
    }
}

/// Sweep-overlap guard (REVIEW concurrency-jobs L4). `swap` gives exactly
/// one winner; the Drop reset makes an early return or a panic inside the
/// sweep safe (the jobs thread never aborts mid-sweep, but Drop is free).
struct SweepGuard(std::sync::Arc<std::sync::atomic::AtomicBool>);
impl Drop for SweepGuard {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

fn try_begin_sweep(sweeping: &std::sync::Arc<std::sync::atomic::AtomicBool>) -> Option<SweepGuard> {
    if sweeping.swap(true, std::sync::atomic::Ordering::SeqCst) {
        None
    } else {
        Some(SweepGuard(std::sync::Arc::clone(sweeping)))
    }
}

fn open_conn(db: &std::path::Path) -> Result<Connection, String> {
    let conn = Connection::open(db).map_err(|e| e.to_string())?;
    conn.busy_timeout(std::time::Duration::from_millis(5000))
        .map_err(|e| e.to_string())?;
    Ok(conn)
}

/// Node's startup `await fetchAndCacheSets()` (unforced): a fresh install
/// gets its sets without waiting for the weekly tick. Node paid this before
/// listen; here it is a scheduled job so bind never waits on Scryfall.
async fn boot_sets_sync(db: std::path::PathBuf) {
    let scry = Scry::new(ScryEnv::from_env());
    match open_conn(&db) {
        Ok(conn) => {
            if let Err(e) = fetch_and_cache_sets(&conn, &scry, false).await {
                tracing::error!("Boot sets sync failed: {e}");
            }
        }
        Err(e) => tracing::error!("Boot sets sync: db open failed: {e}"),
    }
}

async fn weekly_loop(db: std::path::PathBuf, memo: crate::sets::ScryfallSetsMemo) {
    // Weekly sets refresh (picks up newly released sets) + the
    // autoUpdateCatalogs twin (Lane B unit 6c: one behind-catalog build kick
    // per tick; the Node weekly timer is switched off for this leg with
    // CATALOG_AUTO_UPDATE=0 on the test container). The Scryfall-sets memo
    // is AppState's, not a fresh per-tick Mutex (REVIEW concurrency-jobs L4:
    // a new memo dropped the cache and cost an extra upstream fetch).
    loop {
        tokio::time::sleep(scaled(7 * 24 * 3600)).await;
        let scry = Scry::new(ScryEnv::from_env());
        match open_conn(&db) {
            Ok(conn) => {
                if let Err(e) = fetch_and_cache_sets(&conn, &scry, true).await {
                    tracing::error!("Weekly sets refresh failed: {e}");
                }
            }
            Err(e) => tracing::error!("Weekly sets refresh: db open failed: {e}"),
        }
        crate::catalog_build::auto_update_tick(
            &db,
            std::sync::Arc::new(Scry::new(ScryEnv::from_env())),
            std::sync::Arc::clone(&memo),
        );
    }
}

async fn sweep_once(
    db: &std::path::Path,
    force: Force,
    sweeping: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    // L4 overlap guard: a tick that finds the previous sweep still running
    // is skipped (logged), never queued.
    let Some(_guard) = try_begin_sweep(sweeping) else {
        tracing::info!("Price sweep tick skipped: previous sweep still running");
        return;
    };
    run_price_sweep(db, force).await;
}

/// Open the jobs DB and run one price sweep (forced or gated), logging
/// failures without aborting the tick.
async fn run_price_sweep(db: &std::path::Path, force: Force) {
    let scry = Scry::new(ScryEnv::from_env());
    match open_conn(db) {
        Ok(conn) => {
            if let Err(e) = update_collection_prices(&conn, &scry, force).await {
                tracing::error!("MTG price update failed: {e}");
            }
        }
        Err(e) => tracing::error!("MTG price update: db open failed: {e}"),
    }
}

async fn hourly_loop(
    db: std::path::PathBuf,
    sweeping: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    // Hourly price sweep tick, NOT forced: shouldSweepPrices decides from the
    // admin's price_refresh_days (the daily timer this replaced made that
    // setting dead code — server.js comment, ported verbatim).
    loop {
        tokio::time::sleep(scaled(3600)).await;
        sweep_once(&db, Force::IfStale, &sweeping).await;
        // server.js: `.finally(() => oracleTags.checkpointWal())`.
        if let Ok(c) = open_conn(&db) {
            crate::oracle_tags::checkpoint_wal(&c);
        }
    }
}

/// server.js boot catch-up price leg: `await updateCollectionPrices()`
/// (unforced) then `await refreshPriceEstimates()` — the estimates run even
/// when the sweep is not due, so a restart re-derives estimates/floors for
/// rows cached since the last sweep. When the sweep did run, its own tail
/// already refreshed estimates; the second Node call is skipped here (it is
/// idempotent and would only repeat floor-fill lookups).
pub async fn boot_price_catchup(
    conn: &Connection,
    scry: &Scry,
) -> Result<(SweepOutcome, Option<SweepOutcome>), String> {
    let sweep = update_collection_prices(conn, scry, false).await?;
    let est = if sweep.swept {
        None
    } else {
        Some(refresh_price_estimates(conn, scry).await?)
    };
    Ok((sweep, est))
}

async fn boot_catchup(
    db: std::path::PathBuf,
    sweeping: std::sync::Arc<std::sync::atomic::AtomicBool>,
    jobs: JobSet,
    maint: std::rc::Rc<tokio::sync::Mutex<()>>,
) {
    // server.js boot catch-up, 30 s in: oracleTags.runMaintenance (de-duped
    // with the service's own startup run), then the UNFORCED price sweep
    // (+ price estimates, inside update_collection_prices), then a WAL
    // checkpoint.
    tokio::time::sleep(scaled(30)).await;
    if jobs.oracle {
        oracle_maintenance(&db, &maint).await;
    }
    if jobs.scryfall {
        if let Some(_guard) = try_begin_sweep(&sweeping) {
            run_boot_price_catchup(&db).await;
        }
    }
    if let Ok(c) = open_conn(&db) {
        crate::oracle_tags::checkpoint_wal(&c);
    }
}

/// Open the jobs DB and run the boot catch-up price leg, logging failures
/// without aborting the catch-up.
async fn run_boot_price_catchup(db: &std::path::Path) {
    let scry = Scry::new(ScryEnv::from_env());
    match open_conn(db) {
        Ok(conn) => {
            if let Err(e) = boot_price_catchup(&conn, &scry).await {
                tracing::error!("MTG boot price catch-up failed: {e}");
            }
        }
        Err(e) => tracing::error!("MTG boot price catch-up: db open failed: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_sweep_chunk, try_begin_sweep};
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    #[test]
    fn sweep_chunk_env_parses_to_node_parity_default() {
        // Unset/empty/0/garbage => None: per-row autocommit, Node's exact
        // recordPrice shape. The chunked write path is strictly opt-in.
        for raw in ["", "   ", "0", "abc", "-1", "1e3", "4.0"] {
            assert_eq!(parse_sweep_chunk(raw), None, "SCRYBOX_SWEEP_CHUNK={raw:?}");
        }
        assert_eq!(parse_sweep_chunk(" 7 "), Some(7));
        assert_eq!(
            parse_sweep_chunk("1"),
            Some(1),
            "1 = one transaction per write"
        );
        assert_eq!(parse_sweep_chunk("500"), Some(500));
    }

    #[test]
    fn sweep_guard_serializes_ticks() {
        let flag = Arc::new(AtomicBool::new(false));
        let first = try_begin_sweep(&flag).expect("idle sweep acquires");
        assert!(
            try_begin_sweep(&flag).is_none(),
            "overlap tick is refused while running"
        );
        assert!(
            try_begin_sweep(&flag).is_none(),
            "refusal is stable until release"
        );
        drop(first);
        assert!(
            try_begin_sweep(&flag).is_some(),
            "release re-opens the gate"
        );
    }

    #[test]
    fn sweep_guard_resets_even_on_forget() {
        // A leaked guard (panic-unwind path on the jobs thread) would wedge
        // the flag; Drop must fire on unwind too — assert via catch_unwind.
        let flag = Arc::new(AtomicBool::new(false));
        let unwound = std::panic::catch_unwind(|| {
            let _g = try_begin_sweep(&flag).unwrap();
            panic!("sweep blew up mid-flight");
        });
        assert!(
            unwound.is_err(),
            "the simulated mid-sweep panic must unwind"
        );
        assert!(try_begin_sweep(&flag).is_some(), "unwind released the gate");
    }
}
