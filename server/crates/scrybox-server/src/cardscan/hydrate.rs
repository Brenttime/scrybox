//! `card_cache` hydration: the shared `hydrate()` row builder, the choices
//! arms and the standalone fetch-lane prefetch.

use rusqlite::types::Value as SqlValue;
use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::decks_reads::parse_card_row;
use crate::mfx_payload::js_to_string;
use crate::AppState;

use super::js::{scry_id_ok, truthy};

/// `fetch_on_miss`: scan/frame must Forward the whole request when the
/// card row is absent (Node's `getCardById` would resolve it through the
/// Scryfall lane); the /cards arm passes false — there Node's own code
/// reaches no fetch and the 'not in the card database yet' row is exact.
fn get_card_by_id(
    conn: &Connection,
    card_id: &str,
) -> Result<Option<Map<String, Value>>, rusqlite::Error> {
    let row = crate::collection_writes::get_row_map(
        conn,
        "SELECT * FROM card_cache WHERE id = ?1",
        &[SqlValue::Text(card_id.to_string())],
    )
    .map_err(|e| {
        tracing::debug!(error = ?e, card_id, "cardscan card_cache read failed");
        rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(1), None)
    })?;
    Ok(row.and_then(|r| parse_card_row(&r).ok()))
}

/// Any card row this install's DB cannot answer would send Node to the
/// Scryfall fetch lane (and its `cacheCards` write): whole-request Forward.
/// Throw mirrors a JS `TypeError` inside hydrate (null element property
/// access), which the route's try/catch turns into upstreamError's 502 arm.
pub(super) enum Hydrate {
    Done(Map<String, Value>),
    Forward,
    Throw,
}

/// `(x || [])` then `.map(...)` — a truthy non-array makes .map throw a
/// `TypeError` inside the route try → 502 (`upstream_error`'s generic arm).
pub(super) fn js_or_array(obj: &Value, key: &str) -> Result<Vec<Value>, ()> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(a)) => Ok(a.clone()),
        Some(v) if !truthy(Some(v)) => Ok(Vec::new()),
        _ => Err(()),
    }
}

/// What a hydrate miss on a card row means. scan/frame in hybrid mode hand
/// the WHOLE request to Node (its `getCardById` would resolve it through the
/// Scryfall lane); standalone (prefetched first) and the /cards arm answer
/// locally — there Node's own code reaches no fetch and the 'not in the
/// card database yet' row is exact.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MissPolicy {
    /// A row the DB does not hold → Forward the untouched request.
    FetchUpstream,
    /// A row the DB does not hold → the local null-row arms.
    AnswerLocally,
}

pub(super) fn hydrate(
    conn: &Connection,
    result: &Value,
    miss: MissPolicy,
) -> Result<Hydrate, rusqlite::Error> {
    if result.is_null() {
        // Node: result.scene_number on null throws TypeError → route catch
        // → upstreamError (502). Non-object non-null values are harmless:
        // every property read yields undefined and the out row is all
        // drops/nulls, which the regular path below reproduces.
        return Ok(Hydrate::Throw);
    }
    let g = |k: &str| result.get(k);
    let ok_flag = truthy(g("ok"));
    // JS key order: number, ok, error, title, via, card, choices — but
    // JSON.stringify DROPS undefined values: out.number exists only when
    // the source carries scene_number, out.error only when !ok and the
    // source carries error (the miss-branch below assigns a string, so it
    // still lands at its literal position).
    let number = g("scene_number").cloned();
    let mut ok_out = ok_flag;
    let mut error = if ok_flag { None } else { g("error").cloned() };
    let title = hydrated_title(result, g("title"));
    let via = hydrated_via(result);

    // const sid = result.ok && result.card?.id
    let sid = match (ok_flag, result.get("card").and_then(|c| c.get("id"))) {
        (true, Some(v)) if truthy(Some(v)) => Some(js_to_string(v)),
        _ => None,
    };
    if let Some(sid) = sid {
        if let Some(card) = get_card_by_id(conn, &format!("mtg-{sid}"))? {
            // This arm diverges (returns), so the out-row slots can move in.
            let out = finish_hydrate(OutFields {
                number,
                ok: ok_out,
                error,
                title,
                via,
                card: Some(Value::Object(card)),
                choices: None,
            });
            return Ok(Hydrate::Done(out));
        }
        if miss == MissPolicy::FetchUpstream {
            return Ok(Hydrate::Forward);
        }
        ok_out = false;
        error = Some(Value::String(
            "printing not in the card database yet".into(),
        ));
    }
    // footer twins → choices
    let mut cards: Option<Vec<Value>> = None;
    if let Some(choices) = choice_entries(result).filter(|_| !ok_flag) {
        if choices.len() > 1 {
            if choices.iter().any(Value::is_null) {
                // Node: c.id on null throws TypeError → 502 arm.
                return Ok(Hydrate::Throw);
            }
            let ids = choice_ids(&choices);
            match hydrate_ids(conn, &ids)? {
                Choices::Cards(cs) => cards = Some(cs),
                // Node's getCardById could resolve an id we cannot: it owns
                // the request. Choices::Null already failed the id
                // validation, so only NeedsFetch (a validated list) can
                // forward — the exact gate the old explicit check enforced.
                Choices::NeedsFetch if miss == MissPolicy::FetchUpstream => {
                    return Ok(Hydrate::Forward)
                }
                Choices::Null | Choices::NeedsFetch => {}
            }
        }
    }
    Ok(Hydrate::Done(finish_hydrate(OutFields {
        number,
        ok: ok_out,
        error,
        title,
        via,
        card: None,
        choices: cards,
    })))
}

