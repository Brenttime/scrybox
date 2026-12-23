//! The five-query fetch (`fetch_all`) and the JSON body render
//! (`build_body`) — the byte-parity core of the port.

use std::collections::HashMap;

use rusqlite::types::Value as SqlValue;
use serde_json::Map;
use serde_json::Value;

use crate::collection::json_num;
use crate::collection::truthy;
use crate::db::DbPool;
use crate::stats_sql::AGGREGATE_SQL;
use crate::stats_sql::DECK_ROWS_SQL;
use crate::stats_sql::OWNERSHIP_SQL;
use crate::stats_sql::RECENT_ADDED_SQL;
use crate::stats_sql::TOP_VALUABLE_SQL;

use super::iso_utc_ms;
use super::jsnum::js_fixed_parsed;
use super::jsnum::js_math_min;
use super::jsnum::js_math_round;
use super::jsnum::js_num_opt;
use super::jsnum::js_parse_json_array;
use super::jsnum::js_to_num;
use super::now_ms;
use super::sql::all_rows;
use super::sql::shape_price_row;
use super::DAY_MS;

/// Vintage list from utils/priceHelpers.js isVintageSet (verbatim).
fn is_vintage_set(id: &str) -> bool {
    const VINTAGE: [&str; 31] = [
        "lea", "leb", "2ed", "arn", "atq", "3ed", "leg", "drk", "fem", "4bb", "4ed", "ice", "bchr",
        "chr", "ren", "rin", "hml", "all", "mir", "vis", "5ed", "wth", "tmp", "sth", "exo", "ugl",
        "usg", "ulg", "6ed", "uds", "mmq",
    ];
    VINTAGE.contains(&id.to_lowercase().as_str())
}

/// The five queries stats.js issues (aggregate, topValuable, recentAdditions,
/// decks, ownership — ownership only when the user has decks). Node issues
/// them sequentially on one connection, but each is an independent autocommit
/// read and there is no shared snapshot across them either way, so issuing
/// them concurrently on separate pool connections yields the same
/// consistency class: every query is internally consistent at its own start.
/// aggregate (~490 ms) dominates; top/recent/decks→ownership (< 100 ms
/// combined) overlap it. Assembly below consumes the fetched rows unchanged.
pub struct QueryRows {
    pub aggregate: Map<String, Value>,
    pub top: Vec<Map<String, Value>>,
    pub recent: Vec<Map<String, Value>>,
    pub deck_rows: Vec<Map<String, Value>>,
    pub ownership: Vec<Map<String, Value>>,
}

/// Legs `fetch_all` spawns, each checking out its own connection. Kept next to
/// the spawn site and pinned against `db::STATS_BUILD_LEGS` (the build-gate
/// sizing constant) by a test — if they drift, the gate's progress proof is
/// void.
const FETCH_ALL_LEGS: usize = 4;

/// Best-effort rendering of a scoped-thread panic payload (the `Any`
/// payload carries the panic message as a String or &'static str).
fn panic_payload(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<String>() {
        return s.clone();
    }
    if let Some(s) = payload.downcast_ref::<&str>() {
        return (*s).to_string();
    }
    "unknown panic payload".to_string()
}

type Rows = Result<Vec<Map<String, Value>>, String>;
type DecksAndOwnership = Result<(Vec<Map<String, Value>>, Vec<Map<String, Value>>), String>;

/// The decks leg of [`fetch_all`]: deck rows, then ownership rows on the
/// same checkout.
fn deck_and_ownership_rows(pool: &DbPool, user_id: i64) -> DecksAndOwnership {
    let conn = pool.get().map_err(|e| format!("read pool: {e}"))?;
    let decks = all_rows(&conn, DECK_ROWS_SQL, &[SqlValue::Integer(user_id)])?;
    // Same gating as Node: ownership only for users who have decks.
    let own = if decks.is_empty() {
        Vec::new()
    } else {
        all_rows(
            &conn,
            OWNERSHIP_SQL,
            &[SqlValue::Integer(user_id), SqlValue::Integer(user_id)],
        )?
    };
    Ok((decks, own))
}

