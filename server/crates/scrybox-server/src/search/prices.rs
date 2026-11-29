use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
};
use tokio::sync::{OnceCell, Semaphore};

use axum::{
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::Response,
};
use bytes::Bytes;
use rusqlite::{Connection, Row};
use serde_json::{json, Map, Value};

use crate::poison::LockExt;
use crate::{
    auth, collq,
    collection::{
        body_etag, etag_matches, gzip_bytes, parse_array_col, sqlite_value, truthy,
        wants_encoding,
    },
    db::DbPool,
    ip_limit,
    name_index::{self, NameIndex, OwnedCache, Txn},
    sidecar, AppState,
};
use crate::util::{json_error, now_ms};

use super::lang::*;
use super::plan::*;
use super::sql::*;
use super::cache::*;
use super::live::*;
use super::handler::*;
use super::*;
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
/// A cached row can carry price_source with no number (quoted before the
/// market had one). Still "never priced" — but don't re-ask every page view.
pub(super) const EMPTY_RETRY_MS: i64 = 6 * 60 * 60 * 1000;
/// How long a search page may wait for upstream quotes before it is
/// returned with what card_cache had; the fetch keeps running for next time.
pub(super) const UPSTREAM_WAIT_MS: u64 = 1500;

pub(super) fn empty_checked_at() -> &'static Mutex<HashMap<String, i64>> {
    static M: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `Number(v) > 0` for the price fields (null/undefined → 0/NaN → false).
pub(super) fn num_gt0(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Number(n)) => n.as_f64().map(|f| f > 0.0).unwrap_or(false),
        Some(Value::String(s)) => sidecar::js_parse_float(s).map(|f| f > 0.0).unwrap_or(false),
        _ => false,
    }
}

