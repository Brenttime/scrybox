//! The GET/POST `/api/export` handlers, the collection read leg and the
//! attachment response (ETag/304/gzip) writers.

use std::collections::HashMap;
use std::collections::HashSet;

use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode},
    response::Response,
};
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value};

use crate::auth::{authenticate_async, bearer_token};
use crate::collection::{body_etag, etag_matches, gzip_bytes, truthy, wants_encoding};
use crate::collection_writes::json_to_sql_value;
use crate::decks_reads::{fresh_allows_304, rows_map};
use crate::lists_reads::{qs_get, QsVal};
use crate::precons::{js_string, num_out};
use crate::AppState;

use super::csv::{generate_export_csv, resolve_card_price_for_export};
use super::{
    export_failed, js_number_as_f64, js_to_string_opt, node_crash_divergence, node_sqlite_message,
    replay_get, replay_post,
};

/// normalJson — mounted before the gate, so /api/export's POST cap.
const NORMAL_BODY_LIMIT: usize = 1024 * 1024;

/// routes/importExport.js `EXPORT_SELECT` — kept verbatim (same plan ⇒ same
/// unordered result on the same DB for the full-collection read).
const EXPORT_SELECT: &str = "
      SELECT
        c.id as entry_id,
        c.quantity,
        c.condition,
        c.printing,
        c.language,
        c.purchase_price,
        c.added_at,
        c.is_proxy,
        cc.id as card_id,
        cc.name as name,
        cc.supertype,
        cc.types,
        cc.rarity,
        cc.set_id as set_code,
        cc.set_name,
        cc.number as collector_number,
        cc.image_url,
        cc.price_trend,
        cc.price_normal,
        cc.price_holofoil
      FROM collection c
      JOIN card_cache cc ON c.card_id = cc.id
      WHERE c.user_id = ?";

// ---------------------------------------------------------------------------
// JS value helpers local to this group
// ---------------------------------------------------------------------------

/// The destructuring `const { format = 'csv', ecosystem = 'internal' } =
/// req.query` keeps `ecosystem` only when JS-truthy: arrays/objects are
/// truthy, an empty string falls through to the format fallback.
fn eco_is_selected(eco_val: &QsVal) -> bool {
    match eco_val {
        QsVal::Scalar(s) => !s.is_empty(),
        QsVal::Array(_) | QsVal::Obj | QsVal::Missing => true,
    }
}

/// sendExport's branch test: `String(format).toLowerCase() === 'json'`.
fn fmt_is_json(fmt_val: &QsVal) -> bool {
    match fmt_val {
        QsVal::Scalar(s) => s.to_lowercase() == "json",
        QsVal::Array(a) => a.join(",").to_lowercase() == "json",
        QsVal::Obj | QsVal::Missing => false, // '[object object]' / absent
    }
}

/// GET /api/export's targetFormat: the selected ecosystem, else a non-empty
/// format, else `'internal'`.
fn get_target_format(eco_val: &QsVal, fmt_val: &QsVal) -> String {
    if eco_is_selected(eco_val) {
        match eco_val {
            QsVal::Scalar(s) => s.to_lowercase(),
            _ => "internal".into(),
        }
    } else {
        match fmt_val {
            QsVal::Scalar(s) if !s.is_empty() => s.to_lowercase(),
            _ => "internal".into(),
        }
    }
}

/// `entryIds = [...new Set(ids.map(Number).filter(Number.isInteger))]` —
/// dedup keys are the JS `String(num)` forms, matching the Set-of-strings.
fn dedup_entry_ids(ids: &[Value]) -> Vec<Value> {
    let mut entry_ids = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for id in ids {
        let Some(n) = js_number_as_f64(id) else {
            continue;
        };
        if !n.is_finite() || n.fract() != 0.0 {
            continue; // Number.isInteger
        }
        let key = js_string(&num_out(n));
        if seen.insert(key) {
            entry_ids.push(num_out(n));
        }
    }
    entry_ids
}

/// SB011 / `clippy::fn_params_excessive_bools`: the export body kind,
/// replacing `send_export`'s `is_json: bool` parameter (enum over bool).
#[derive(Clone, Copy)]
enum ExportBodyKind {
    Json,
    Csv,
}

