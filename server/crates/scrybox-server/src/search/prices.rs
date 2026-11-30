use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;

use serde_json::{Map, Value};

use crate::collection::truthy;
use crate::db::DbPool;
use crate::poison::LockExt;
use crate::sidecar;
use crate::util::now_ms;
use crate::AppState;

use super::live::card_id_of;
use super::sql::row_to_object;
// ---------------------------------------------------------------------------
// mergeSearchPrices (utils/searchPrices.js) — the scope=internet route leg.
// The sidecar answers price-less; fill each price-less printing from
// card_cache (the last real quote), and only for printings never priced ask
// the REAL Scryfall API through bulkFetchByIdentifier({upstream: true}).
// ---------------------------------------------------------------------------

pub(super) const PRICE_FIELDS: [&str; 7] = [
    "price_trend",
    "price_normal",
    "price_holofoil",
    "price_etched",
    "price_currency",
    "price_source",
    "price_estimated",
];
pub(super) const PRICE_UPSTREAM_CAP: usize = 150;
/// A cached row can carry `price_source` with no number (quoted before the
/// market had one). Still "never priced" — but don't re-ask every page view.
pub(super) const EMPTY_RETRY_MS: i64 = 6 * 60 * 60 * 1000;
/// How long a search page may wait for upstream quotes before it is
/// returned with what `card_cache` had; the fetch keeps running for next time.
pub(super) const UPSTREAM_WAIT_MS: u64 = 1500;

pub(super) fn empty_checked_at() -> &'static Mutex<HashMap<String, i64>> {
    static M: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `Number(v) > 0` for the price fields (null/undefined → 0/NaN → false).
pub(super) fn num_gt0(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f > 0.0),
        Some(Value::String(s)) => sidecar::js_parse_float(s).is_some_and(|f| f > 0.0),
        _ => false,
    }
}

/// `hasQuote`: an estimate (a sibling's quote) is not this printing's quote.
pub(super) fn has_quote(r: &Map<String, Value>) -> bool {
    let est_truthy = match r.get("price_estimated") {
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => sidecar::js_parse_float(s).is_some_and(|f| f != 0.0),
        _ => false,
    };
    let some_quote = ["price_normal", "price_holofoil", "price_etched"]
        .iter()
        .any(|k| num_gt0(r.get(*k)));
    !est_truthy && (some_quote || num_gt0(r.get("price_trend")))
}

/// `copyPrices`: `if (src[f] !== undefined)` over the seven price fields.
/// Driver rows carry all seven (NULL → null, which JS copies too).
pub(super) fn copy_prices(target: &mut Map<String, Value>, src: &Map<String, Value>) {
    for f in PRICE_FIELDS {
        if let Some(v) = src.get(f) {
            target.insert(f.to_string(), v.clone());
        }
    }
}

/// `need = cards.filter(c => c && c.id && c.price_source == null)` —
/// `== null` covers both absent and JSON null.
fn price_less_cards(cards: &[Value]) -> Vec<(usize, String)> {
    cards
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let m = c.as_object()?;
            let id = m.get("id").filter(|v| truthy(v))?;
            let ps_absent = matches!(m.get("price_source"), None | Some(Value::Null));
            if ps_absent {
                Some((i, crate::precons::js_string(id)))
            } else {
                None
            }
        })
        .collect()
}

/// `[...new Set(need.map(c => c.id))]` — first-seen order.
fn unique_ids(need_ids: &[(usize, String)]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for (_, id) in need_ids {
        if seen.insert(id.clone()) {
            ids.push(id.clone());
        }
    }
    ids
}

/// The single `card_cache` pass over `ids` (all seven price fields at once).
/// `None` is the connection/prepare/query failure: the page is returned
/// exactly as the sidecar answered it, with no upstream leg either.
async fn cached_price_rows(pool: &Arc<DbPool>, ids: &[String]) -> Option<Vec<Map<String, Value>>> {
    let Ok(conn) = pool.get_async().await else {
        return None;
    };
    let placeholders = vec!["?"; ids.len()].join(",");
    let sql = format!(
        "SELECT id, {} FROM card_cache WHERE id IN ({placeholders}) AND price_source IS NOT NULL",
        PRICE_FIELDS.join(", ")
    );
    let Ok(mut stmt) = conn.prepare_cached(&sql) else {
        return None;
    };
    let Ok(mut qres) = stmt.query(rusqlite::params_from_iter(
        ids.iter().map(|s| rusqlite::types::Value::Text(s.clone())),
    )) else {
        return None;
    };
    let mut out: Vec<Map<String, Value>> = Vec::new();
    while let Ok(Some(row)) = qres.next() {
        if let Ok(m) = row_to_object(row) {
            out.push(m);
        }
    }
    Some(out)
}