/// `hasQuote`: an estimate (a sibling's quote) is not this printing's quote.
pub(super) fn has_quote(r: &Map<String, Value>) -> bool {
    let est_truthy = match r.get("price_estimated") {
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => sidecar::js_parse_float(s).map(|f| f != 0.0).unwrap_or(false),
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

pub(super) async fn merge_search_prices(st: &AppState, pool: &Arc<DbPool>, cards: &mut [Value]) {
    if cards.is_empty() {
        return;
    }
    // `need = cards.filter(c => c && c.id && c.price_source == null)` —
    // == null covers both absent and JSON null.
    let need_ids: Vec<(usize, String)> = cards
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
        .collect();
    if need_ids.is_empty() {
        return;
    }
    // `[...new Set(need.map(c => c.id))]` — first-seen order.
    let mut ids: Vec<String> = Vec::new();
    for (_, id) in &need_ids {
        if !ids.iter().any(|x| x == id) {
            ids.push(id.clone());
        }
    }
    let rows: Vec<Map<String, Value>> = {
        let Ok(conn) = pool.get_async().await else { return };
        let placeholders = vec!["?"; ids.len()].join(",");
        let sql = format!(
            "SELECT id, {} FROM card_cache WHERE id IN ({placeholders}) AND price_source IS NOT NULL",
            PRICE_FIELDS.join(", ")
        );
        let mut stmt = match conn.prepare_cached(&sql) {
            Ok(s) => s,
            Err(_) => return,
        };
        let mut qres = match stmt
            .query(rusqlite::params_from_iter(
                ids.iter().map(|s| rusqlite::types::Value::Text(s.clone())),
            ))
            .map_err(|e| e.to_string())
        {
            Ok(r) => r,
            Err(_) => return,
        };
        let mut out: Vec<Map<String, Value>> = Vec::new();
        while let Ok(Some(row)) = qres.next() {
            if let Ok(m) = row_to_object(row) {
                out.push(m);
            }
        }
        out
    };
    let by_id: HashMap<String, Map<String, Value>> =
        rows.into_iter().map(|r| (card_id_of(&r), r)).collect();
    let now = now_ms();
    let mut missing_idx: Vec<usize> = Vec::new();
    for (i, id) in &need_ids {
        let r = by_id.get(id);
        if let Some(r) = r {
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
            let checked = empty_checked_at().guard().get(id).copied();
            if let Some(checked) = checked {
                if now - checked < EMPTY_RETRY_MS {
                    continue;
                }
            }
        }
        missing_idx.push(*i);
    }
    if missing_idx.is_empty() {
        return;
    }
    // `[...new Map(missing.map(c => [c.id, c])).values()].slice(0, 150)`
    // — last entry wins per id, then cap.
    let mut uniq: Vec<(String, usize)> = Vec::new();
    for i in &missing_idx {
        // let-else: missing_idx entries always come from need_ids above, so
        // the find hits; the guard keeps the panic edge out of the hot path
        // (errors-maint L1).
        let Some(id) = need_ids.iter().find(|(mi, _)| mi == i).map(|(_, id)| id.clone()) else { continue };
        match uniq.iter().position(|(u, _)| *u == id) {
            Some(pos) => uniq[pos].1 = *i,
            None => uniq.push((id, *i)),
        }
    }
    uniq.truncate(PRICE_UPSTREAM_CAP);
    let bulk_rows: Vec<Map<String, Value>> = uniq
        .iter()
        // Node hands bulkFetchByIdentifier the CARD rows themselves — the
        // identifier builder picks set/collector_number/name off them.
        .filter_map(|(_, i)| cards[*i].as_object().cloned())
        .collect();
    // Scryfall rate-limited us: the queue is paused (60 s), so waiting
    // would only stall the page. Answer now; the queued fetch prices the
    // next view.
    let cooling = st.scry.cooldown_until().await.map(|u| u > now).unwrap_or(false);
    let st_bg = st.clone();
    let uniq_bg = uniq.clone();
    let work = tokio::spawn(async move {
        let out = crate::precons::bulk_fetch_by_identifier_opts(
            &st_bg,
            &bulk_rows,
            &crate::scryfall::ScryOpts { upstream: true, breaker: false },
        )
        .await
        .ok()?;
        let priced: Vec<Map<String, Value>> = out
            .cards
            .into_iter()
            .filter_map(|v| v.as_object().cloned())
            .filter(|f| !matches!(f.get("price_source"), None | Some(Value::Null)) && has_quote(f))
            .collect();
        let priced_ids: std::collections::HashSet<String> = priced.iter().map(card_id_of).collect();
        {
            let mut m = empty_checked_at().guard();
            for (id, _) in &uniq_bg {
                if !priced_ids.contains(id) {
                    m.insert(id.clone(), now);
                }
            }
        }
        if !priced.is_empty() {
            let pool_bg = st_bg.db.clone();
            let maps = priced.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let Some(pool_bg) = pool_bg else { return };
                let Ok(conn) = pool_bg.get() else { return };
                if let Err(e) = crate::card_cache::cache_normalized_cards(&conn, &maps) {
                    tracing::error!("search price cache write failed: {e}");
                }
            })
            .await;
        }
        Some(priced)
    });
    if cooling {
        return; // detached work keeps running; the page answers from cache.
    }
    let priced = match tokio::time::timeout(std::time::Duration::from_millis(UPSTREAM_WAIT_MS), work).await
    {
        Ok(Ok(Some(p))) => p,
        // Timed out (or the fetch failed): the spawned task keeps running
        // so the next page view is priced from card_cache.
        _ => return,
    };
    let fresh_by_id: HashMap<String, Map<String, Value>> =
        priced.into_iter().map(|f| (card_id_of(&f), f)).collect();
    for i in &missing_idx {
        // Same let-else binding as the dedup loop above (errors-maint L1).
        let Some(id) = need_ids.iter().find(|(mi, _)| mi == i).map(|(_, id)| id.clone()) else { continue };
        if let Some(f) = fresh_by_id.get(&id) {
            if let Some(m) = cards[*i].as_object_mut() {
                copy_prices(m, f);
            }
        }
    }
}