/// White-box: exposed for the starvation-pileup tests (tests/stats.rs).
/// Production callers go through `build_body`.
pub fn fetch_all(pool: &DbPool, user_id: i64) -> Result<QueryRows, String> {
    // Hold-while-waiting guard (iter-78/81/82 ALL_mixed freeze): every leg
    // below holds its checkout while the OTHER legs wait for theirs, so
    // unbounded concurrent builds can collectively fill `live_max` and park
    // the whole pool on the live-cap Condvar (a leg can't be returned until
    // its build finishes; single-conn handlers queue behind them forever).
    // The pool's build gate caps how many builds may be in that state so
    // `live_max` always keeps a completing build's worth of slots free;
    // this call blocks for a permit BEFORE taking any connection, so it can
    // never contribute to the wait-for graph.
    debug_assert_eq!(
        FETCH_ALL_LEGS,
        crate::db::STATS_BUILD_LEGS,
        "build-gate sizing constant drifted from the leg count"
    );
    let _build_slot = pool.acquire_build_gate();
    let now = now_ms();
    let cutoff7 = iso_utc_ms(now - 7 * DAY_MS);
    let cutoff30 = iso_utc_ms(now - 30 * DAY_MS);
    let (agg, top, recent, decks_own) = std::thread::scope(|s| {
        let h_agg: std::thread::ScopedJoinHandle<'_, Rows> = s.spawn(|| {
            let conn = pool.get().map_err(|e| format!("read pool: {e}"))?;
            all_rows(
                &conn,
                &AGGREGATE_SQL,
                &[
                    SqlValue::Integer(user_id),
                    SqlValue::Text(cutoff7.clone()),
                    SqlValue::Text(cutoff30.clone()),
                    SqlValue::Text(cutoff7),
                    SqlValue::Text(cutoff30),
                ],
            )
        });
        let h_top: std::thread::ScopedJoinHandle<'_, Rows> = s.spawn(|| {
            let conn = pool.get().map_err(|e| format!("read pool: {e}"))?;
            all_rows(&conn, TOP_VALUABLE_SQL, &[SqlValue::Integer(user_id)])
        });
        let h_recent: std::thread::ScopedJoinHandle<'_, Rows> = s.spawn(|| {
            let conn = pool.get().map_err(|e| format!("read pool: {e}"))?;
            all_rows(&conn, RECENT_ADDED_SQL, &[SqlValue::Integer(user_id)])
        });
        let h_decks: std::thread::ScopedJoinHandle<'_, DecksAndOwnership> =
            s.spawn(|| deck_and_ownership_rows(pool, user_id));
        (
            h_agg
                .join()
                .map_err(|e| format!("aggregate thread panicked: {}", panic_payload(&*e))),
            h_top
                .join()
                .map_err(|e| format!("topValuable thread panicked: {}", panic_payload(&*e))),
            h_recent
                .join()
                .map_err(|e| format!("recentAdditions thread panicked: {}", panic_payload(&*e))),
            h_decks
                .join()
                .map_err(|e| format!("decks thread panicked: {}", panic_payload(&*e))),
        )
    });
    let (deck_rows, ownership) = decks_own??;
    let aggregate = agg??
        .into_iter()
        .next()
        .ok_or("aggregate query returned no rows")?;
    Ok(QueryRows {
        aggregate,
        top: top??,
        recent: recent??,
        deck_rows,
        ownership,
    })
}

/// The response assembly from stats.js lines 167-313 over the fetched rows.
pub(super) fn build_body(pool: &DbPool, user_id: i64) -> Result<Vec<u8>, String> {
    let q = fetch_all(pool, user_id)?;
    let aggregate = q.aggregate;

    let get_col = |k: &str| -> Value { aggregate.get(k).cloned().unwrap_or(Value::Null) };
    // Numbers the handler uses in comparisons; JS treats null as 0/false in
    // these `> 0` guards, and would throw (→ 500) on the toFixed paths.
    let num = |k: &str| -> Result<f64, String> {
        js_num_opt(&get_col(k)).ok_or_else(|| format!("aggregate.{k} is not numeric"))
    };

    let total_value = num("total_value")?;
    let total_spent = num("total_spent")?;

    let types = js_parse_json_array(&get_col("types"), "types")?;
    let color_values = js_parse_json_array(&get_col("color_values"), "color_values")?;
    let rarities = js_parse_json_array(&get_col("rarities"), "rarities")?;
    let all_sets = js_parse_json_array(&get_col("sets"), "sets")?;
    let sets_arr = all_sets.as_array().ok_or("sets not an array")?;

    // The change aggregates feed comparisons and subtraction only (no
    // method calls), so JS coercion applies: null → 0, non-numeric → NaN.
    let inputs = SummaryInputs {
        total_value,
        total_spent,
        vintage_count: vintage_count_of(sets_arr),
        value7_ago: js_to_num(&get_col("value7_ago")),
        value7_now: js_to_num(&get_col("value7_now")),
        value30_ago: js_to_num(&get_col("value30_ago")),
        value30_now: js_to_num(&get_col("value30_now")),
    };

    let top_valuable: Vec<Value> = q
        .top
        .into_iter()
        .map(|r| Value::Object(shape_price_row(r)))
        .collect();
    let recent_additions: Vec<Value> = q
        .recent
        .into_iter()
        .map(|r| Value::Object(shape_price_row(r)))
        .collect();

    let mut body = Map::new();
    body.insert(
        "summary".into(),
        Value::Object(summary_object(&aggregate, &inputs)),
    );
    body.insert("types".into(), types);
    body.insert("colorValues".into(), color_values);
    body.insert("rarities".into(), rarities);
    body.insert("sets".into(), Value::Array(top_sets(sets_arr)?));
    body.insert("topValuable".into(), Value::Array(top_valuable));
    body.insert("recentAdditions".into(), Value::Array(recent_additions));
    body.insert(
        "setProgress".into(),
        Value::Array(
            set_progress(sets_arr)
                .into_iter()
                .map(Value::Object)
                .collect(),
        ),
    );
    body.insert(
        "decks".into(),
        Value::Object(deck_stats(&q.deck_rows, q.ownership)),
    );

    serde_json::to_vec(&Value::Object(body)).map_err(|e| format!("serialize: {e}"))
}