/// Merge the cached rows into the price-less printings and report which card
/// indices still need the upstream leg (never priced, or priced-but-empty
/// past the empty-retry window).
fn merge_cached_rows(
    cards: &mut [Value],
    need_ids: &[(usize, String)],
    rows: Vec<Map<String, Value>>,
    now: i64,
) -> Vec<usize> {
    let by_id: HashMap<String, Map<String, Value>> =
        rows.into_iter().map(|r| (card_id_of(&r), r)).collect();
    let mut missing_idx: Vec<usize> = Vec::new();
    for (i, id) in need_ids {
        if let Some(r) = by_id.get(id) {
            if has_quote(r) {
                if let Some(m) = cards[*i].as_object_mut() {
                    copy_prices(m, r);
                }
                continue;
            }
            // Show the empty quote unless upstream has a real one.
            if let Some(m) = cards[*i].as_object_mut() {
                copy_prices(m, r);
            }
            if empty_checked_recently(id, now) {
                continue;
            }
        }
        missing_idx.push(*i);
    }
    missing_idx
}

/// The empty-retry window: an id whose upstream quote came back empty is not
/// re-asked until `EMPTY_RETRY_MS` has passed.
fn empty_checked_recently(id: &str, now: i64) -> bool {
    let checked = empty_checked_at().guard().get(id).copied();
    checked.is_some_and(|checked| now - checked < EMPTY_RETRY_MS)
}

/// `[...new Map(missing.map(c => [c.id, c])).values()].slice(0, 150)`
/// — last entry wins per id, then cap.
fn dedup_missing(need_ids: &[(usize, String)], missing_idx: &[usize]) -> Vec<(String, usize)> {
    let mut uniq: Vec<(String, usize)> = Vec::new();
    for i in missing_idx {
        // let-else: missing_idx entries always come from need_ids above, so
        // the find hits; the guard keeps the panic edge out of the hot path
        // (errors-maint L1).
        let Some(id) = need_ids
            .iter()
            .find(|(mi, _)| mi == i)
            .map(|(_, id)| id.clone())
        else {
            continue;
        };
        match uniq.iter().position(|(u, _)| *u == id) {
            Some(pos) => uniq[pos].1 = *i,
            None => uniq.push((id, *i)),
        }
    }
    uniq.truncate(PRICE_UPSTREAM_CAP);
    uniq
}

/// The fire-and-forget upstream leg: ask the REAL Scryfall API
/// (`{upstream: true}` — the sidecar has no market data of its own), remember
/// the ids that came back empty, warm `card_cache`, and hand back the priced
/// rows so a waiting page can merge them too. `None` is the fetch failure
/// (the detached task stops; the page keeps what `card_cache` gave it).
fn spawn_upstream_quotes(
    st: &AppState,
    uniq: Vec<(String, usize)>,
    bulk_rows: Vec<Map<String, Value>>,
    now: i64,
) -> tokio::task::JoinHandle<Option<Vec<Map<String, Value>>>> {
    let st_bg = st.clone();
    let uniq_bg = uniq;
    tokio::spawn(async move {
        let out = crate::precons::bulk_fetch_by_identifier_opts(
            &st_bg,
            &bulk_rows,
            &crate::scryfall::ScryOpts {
                upstream: true,
                breaker: false,
            },
        )
        .await
        .ok()?;
        let priced: Vec<Map<String, Value>> = out
            .cards
            .into_iter()
            .filter_map(|v| v.as_object().cloned())
            .filter(|f| !matches!(f.get("price_source"), None | Some(Value::Null)) && has_quote(f))
            .collect();
        let priced_ids: HashSet<String> = priced.iter().map(card_id_of).collect();
        {
            let mut m = empty_checked_at().guard();
            for (id, _) in &uniq_bg {
                if !priced_ids.contains(id) {
                    m.insert(id.clone(), now);
                }
            }
        }
        if !priced.is_empty() {
            warm_price_cache(&st_bg, &priced).await;
        }
        Some(priced)
    })
}