// ---------------------------------------------------------------------------
// exportRows
// ---------------------------------------------------------------------------

fn export_rows_blocking(
    conn: &rusqlite::Connection,
    user_id: i64,
    entry_ids: Option<&[Value]>,
) -> Result<Vec<Map<String, Value>>, rusqlite::Error> {
    let raw: Vec<Map<String, Value>> = match entry_ids {
        None => rows_map(conn, EXPORT_SELECT, &[SqlValue::Integer(user_id)])?,
        Some(ids) => {
            let mut raw = Vec::new();
            for chunk in ids.chunks(500) {
                let placeholders = vec!["?"; chunk.len()].join(",");
                let sql = format!("{EXPORT_SELECT} AND c.id IN ({placeholders})");
                let mut params = vec![SqlValue::Integer(user_id)];
                params.extend(chunk.iter().map(json_to_sql_value));
                raw.extend(rows_map(conn, &sql, &params)?);
            }
            // order = first-seen position of String(id) in entry_ids
            let mut order: HashMap<String, usize> = HashMap::new();
            for (i, id) in ids.iter().enumerate() {
                order.entry(js_string(id)).or_insert(i);
            }
            raw.sort_by_key(|r| {
                order
                    .get(&js_to_string_opt(r.get("entry_id")))
                    .copied()
                    .unwrap_or(0)
            });
            raw
        }
    };
    Ok(raw
        .into_iter()
        .map(|row| {
            let price_trend = row.get("price_trend").cloned();
            let price_normal = row.get("price_normal").cloned();
            let price_holofoil = row.get("price_holofoil").cloned();
            // `{ entry_id, price_trend, price_normal, price_holofoil, ...keep }`
            // — destructure-rest KEEPS the original column order. Build it by
            // filtering: serde_json's preserve_order Map::remove is
            // swap_remove-based and would shuffle the surviving keys.
            let mut resolved = Map::new();
            for (k, v) in row {
                if matches!(
                    k.as_str(),
                    "entry_id" | "price_trend" | "price_normal" | "price_holofoil"
                ) {
                    continue;
                }
                resolved.insert(k.clone(), v.clone());
            }
            // resolveCardPrice input: {price_trend, price_normal, price_holofoil, ...keep}
            let mut card_input = Map::new();
            card_input.insert("price_trend".into(), price_trend.unwrap_or(Value::Null));
            card_input.insert("price_normal".into(), price_normal.unwrap_or(Value::Null));
            card_input.insert(
                "price_holofoil".into(),
                price_holofoil.unwrap_or(Value::Null),
            );
            for (k, v) in &resolved {
                card_input.insert(k.clone(), v.clone());
            }
            let mut out = resolved;
            out.insert(
                "market_price".into(),
                resolve_card_price_for_export(&card_input),
            );
            out
        })
        .collect())
}

// ---------------------------------------------------------------------------
// sendExport — res.set + res.json/res.send twin (Express default ETag,
// 304 replay, charset=utf-8, global compression()).
// ---------------------------------------------------------------------------

fn send_export_bytes(
    headers: &HeaderMap,
    raw: Vec<u8>,
    content_type: &str,
    disposition: String,
) -> Response {
    let tag = body_etag(&raw);
    if fresh_allows_304(headers) {
        if let Some(inm) = headers.get("if-none-match").and_then(|v| v.to_str().ok()) {
            if etag_matches(Some(inm), &tag) {
                // res.send's 304 strip removes Content-Type/Length but keeps
                // the headers sendExport set + the ETag.
                return Response::builder()
                    .status(StatusCode::NOT_MODIFIED)
                    .header(axum::http::header::ETAG, &tag)
                    .header("content-disposition", &disposition)
                    .body(Body::empty())
                    // The disposition embeds the caller's ecosystem string; a
                    // control char makes it an invalid header (Node's setHeader
                    // throws -> 500), so answer the shared 500 instead of panicking.
                    .unwrap_or_else(|_| crate::collection_writes::internal_error());
            }
        }
    }
    let ae = headers
        .get(axum::http::header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok());
    let use_gzip = wants_encoding(ae, "gzip", raw.len());
    let bytes = if use_gzip {
        Body::from(gzip_bytes(&raw))
    } else {
        Body::from(raw)
    };
    let mut b = Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, content_type)
        .header("content-disposition", disposition)
        .header(axum::http::header::ETAG, tag);
    if use_gzip {
        b = b
            .header(axum::http::header::CONTENT_ENCODING, "gzip")
            .header(axum::http::header::VARY, "Accept-Encoding");
    }
    // Invalid disposition (control chars in the ecosystem) -> shared 500, as above.
    b.body(bytes)
        .unwrap_or_else(|_| crate::collection_writes::internal_error())
}