/// Everything the summary block needs that is not read straight from the
/// aggregate row (which keeps arriving under a stable `get_col` view).
struct SummaryInputs {
    total_value: f64,
    total_spent: f64,
    vintage_count: f64,
    value7_ago: f64,
    value7_now: f64,
    value30_ago: f64,
    value30_now: f64,
}

/// `sets.vintageCount`: JS `sum + (isVintageSet(set.id) ? set.count : 0)`.
fn vintage_count_of(sets_arr: &[Value]) -> f64 {
    let mut vintage_count: f64 = 0.0;
    for set in sets_arr {
        let id = set.get("id").and_then(Value::as_str).unwrap_or("");
        if is_vintage_set(id) {
            vintage_count += js_to_num(set.get("count").unwrap_or(&Value::Null));
        }
    }
    vintage_count
}

/// setProgress (stats.js 220-234): size truthy rows only, percent clamped,
/// stable sort by percent DESC then setId string ASC, top 4.
fn set_progress(sets_arr: &[Value]) -> Vec<Map<String, Value>> {
    let mut progress: Vec<Map<String, Value>> = Vec::new();
    for set in sets_arr {
        let size_v = set.get("size").cloned().unwrap_or(Value::Null);
        if !truthy(&size_v) {
            continue;
        }
        let owned = js_to_num(set.get("ownedUnique").unwrap_or(&Value::Null));
        let size = js_to_num(&size_v);
        let percent = js_math_min(js_math_round(owned / size * 100.0), 100.0);
        let mut p = Map::new();
        p.insert(
            "setId".into(),
            set.get("id").cloned().unwrap_or(Value::Null),
        );
        p.insert(
            "setName".into(),
            set.get("name").cloned().unwrap_or(Value::Null),
        );
        p.insert(
            "ownedUnique".into(),
            set.get("ownedUnique").cloned().unwrap_or(Value::Null),
        );
        p.insert("totalCards".into(), size_v);
        p.insert("percent".into(), json_num(percent));
        progress.push(p);
    }
    // Stable two-pass sort mirroring Node's single comparator
    // (percent DESC, then setId string ASC as the tie-breaker).
    progress.sort_by(|a, b| {
        let sa = a.get("setId").and_then(Value::as_str).unwrap_or("");
        let sb = b.get("setId").and_then(Value::as_str).unwrap_or("");
        sa.cmp(sb)
    });
    progress.sort_by(|a, b| {
        let pa = js_to_num(a.get("percent").unwrap_or(&Value::Null));
        let pb = js_to_num(b.get("percent").unwrap_or(&Value::Null));
        pb.partial_cmp(&pa).unwrap_or(std::cmp::Ordering::Equal)
    });
    progress.truncate(4);
    progress
}