/// Persist upstream quotes through the shared `card_cache` writer on the
/// blocking pool. A failed write (or a panicked blocking task) only costs the
/// next page view its cache hit, so both are logged and dropped.
async fn warm_price_cache(st: &AppState, priced: &[Map<String, Value>]) {
    let pool_bg = st.db.clone();
    let maps = priced.to_vec();
    if let Err(e) = tokio::task::spawn_blocking(move || {
        let Some(pool_bg) = pool_bg else { return };
        let Ok(conn) = pool_bg.get() else { return };
        if let Err(e) = crate::card_cache::cache_normalized_cards(&conn, &maps) {
            tracing::error!("search price cache write failed: {e}");
        }
    })
    .await
    {
        tracing::error!("search price cache write task failed: {e}");
    }
}

/// Merge the upstream quotes into the still-missing cards (what a page that
/// stayed within `UPSTREAM_WAIT_MS` shows).
fn merge_upstream_quotes(
    cards: &mut [Value],
    need_ids: &[(usize, String)],
    missing_idx: &[usize],
    priced: Vec<Map<String, Value>>,
) {
    let fresh_by_id: HashMap<String, Map<String, Value>> =
        priced.into_iter().map(|f| (card_id_of(&f), f)).collect();
    for i in missing_idx {
        // Same let-else binding as the dedup loop above (errors-maint L1).
        let Some(id) = need_ids
            .iter()
            .find(|(mi, _)| mi == i)
            .map(|(_, id)| id.clone())
        else {
            continue;
        };
        if let Some(f) = fresh_by_id.get(&id) {
            if let Some(m) = cards[*i].as_object_mut() {
                copy_prices(m, f);
            }
        }
    }
}

/// Cards missing prices → `card_cache` lookup → bulk upstream fetch for the
/// still-missing printings. The fetch is fire-and-forget (never blocks the
/// response), warms `card_cache`, and marks empty checks (SearchHandler.js
/// empty-checked map, 6h window).
pub(super) async fn merge_search_prices(st: &AppState, pool: &Arc<DbPool>, cards: &mut [Value]) {
    if cards.is_empty() {
        return;
    }
    let need_ids = price_less_cards(cards);
    if need_ids.is_empty() {
        return;
    }
    let ids = unique_ids(&need_ids);
    let Some(rows) = cached_price_rows(pool, &ids).await else {
        return;
    };
    let now = now_ms();
    let missing_idx = merge_cached_rows(cards, &need_ids, rows, now);
    if missing_idx.is_empty() {
        return;
    }
    let uniq = dedup_missing(&need_ids, &missing_idx);
    // Node hands bulkFetchByIdentifier the CARD rows themselves — the
    // identifier builder picks set/collector_number/name off them.
    let bulk_rows: Vec<Map<String, Value>> = uniq
        .iter()
        .filter_map(|(_, i)| cards[*i].as_object().cloned())
        .collect();
    // Scryfall rate-limited us: the queue is paused (60 s), so waiting
    // would only stall the page. Answer now; the queued fetch prices the
    // next view.
    let cooling = st.scry.cooldown_until().await.is_some_and(|u| u > now);
    let work = spawn_upstream_quotes(st, uniq, bulk_rows, now);
    if cooling {
        return; // detached work keeps running; the page answers from cache.
    }
    // let-else: the timeout elapsing, the task failing to join, and a fetch
    // that answered `None` all mean "answer with the cached quotes"; the
    // spawned task keeps running so the next page view is priced from cache.
    let Ok(Ok(Some(priced))) =
        tokio::time::timeout(std::time::Duration::from_millis(UPSTREAM_WAIT_MS), work).await
    else {
        return;
    };
    merge_upstream_quotes(cards, &need_ids, &missing_idx, priced);
}