fn send_export(
    headers: &HeaderMap,
    rows: &[Map<String, Value>],
    kind: ExportBodyKind,
    target_format: &str,
    base: &str,
) -> Response {
    match kind {
        ExportBodyKind::Json => {
            let body = serde_json::to_vec(&Value::Array(
                rows.iter().cloned().map(Value::Object).collect(),
            ))
            // INFALLIBLE: serializing a serde_json::Value (string keys only) cannot fail
            .expect("Value serializes");
            send_export_bytes(
                headers,
                body,
                "application/json; charset=utf-8",
                format!("attachment; filename={base}_{target_format}.json"),
            )
        }
        ExportBodyKind::Csv => {
            let csv = generate_export_csv(rows, target_format);
            send_export_bytes(
                headers,
                csv.into_bytes(),
                "text/csv; charset=utf-8",
                format!("attachment; filename={base}_{target_format}.csv"),
            )
        }
    }
}

// ---------------------------------------------------------------------------
// GET /api/export
// ---------------------------------------------------------------------------

/// GET /api/export — routes/importExport.js GET /export.
pub async fn route_export(State(st): State<AppState>, req: Request) -> Response {
    if !st.owns("export") {
        return crate::proxy(State(st), req).await;
    }
    if req.method() != Method::GET {
        return crate::collection_writes::unowned(st, req).await;
    }
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st), req).await;
    };
    let headers: HeaderMap = req.headers().clone();
    let token = bearer_token(&headers).map(str::to_string);
    let user = match authenticate_async(&pool, token.as_deref(), true).await {
        Ok(u) => u,
        Err(res) => return res,
    };
    let query = req.uri().query().map(str::to_string);

    // const { format = 'csv', ecosystem = 'internal' } = req.query
    // — qs arrays/objects on the SELECTED value would hit a bare
    // .toLowerCase() BEFORE the try (uncaught → Node process exit); the
    // honest answer for those is Node's own.
    let eco_val = match qs_get(query.as_deref(), "ecosystem") {
        QsVal::Missing => QsVal::Scalar("internal".into()),
        v => v,
    };
    let fmt_val = match qs_get(query.as_deref(), "format") {
        QsVal::Missing => QsVal::Scalar("csv".into()),
        v => v,
    };
    let eco_selected = eco_is_selected(&eco_val);
    if !eco_selected {
        // targetFormat falls through to `format || 'internal'` — an array/
        // object format would crash the same way.
        match &fmt_val {
            QsVal::Array(_) | QsVal::Obj => {
                if st.cfg.node_upstream.is_empty() {
                    return node_crash_divergence("GET /api/export format array/object");
                }
                return replay_get(st, &headers, "/api/export", query).await;
            }
            _ => {}
        }
    } else if matches!(eco_val, QsVal::Array(_) | QsVal::Obj) {
        if st.cfg.node_upstream.is_empty() {
            return node_crash_divergence("GET /api/export ecosystem array/object");
        }
        return replay_get(st, &headers, "/api/export", query).await;
    }
    let target_format = get_target_format(&eco_val, &fmt_val);
    // sendExport's branch test is String(format).toLowerCase() === 'json'.
    let kind = if fmt_is_json(&fmt_val) {
        ExportBodyKind::Json
    } else {
        ExportBodyKind::Csv
    };

    let db = pool;
    let uid = user.id;
    let rows = match tokio::task::spawn_blocking(move || -> Result<_, rusqlite::Error> {
        let conn = db.get()?;
        export_rows_blocking(&conn, uid, None)
    })
    .await
    {
        Ok(Ok(rows)) => rows,
        // Node's catch answers {error:'Export failed', message:<sqlite
        // text>}; hybrid lets Node author it, standalone synthesizes it.
        Ok(Err(e)) if st.cfg.node_upstream.is_empty() => {
            return export_failed(&node_sqlite_message(&e))
        }
        Err(_) if st.cfg.node_upstream.is_empty() => {
            return crate::collection_writes::internal_error()
        }
        _ => return replay_get(st, &headers, "/api/export", query).await,
    };
    send_export(&headers, &rows, kind, &target_format, "scrybox_collection")
}

