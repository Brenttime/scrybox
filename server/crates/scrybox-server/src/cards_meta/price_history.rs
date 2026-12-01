// ---------------------------------------------------------------------------
// GET /api/cards/:id/price-history
// ---------------------------------------------------------------------------

use axum::{
    extract::{Path, Request, State},
    http::{Method, StatusCode},
    response::Response,
};
use serde_json::{Map, Value};

use crate::collection::json_num;
use crate::db::DbPool;
use crate::stats::{iso_utc_ms, parse_sqlite_utc};
use crate::AppState;

use super::{err_json, gate_core, obj, qs_or, res_json, sqlv_json};

#[derive(Clone)]
enum DaysSel {
    /// '30d' → windowed query; `windowDays`: 30.
    D(i64),
    /// Truthy non-string `PRICE_HISTORY_RANGES` hit (lowercase Object.prototype
    /// own names): the windowed query runs with a garbage `-… days` modifier
    /// → `datetime()` NULL → zero rows. `windowDays` is DROPPED (function value)
    /// for 'constructor', or {} (Object.prototype) for '__proto__'.
    Garbage {
        desc: &'static str,
        window_days: Value,
        drop: bool,
    },
    /// undefined ⇒ 'all': unwindowed query, `windowDays`: null.
    All,
}

pub async fn handle_price_history(
    State(st): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    if !st.owns("cards_meta") || req.method() != Method::GET || st.db.is_none() {
        return crate::proxy(State(st), req).await;
    }
    let query = req.uri().query().map(str::to_string);
    let headers = req.headers().clone();
    let (pool, cond, _uid) = match gate_core(&st, &headers, &Method::GET) {
        Ok(v) => v,
        Err(res) => return *res,
    };
    // const rangeKey = String(req.query.range || '30d').toLowerCase()
    let range_key = qs_or(query.as_deref(), "range", "30d").to_lowercase();
    let days = match range_key.as_str() {
        "30d" => DaysSel::D(30),
        "constructor" => DaysSel::Garbage {
            desc: "constructor",
            window_days: Value::Null,
            drop: true,
        },
        "__proto__" => DaysSel::Garbage {
            desc: "[object object]",
            window_days: Value::Object(Map::new()),
            drop: false,
        },
        _ => DaysSel::All,
    };
    let days_for_fetch = days.clone();
    let Ok(Ok(rows)) =
        tokio::task::spawn_blocking(move || fetch_price_rows(&pool, &id, &days_for_fetch)).await
    else {
        return err_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to retrieve price history",
        );
    };

    // points = recorded.map(h => ({price: h.price,
    //   time: parseSqliteUtc(h.recorded_at).getTime(), source: 'recorded'}))
    // NULL/'' recorded_at → Invalid Date → NaN time (None below).
    let mut points: Vec<(Value, Option<f64>)> = Vec::new();
    for (price, rec) in &rows {
        let t = rec.as_deref().and_then(parse_sqlite_utc);
        points.push((price.clone(), t));
    }
    // points.sort((a, b) => a.time - b.time): NaN comparisons → 0 (V8's
    // sort is stable; so is Rust's).
    points.sort_by(|a, b| match (a.1, b.1) {
        (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal),
        _ => std::cmp::Ordering::Equal,
    });
    let recorded_count = points.len();
    let collapsed = collapse_flat_runs(&points);

    // data.map's new Date(p.time).toISOString() THROWS on NaN → whole 500.
    if collapsed.iter().any(|(_, t)| t.is_none()) {
        return err_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to retrieve price history",
        );
    }

    res_json(
        &price_history_payload(&days, &points, &collapsed, recorded_count),
        &cond,
    )
}

/// The `windowed/unwindowed` SELECT + its `-{n} days` `datetime()` param
/// (None ⇒ no `datetime()` predicate at all).
fn price_query(days: &DaysSel) -> (&'static str, Option<String>) {
    match days {
        DaysSel::D(n) => (
            "
          SELECT price, recorded_at
          FROM price_history
          WHERE card_id = ? AND recorded_at >= datetime('now', ?)
          ORDER BY recorded_at ASC
        ",
            Some(format!("-{n} days")),
        ),
        DaysSel::Garbage { desc, .. } => (
            "
          SELECT price, recorded_at
          FROM price_history
          WHERE card_id = ? AND recorded_at >= datetime('now', ?)
          ORDER BY recorded_at ASC
        ",
            Some(format!("-{desc} days")),
        ),
        DaysSel::All => (
            "
          SELECT price, recorded_at
          FROM price_history
          WHERE card_id = ?
          ORDER BY recorded_at ASC
        ",
            None,
        ),
    }
}