/// JS `result.title || result.identified?.name` — truthy chain, undefined
/// falls through to the out-row's null slot.
fn hydrated_title(result: &Value, title_v: Option<&Value>) -> Value {
    match title_v {
        Some(v) if truthy(Some(v)) => v.clone(),
        _ => result
            .get("identified")
            .and_then(|i| i.get("name"))
            .cloned()
            .filter(|v| truthy(Some(v)))
            .unwrap_or(Value::Null),
    }
}

/// `result.footer_ocr?.resolved_by ?? result.identified?.via`, truthy only.
fn hydrated_via(result: &Value) -> Value {
    result
        .get("footer_ocr")
        .and_then(|f| f.get("resolved_by"))
        .or_else(|| result.get("identified").and_then(|i| i.get("via")))
        .cloned()
        .filter(|v| truthy(Some(v)))
        .unwrap_or(Value::Null)
}

/// `!ok && Array.isArray(result.footer_ocr?.choices)` → the choices array.
fn choice_entries(result: &Value) -> Option<Vec<Value>> {
    // errors-maint L1: as_array().cloned() instead of is_array +
    // as_array().unwrap() (same set, no panic edge).
    result
        .get("footer_ocr")
        .and_then(|f| f.get("choices"))
        .and_then(Value::as_array)
        .cloned()
}

/// `choices.map(c => String(c.id || c.scryfallId))` — TRUTHY-first, not
/// present-first (null elements never reach here: the caller Throws).
fn choice_ids(choices: &[Value]) -> Vec<String> {
    choices
        .iter()
        .map(|c| match c.get("id") {
            Some(v) if truthy(Some(v)) => v.clone(),
            _ => c.get("scryfallId").cloned().unwrap_or(Value::Null),
        })
        .map(|v| js_to_string(&v))
        .collect()
}

/// The out-row slots, in the object literal's key order; `None` is the
/// undefined slot `JSON.stringify` drops.
pub(super) struct OutFields {
    pub(super) number: Option<Value>,
    pub(super) ok: bool,
    pub(super) error: Option<Value>,
    pub(super) title: Value,
    pub(super) via: Value,
    pub(super) card: Option<Value>,
    pub(super) choices: Option<Vec<Value>>,
}

/// Assemble the out map in the object-literal's key order, omitting the
/// undefined (absent) slots exactly like `JSON.stringify`.
pub(super) fn finish_hydrate(f: OutFields) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(n) = f.number {
        out.insert("number".into(), n);
    }
    out.insert("ok".into(), Value::Bool(f.ok));
    if let Some(e) = f.error {
        out.insert("error".into(), e);
    }
    out.insert("title".into(), f.title);
    out.insert("via".into(), f.via);
    if let Some(c) = f.card {
        out.insert("card".into(), c);
    }
    if let Some(c) = f.choices {
        out.insert("choices".into(), Value::Array(c));
    }
    out
}

/// `hydrateChoices` twin: null (None) on validation failure or any id the
/// Scryfall lane would have to fetch. The fetch-needed case surfaces as
/// Forward via the caller — represented here with Err(true)-style Option.
pub(super) enum Choices {
    Cards(Vec<Value>),
    Null,
    NeedsFetch,
}