/// `decks` (count/built/needCards): `checked_out` truthiness mirrors Node's
/// `!!d.checked_out`, and only non-checked-out decks with a truthy
/// `missing_copies` entry count toward needCards.
fn deck_stats(
    deck_rows: &[Map<String, Value>],
    ownership_rows: Vec<Map<String, Value>>,
) -> Map<String, Value> {
    let mut ownership: HashMap<i64, f64> = HashMap::new();
    if !deck_rows.is_empty() {
        for r in ownership_rows {
            let id = js_to_num(r.get("deck_id").unwrap_or(&Value::Null));
            if !id.is_finite() {
                continue; // Number(undefined-ish) → never matches a deck id
            }
            // Number(r.missing_copies) || 0
            let missing = {
                let n = js_to_num(r.get("missing_copies").unwrap_or(&Value::Null));
                if n == 0.0 || n.is_nan() {
                    0.0
                } else {
                    n
                }
            };
            ownership.insert(id as i64, missing);
        }
    }
    let built = deck_rows
        .iter()
        .filter(|d| truthy(d.get("checked_out").unwrap_or(&Value::Null)))
        .count();
    let need_cards = deck_rows
        .iter()
        .filter(|d| {
            !truthy(d.get("checked_out").unwrap_or(&Value::Null))
                && *ownership
                    .get(&{
                        let n = js_to_num(d.get("id").unwrap_or(&Value::Null));
                        if n.is_finite() {
                            n as i64
                        } else {
                            i64::MIN
                        }
                    })
                    .unwrap_or(&0.0)
                    > 0.0
        })
        .count();
    let mut decks = Map::new();
    decks.insert("count".into(), Value::from(deck_rows.len() as i64));
    decks.insert("built".into(), Value::from(built as i64));
    decks.insert("needCards".into(), Value::from(need_cards as i64));
    decks
}

/// summary (stats.js 273-299) — key order is part of the byte contract.
fn summary_object(aggregate: &Map<String, Value>, inputs: &SummaryInputs) -> Map<String, Value> {
    let get_col = |k: &str| -> Value { aggregate.get(k).cloned().unwrap_or(Value::Null) };
    let total_cards = get_col("total_cards");
    let unique_cards = get_col("unique_cards");
    let near_mint_count = get_col("near_mint_count");

    let tc = js_to_num(&total_cards);
    let mint_rate = if tc > 0.0 {
        js_fixed_parsed(js_to_num(&near_mint_count) / tc * 100.0, 1)
    } else {
        json_num(0.0)
    };
    let vintage_ratio = if tc > 0.0 {
        js_fixed_parsed(inputs.vintage_count / tc * 100.0, 1)
    } else {
        json_num(0.0)
    };

    let gain_abs = inputs.total_value - inputs.total_spent;
    let mut roi = Map::new();
    roi.insert("abs".into(), js_fixed_parsed(gain_abs, 2));
    roi.insert(
        "pct".into(),
        if inputs.total_spent > 0.0 {
            js_fixed_parsed(gain_abs / inputs.total_spent * 100.0, 1)
        } else {
            Value::Null
        },
    );
    let avg_card_value = if tc > 0.0 {
        js_fixed_parsed(inputs.total_value / tc, 2)
    } else {
        json_num(0.0)
    };

    let dup = {
        let a = js_to_num(&total_cards);
        let b = js_to_num(&unique_cards);
        if a.is_nan() || b.is_nan() {
            Value::Null // Math.max(NaN, 0) === NaN → null in JSON
        } else {
            json_num((a - b).max(0.0))
        }
    };

    let mut summary = Map::new();
    summary.insert("totalCards".into(), total_cards);
    summary.insert("uniqueCards".into(), unique_cards);
    summary.insert("totalValue".into(), js_fixed_parsed(inputs.total_value, 2));
    summary.insert("estimatedCards".into(), get_col("estimated_cards"));
    summary.insert("totalSpent".into(), js_fixed_parsed(inputs.total_spent, 2));
    summary.insert("roi".into(), Value::Object(roi));
    summary.insert("avgCardValue".into(), avg_card_value);
    summary.insert("duplicateCopies".into(), dup);
    summary.insert("mintRate".into(), mint_rate);
    summary.insert("vintageRatio".into(), vintage_ratio);
    summary.insert(
        "change7d".into(),
        change_object(inputs.value7_ago, inputs.value7_now),
    );
    summary.insert(
        "change30d".into(),
        change_object(inputs.value30_ago, inputs.value30_now),
    );
    for k in ["change1y", "change5y"] {
        summary.insert(k.into(), unavailable_change());
    }
    summary
}