/// The recorded-leg query on the blocking pool.
fn fetch_price_rows(
    db: &DbPool,
    id: &str,
    days: &DaysSel,
) -> Result<Vec<(Value, Option<String>)>, String> {
    let conn = db.get().map_err(|e| e.to_string())?;
    let (sql, param) = price_query(days);
    let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
    let map = |r: &rusqlite::Row<'_>| {
        Ok((
            sqlv_json(r.get::<_, rusqlite::types::Value>(0)?),
            r.get::<_, Option<String>>(1)?,
        ))
    };
    let rows = match param {
        Some(p) => stmt.query_map(rusqlite::params![id, p], map),
        None => stmt.query_map(rusqlite::params![id], map),
    }
    .map_err(|e| e.to_string())?
    .collect::<Result<Vec<_>, _>>()
    .map_err(|e| e.to_string())?;
    Ok(rows)
}

/// Collapse flat runs: drop i when prev && next && `prev.price === cur`
/// && `next.price === cur` (JS ===: `serde_json` Number equality is
/// numeric — 2 == 2.0 — and Null == Null, matching null === null).
fn collapse_flat_runs(points: &[(Value, Option<f64>)]) -> Vec<(Value, Option<f64>)> {
    let mut collapsed: Vec<(Value, Option<f64>)> = Vec::new();
    for i in 0..points.len() {
        let prev = i.checked_sub(1).map(|k| &points[k]);
        let next = points.get(i + 1);
        if let (Some(p), Some(n)) = (prev, next) {
            if p.0 == points[i].0 && n.0 == points[i].0 {
                continue;
            }
        }
        collapsed.push(points[i].clone());
    }
    collapsed
}

/// spanDays = times.length >= 2 ? Math.round((max-min)/86400000) : 0 —
/// over ALL points (collapsed-away NaN only poisons this → null).
fn price_span_days(points: &[(Value, Option<f64>)]) -> Value {
    if points.len() < 2 {
        return json_num(0.0);
    }
    if points.iter().any(|(_, t)| t.is_none()) {
        return Value::Null;
    }
    let mut mn = f64::MAX;
    let mut mx = f64::MIN;
    for (_, t) in points {
        // INFALLIBLE: points with a None time return Value::Null in the branch above
        let t = t.expect("times checked Some above");
        if t < mn {
            mn = t;
        }
        if t > mx {
            mx = t;
        }
    }
    json_num(js_math_round((mx - mn) / 86_400_000.0))
}

/// The res.json payload: collapsed data rows + counters + windowDays.
fn price_history_payload(
    days: &DaysSel,
    points: &[(Value, Option<f64>)],
    collapsed: &[(Value, Option<f64>)],
    recorded_count: usize,
) -> Value {
    let data_json: Vec<Value> = collapsed
        .iter()
        .map(|(price, t)| {
            obj(&[
                ("price", price.clone()),
                // INFALLIBLE: data with any None time returns 500 earlier in this handler
                (
                    "recorded_at",
                    Value::String(iso_utc_ms(t.expect("times checked Some above") as i64)),
                ),
                ("source", Value::String("recorded".into())),
            ])
        })
        .collect();

    let mut m = Map::new();
    m.insert("data".into(), Value::Array(data_json));
    m.insert("marketCount".into(), json_num(0.0));
    m.insert("recordedCount".into(), json_num(recorded_count as f64));
    m.insert(
        "insufficientHistory".into(),
        Value::Bool(collapsed.len() < 2),
    );
    m.insert("spanDays".into(), price_span_days(points));
    match days {
        DaysSel::D(n) => {
            m.insert("windowDays".into(), json_num(*n as f64));
        }
        DaysSel::Garbage {
            window_days, drop, ..
        } => {
            if !*drop {
                m.insert("windowDays".into(), window_days.clone());
            }
        }
        DaysSel::All => {
            m.insert("windowDays".into(), Value::Null);
        }
    }
    Value::Object(m)
}

/// JS Math.round: half toward +Infinity.
pub(super) fn js_math_round(x: f64) -> f64 {
    (x + 0.5).floor()
}