/// The shared 2-8 validated hex id gate Node applies before any
/// `card_cache` read (`hydrateChoices` and the fetch-lane leg alike).
fn ids_valid(ids: &[String]) -> bool {
    ids.len() >= 2 && ids.len() <= 8 && ids.iter().all(|id| scry_id_ok(&Value::String(id.clone())))
}

/// `hydrateChoices` twin (also the in-hydrate choices leg): Cards when every
/// id resolves from the DB, Null on validation failure, `NeedsFetch` for any
/// id the Scryfall lane would have to fetch (the /choices route decides
/// 400 vs Forward; hydrate decides Forward vs the null row).
pub(super) fn hydrate_ids(conn: &Connection, ids: &[String]) -> Result<Choices, rusqlite::Error> {
    if !ids_valid(ids) {
        return Ok(Choices::Null);
    }
    let mut cards = Vec::with_capacity(ids.len());
    for id in ids {
        match get_card_by_id(conn, &format!("mtg-{id}"))? {
            Some(c) => cards.push(Value::Object(c)),
            None => return Ok(Choices::NeedsFetch),
        }
    }
    Ok(Choices::Cards(cards))
}

pub(super) fn fetch_ids_of(result: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let ok = truthy(result.get("ok"));
    if ok {
        if let Some(v) = result
            .get("card")
            .and_then(|c| c.get("id"))
            .filter(|v| truthy(Some(v)))
        {
            out.push(js_to_string(v));
        }
    } else if let Some(choices) = result
        .get("footer_ocr")
        .and_then(|f| f.get("choices"))
        .and_then(Value::as_array)
    {
        if choices.len() > 1 {
            for c in choices {
                let v = match c.get("id") {
                    Some(v) if truthy(Some(v)) => v.clone(),
                    _ => c.get("scryfallId").cloned().unwrap_or(Value::Null),
                };
                if scry_id_ok(&v) {
                    out.push(js_to_string(&v));
                }
            }
        }
    }
    out
}

/// Standalone fetch lane ahead of `hydrate()`: only ids `card_cache` does
/// not hold go to `fetch_card_by_id` (scryGet + cacheCards), each distinct
/// id once. Warm ids cost one batched primary-key probe instead of a full
/// `SELECT *` + row parse that `hydrate()` repeats anyway (#223).
pub(crate) async fn prefetch_ids(st: &AppState, ids: &[String]) {
    let Some(pool) = st.db.as_ref() else { return };
    let distinct = distinct_keys(ids);
    if distinct.is_empty() {
        return;
    }
    let cached = probe_cached(pool, distinct.clone()).await;
    for key in distinct.iter().filter(|k| !cached.contains(*k)) {
        // Fire-and-forget: Node's prefetch leg ignores each fetch outcome too.
        let _fetched = crate::cvscan::fetch_card_by_id(&st.scry, pool, key).await;
    }
}

/// `mtg-<id>` cache keys, first occurrence order, duplicates dropped.
fn distinct_keys(ids: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(ids.len());
    for id in ids {
        let key = format!("mtg-{id}");
        if !out.contains(&key) {
            out.push(key);
        }
    }
    out
}

/// `cached_ids` on the blocking pool (M5: no live-cap park on a worker).
/// A failed probe yields the empty set: the fetch lane then re-reads each
/// key itself, exactly the pre-#223 behaviour.
async fn probe_cached(
    pool: &std::sync::Arc<crate::db::DbPool>,
    keys: Vec<String>,
) -> std::collections::HashSet<String> {
    let pool = std::sync::Arc::clone(pool);
    match tokio::task::spawn_blocking(move || cached_ids(&pool, &keys)).await {
        Ok(Ok(set)) => set,
        Ok(Err(e)) => {
            tracing::debug!(error = %e, "cardscan prefetch cache probe failed");
            std::collections::HashSet::new()
        }
        Err(e) => {
            tracing::debug!(error = %e, "cardscan prefetch probe join failed");
            std::collections::HashSet::new()
        }
    }
}

/// The subset of `keys` already in `card_cache` (one PK-index query, no row parse).
fn cached_ids(
    pool: &crate::db::DbPool,
    keys: &[String],
) -> Result<std::collections::HashSet<String>, String> {
    let conn = pool.get().map_err(|e| e.to_string())?;
    let marks = vec!["?"; keys.len()].join(",");
    let sql = format!("SELECT id FROM card_cache WHERE id IN ({marks})");
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(keys.iter()), |r| {
            r.get::<_, String>(0)
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
}