// ---------------------------------------------------------------------------
// POST /api/export
// ---------------------------------------------------------------------------

/// POST /api/export — routes/importExport.js POST /export. normalJson is
//  mounted above the auth gate, so body outcomes answer BEFORE auth.
pub async fn route_export_post(State(st): State<AppState>, req: Request) -> Response {
    if !st.owns("export") {
        return crate::proxy(State(st), req).await;
    }
    if req.method() != Method::POST {
        return crate::collection_writes::unowned(st, req).await;
    }
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st), req).await;
    };
    let headers: HeaderMap = req.headers().clone();
    let (body_req, early) = crate::precons::read_json_body(req, NORMAL_BODY_LIMIT).await;
    if let Some(res) = early {
        return res;
    }
    let token = bearer_token(&headers).map(str::to_string);
    let user = match authenticate_async(&pool, token.as_deref(), false).await {
        Ok(u) => u,
        Err(res) => return res,
    };
    // `req.body || {}` — a top-level array destructures to undefined fields.
    let body_obj: Map<String, Value> = body_req.as_object().cloned().unwrap_or_default();

    // if (!Array.isArray(body.entry_ids) || body.entry_ids.length === 0 ||
    //     body.entry_ids.length > 200000 || !Number.isInteger(body.entry_ids.length))
    let ids = match body_obj.get("entry_ids") {
        Some(Value::Array(a)) if !a.is_empty() && a.len() <= 200_000 => a.clone(),
        _ => {
            let mut m = Map::new();
            m.insert(
                "error".into(),
                Value::String("entry_ids must be a non-empty array".into()),
            );
            return crate::precons::json_response(StatusCode::BAD_REQUEST, &m);
        }
    };
    // entryIds = [...new Set(ids.map(Number).filter(Number.isInteger))]
    let entry_ids = dedup_entry_ids(&ids);
    if entry_ids.is_empty() {
        let mut m = Map::new();
        m.insert(
            "error".into(),
            Value::String("entry_ids must be integers".into()),
        );
        return crate::precons::json_response(StatusCode::BAD_REQUEST, &m);
    }

    // format default 'csv'; targetFormat = String(ecosystem || 'internal')
    let fmt = body_obj
        .get("format")
        .cloned()
        .unwrap_or(Value::String("csv".into()));
    let kind = if js_string(&fmt).to_lowercase() == "json" {
        ExportBodyKind::Json
    } else {
        ExportBodyKind::Csv
    };
    let target_format = match body_obj.get("ecosystem") {
        Some(v) if truthy(v) => js_string(v).to_lowercase(),
        _ => "internal".into(),
    };

    let db = pool;
    let uid = user.id;
    let rows = match tokio::task::spawn_blocking(move || -> Result<_, rusqlite::Error> {
        let conn = db.get()?;
        export_rows_blocking(&conn, uid, Some(&entry_ids))
    })
    .await
    {
        Ok(Ok(rows)) => rows,
        Ok(Err(e)) if st.cfg.node_upstream.is_empty() => {
            return export_failed(&node_sqlite_message(&e))
        }
        Err(_) if st.cfg.node_upstream.is_empty() => {
            return crate::collection_writes::internal_error()
        }
        _ => return replay_post(st, &headers, "/api/export", &body_req).await,
    };
    send_export(&headers, &rows, kind, &target_format, "scrybox_view")
}