/// One `change` aggregate: available + abs/pct when the baseline exists.
fn change_object(ago: f64, now_v: f64) -> Value {
    if ago > 0.0 {
        let mut c = Map::new();
        c.insert("available".into(), Value::Bool(true));
        c.insert("abs".into(), js_fixed_parsed(now_v - ago, 2));
        c.insert(
            "pct".into(),
            js_fixed_parsed((now_v - ago) / ago * 100.0, 1),
        );
        Value::Object(c)
    } else {
        unavailable_change()
    }
}

/// The `{available:false, abs:null, pct:null}` shape Node renders when a
/// change window has no baseline (and for the never-computed 1y/5y).
fn unavailable_change() -> Value {
    let mut c = Map::new();
    c.insert("available".into(), Value::Bool(false));
    c.insert("abs".into(), Value::Null);
    c.insert("pct".into(), Value::Null);
    Value::Object(c)
}

/// sets top-8 (stats.js 303-308): value DESC, stable (Array.sort is stable
/// in V8 since ES2019; Rust's `sort_by` is stable too — input order is the
/// `json_group_array`'s `first_order` sequence on both sides).
fn top_sets(sets_arr: &[Value]) -> Result<Vec<Value>, String> {
    let mut top_sets: Vec<Map<String, Value>> = Vec::new();
    for set in sets_arr {
        let mut s = Map::new();
        s.insert("id".into(), set.get("id").cloned().unwrap_or(Value::Null));
        s.insert(
            "name".into(),
            set.get("name").cloned().unwrap_or(Value::Null),
        );
        s.insert(
            "count".into(),
            set.get("count").cloned().unwrap_or(Value::Null),
        );
        let raw = js_num_opt(set.get("value").unwrap_or(&Value::Null))
            .ok_or("set.value is not numeric")?;
        s.insert("value".into(), js_fixed_parsed(raw, 2));
        top_sets.push(s);
    }
    top_sets.sort_by(|a, b| {
        let av = js_num_opt(a.get("value").unwrap_or(&Value::Null)).unwrap_or(f64::NAN);
        let bv = js_num_opt(b.get("value").unwrap_or(&Value::Null)).unwrap_or(f64::NAN);
        bv.partial_cmp(&av).unwrap_or(std::cmp::Ordering::Equal)
    });
    top_sets.truncate(8);
    Ok(top_sets.into_iter().map(Value::Object).collect())
}

#[cfg(test)]
mod query_tests {
    use super::*;

    #[test]
    fn vintage_list_membership() {
        assert!(is_vintage_set("LEA"));
        assert!(is_vintage_set("2ed"));
        assert!(!is_vintage_set("null"));
        assert!(!is_vintage_set("m11"));
    }
}

#[cfg(test)]
mod starvation_tests {
    //! iter-83 `ALL_mixed` freeze pins (white-box: uses the pool's
    //! `cfg(test)`-only `after_checkout_hook`, hence lives in-crate).
    use super::*;
    use crate::db::{DbPool, PoolConfig};

