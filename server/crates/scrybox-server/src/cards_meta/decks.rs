// ---------------------------------------------------------------------------
// GET /api/cards/:id/decks
// ---------------------------------------------------------------------------

use axum::{
    extract::{Path, Request, State},
    http::{Method, StatusCode},
    response::Response,
};
use serde_json::Value;

use crate::collection::json_num;
use crate::collection_writes::sql_is_basic_land_expr;
use crate::decks_reads::sql_card_key;
use crate::AppState;

use super::{err_json, gate_core, obj, res_json, sqlv_json};

/// JS `Number(d.quantity) || 0`: NaN and both zeros are falsy and become
/// `0`; infinities pass through untouched.
fn number_or_zero(f: f64) -> Value {
    if super::js_number_truthy(f) {
        json_num(f)
    } else {
        json_num(0.0)
    }
}

pub async fn handle_card_decks(
    State(st): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    if !st.owns("cards_meta") || req.method() != Method::GET || st.db.is_none() {
        return crate::proxy(State(st), req).await;
    }
    let headers = req.headers().clone();
    let (pool, cond, uid) = match gate_core(&st, &headers, &Method::GET) {
        Ok(v) => v,
        Err(res) => return *res,
    };
    let sql = format!(
        "
      SELECT d.id, d.name, SUM(dc.quantity) AS quantity
      FROM decks d
      CROSS JOIN ({play_cards}) dc ON dc.deck_id = d.id
      CROSS JOIN card_cache dcc ON dc.card_id = dcc.id
      CROSS JOIN card_cache target ON target.id = ?
      WHERE {key_dcc} = {key_target}
        AND d.user_id = ?
        AND d.checked_out = 1
        AND dc.quantity > 0
        AND NOT {basic_target}
      GROUP BY d.id, d.name
      ORDER BY d.name COLLATE NOCASE
    ",
        play_cards = crate::decks_reads::PLAY_CARDS_SQL,
        key_dcc = sql_card_key("dcc"),
        key_target = sql_card_key("target"),
        basic_target = sql_is_basic_land_expr("target"),
    );
    let out = tokio::task::spawn_blocking(move || -> Result<Value, rusqlite::Error> {
        let conn = pool.get()?;
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params![id, uid], |r| {
            Ok((
                sqlv_json(r.get::<_, rusqlite::types::Value>(0)?),
                sqlv_json(r.get::<_, rusqlite::types::Value>(1)?),
                r.get::<_, Option<f64>>(2)?,
            ))
        })?;
        let mut decks = Vec::new();
        for row in rows {
            let (did, name, qty) = row?;
            // Number(d.quantity) || 0
            let qty = match qty {
                Some(f) => number_or_zero(f),
                None => json_num(0.0),
            };
            decks.push(obj(&[("id", did), ("name", name), ("quantity", qty)]));
        }
        Ok(obj(&[("decks", Value::Array(decks))]))
    })
    .await;
    match out {
        Ok(Ok(v)) => res_json(&v, &cond),
        _ => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Could not load decks"),
    }
}