    /// Wave driver for the starvation test: watch the hold-set grow while
    /// legs pile up, release them, and record the peak simultaneous holds.
    /// Four waves; the early returns surface a frozen state as a low count
    /// so the red assertion at the end of the test fires.
    fn drive_leg_waves(
        holding: &std::sync::Arc<std::sync::Mutex<usize>>,
        released: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> usize {
        let mut worst = 0usize;
        let mut waves = 0;
        while waves < 4 {
            // wait for a wave of legs to check in
            let waited = std::time::Instant::now();
            while *holding.lock().unwrap() == 0 {
                if waited.elapsed() > std::time::Duration::from_secs(10) {
                    return worst; // nobody checks in; test times out
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            // settle so all concurrently-admitted legs have checked in
            std::thread::sleep(std::time::Duration::from_millis(400));
            worst = worst.max(*holding.lock().unwrap());
            released.store(true, std::sync::atomic::Ordering::SeqCst);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while *holding.lock().unwrap() > 0 {
                if std::time::Instant::now() > deadline {
                    return worst; // legs never drained despite release
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            released.store(false, std::sync::atomic::Ordering::SeqCst);
            waves += 1;
        }
        worst
    }

    fn seed_starve_db(dir: &std::path::Path) -> std::path::PathBuf {
        let path = dir.join("starve.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS collection_snapshot (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL DEFAULT 0);
             INSERT OR IGNORE INTO collection_snapshot (id, revision) VALUES (1, 0);",
        )
        .unwrap();
        conn.execute_batch(include_str!("../../tests/schema_fixture.sql"))
            .unwrap();
        conn.execute_batch(include_str!("../../tests/stats_seed.sql"))
            .unwrap();
        conn.execute_batch(
            "INSERT INTO collection_read_revision (id, revision) VALUES (1, 1);
             INSERT OR IGNORE INTO deck_list_revision (id, revision) VALUES (1, 0);
             INSERT OR IGNORE INTO stats_aux_revision (id, revision) VALUES (1, 0);",
        )
        .unwrap();
        drop(conn);
        path
    }

    #[test]
    fn two_concurrent_fetch_all_builds_do_not_starve_at_the_live_cap() {
        // The freeze's necessary condition (iter-78/81/82 ALL_mixed): TWO
        // builds holding pool connections SIMULTANEOUSLY — each build's
        // legs hold while sibling legs still need slots, so at the cap the
        // pool fills with conns that only a *finishing* build could free.
        // The pool build gate makes that state unproducible (capacity
        // always keeps a completing build's worth of slots free).
        // Deterministic driver: the after_checkout_hook parks every leg
        // RIGHT AFTER it takes its conn; the test releases only while at
        // most one build's legs (<= FETCH_ALL_LEGS) are holding at once —
        // more than that IS the frozen state, so it refuses and the
        // recv_timeout proves the hang.
        //   * Permissive gate (MEASURED red, see iter-83 log): both builds
        //     check in (8 legs <= live_max=8), the driver sees >4 held,
        //     refuses, and recv_timeout fires: the bench freeze.
        //   * Fixed gate: build B parks on acquire_build_gate BEFORE any
        //     checkout, so at most 4 legs ever hold, the driver releases,
        //     and both fetch_all calls complete.
        let dir = tempfile::tempdir().unwrap();
        let path = seed_starve_db(dir.path());
        let pool = std::sync::Arc::new(
            DbPool::open_with(
                &path,
                PoolConfig {
                    max: 4,
                    cache_kb: 2048,
                    mmap_kb: 0,
                    live_max: 8,
                },
            )
            .unwrap(),
        );
        assert_eq!(
            pool.build_gate_capacity(),
            1,
            "gate must serialise at this cap"
        );

        let holding: std::sync::Arc<std::sync::Mutex<usize>> = std::sync::Arc::default();
        let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (h_hold, h_rel) = (
            std::sync::Arc::clone(&holding),
            std::sync::Arc::clone(&released),
        );
        pool.set_after_checkout_hook(Some(std::sync::Arc::new(move || {
            *h_hold.lock().unwrap() += 1;
            while !h_rel.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            *h_hold.lock().unwrap() -= 1;
        })));

        let pool1 = std::sync::Arc::clone(&pool);
        let pool2 = std::sync::Arc::clone(&pool);
        let (tx, rx) = std::sync::mpsc::channel::<(u8, Result<usize, String>)>();
        let tx1 = tx.clone();
        std::thread::spawn(move || {
            let r = fetch_all(&pool1, 1).map(|q| q.top.len());
            tx1.send((1, r)).ok();
        });
        std::thread::spawn(move || {
            let r = fetch_all(&pool2, 2).map(|q| q.top.len());
            tx.send((2, r)).ok();
        });

        // Driver thread: watch the hold set while legs pile up, then
        // ALWAYS release (a driver that conditioned release on completion
        // would itself form a circular wait). More than one build's worth
        // of legs holding at once is the frozen state -> red assertion.
        let drv_hold = std::sync::Arc::clone(&holding);
        let drv_rel = std::sync::Arc::clone(&released);
        let driver = std::thread::spawn(move || drive_leg_waves(&drv_hold, &drv_rel));

        let mut done = 0;
        while done < 2 {
            let (who, res) = rx.recv_timeout(std::time::Duration::from_secs(20)).expect(
                "a fetch_all never completed: concurrent multi-conn builds starved at the live cap",
            );
            assert!(res.is_ok(), "fetch_all(user {who}) failed: {:?}", res.err());
            done += 1;
            if done == 2 {
                break;
            }
        }
        let worst = driver.join().unwrap();
        assert!(
            worst <= FETCH_ALL_LEGS,
            "two builds held pool connections simultaneously ({worst} legs > {FETCH_ALL_LEGS}) — the ALL_mixed starvation precondition"
        );
        released.store(true, std::sync::atomic::Ordering::SeqCst);
        pool.set_after_checkout_hook(None);
        assert!(pool.build_gate_held() <= 1, "gate held beyond capacity");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while pool.live_count() > 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "build connections never returned"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}
