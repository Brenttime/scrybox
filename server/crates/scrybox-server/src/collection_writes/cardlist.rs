use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value};
use std::fmt::Write as _;
use std::sync::Arc;

use crate::auth::authenticate_async;
use crate::auth::bearer_token;
use crate::collection::body_etag;
use crate::collection::etag_matches;
use crate::db::DbPool;
use crate::AppState;

use super::entry::handle_entry;
use super::helpers::get_i64;
use super::helpers::get_rows_map;
use super::helpers::internal_error;
use super::helpers::is_json_ct;
use super::helpers::js_parse_int_v;
use super::helpers::js_to_string;
use super::helpers::json_error;
use super::helpers::node_exact;
use super::helpers::parse_body;
use super::helpers::read_parts;
use super::helpers::too_large;
use super::helpers::tr;
use super::helpers::unowned;
use super::helpers::BodyOutcome;
use super::helpers::WriteError;
use super::BODY_NORMAL;

/// `GET /collection/cardlist` — routes/collection.js:349.
pub async fn handle_cardlist(State(st): State<AppState>, req: Request) -> Response {
    if req.method() != Method::GET {
        // Express: `PUT|DELETE /collection/:id` also matches this literal
        // segment (id = 'cardlist'). Standalone answers that route natively.
        if st.cfg.node_upstream.is_empty()
            && (req.method() == Method::PUT || req.method() == Method::DELETE)
        {
            return handle_entry(Path("cardlist".to_string()), State(st), req).await;
        }
        return unowned(st, req).await;
    }
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st), req).await;
    };
    let (parts, bytes, oversize) = read_parts(req, BODY_NORMAL).await;
    if oversize && is_json_ct(&parts.headers) {
        return too_large();
    }
    let headers = parts.headers.clone();
    let uri = parts.uri.clone();

    match parse_body(&headers, &bytes) {
        BodyOutcome::TooLarge => return too_large(),
        BodyOutcome::Invalid => return internal_error(),
        BodyOutcome::Parsed(_) => {}
    }

    let token = bearer_token(&headers).map(ToString::to_string);
    let user = match authenticate_async(&pool, token.as_deref(), true).await {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };

    match cardlist(&pool, user.id, &uri, &headers).await {
        Ok(resp) => resp,
        Err(e) => {
            tracing::error!(error = ?e, "cardlist failed");
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to build card list",
            )
        }
    }
}

/// shared/`cardListText.js` `norm`: `String(v == null ? "" : v).trim()`
/// (JS `''` empty string for null/undefined).
fn norm(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(x) => js_to_string(Some(x)).trim().to_string(),
    }
}

/// Line style for the exported card list (Node's `?style=detailed` flag).
#[derive(Clone, Copy, PartialEq, Eq)]
enum CardListFormat {
    Summary,
    Detailed,
}

/// `shared/cardListText.js` `buildCardListText`, over exactly the selected
/// columns (no `set_code`/`collector_number` on these rows).
fn card_list_lines(rows: &[Map<String, Value>], format: CardListFormat) -> Vec<String> {
    let mut lines: Vec<String> = Vec::with_capacity(rows.len());
    for r in rows {
        let qty = js_parse_int_v(r.get("quantity")).unwrap_or(1);
        if qty <= 0 {
            continue;
        }
        let name = norm(r.get("name"));
        let line = if format == CardListFormat::Detailed {
            let set = r.get("set_id").map_or(String::new(), |v| {
                if tr(Some(v)) {
                    js_to_string(Some(v)).trim().to_uppercase()
                } else {
                    String::new()
                }
            });
            let num = norm(r.get("number"));
            let mut l = name;
            if !set.is_empty() {
                // INFALLIBLE: writing to a String-backed formatter never fails.
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "String formatter is infallible"
                )]
                let _ = write!(l, " ({set})");
            }
            if !num.is_empty() {
                // INFALLIBLE: writing to a String-backed formatter never fails.
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "String formatter is infallible"
                )]
                let _ = write!(l, " {num}");
            }
            format!("{qty} {l}")
        } else {
            format!("{qty} {name}")
        };
        lines.push(line);
    }
    lines
}

/// Node: req.query.style === 'detailed' ? 'detailed' : 'plain'.
fn cardlist_format(uri: &Uri) -> CardListFormat {
    let style = uri
        .query()
        .map(|q| {
            form_urlencoded::parse(q.as_bytes())
                .find(|(k, _)| k == "style")
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default()
        })
        .unwrap_or_default();
    if style == "detailed" {
        CardListFormat::Detailed
    } else {
        CardListFormat::Summary
    }
}

async fn cardlist(
    pool: &Arc<DbPool>,
    user_id: i64,
    uri: &Uri,
    headers: &HeaderMap,
) -> Result<Response, WriteError> {
    let conn = pool.get_async().await?;
    // Node: `Number(unresolved && unresolved.count) > 0` — count is always
    // numeric from COUNT(*).
    let count = get_i64(
        &conn,
        "SELECT COUNT(*) AS count
         FROM collection c
         LEFT JOIN card_cache cc ON cc.id = c.card_id
         WHERE c.user_id = ?1 AND c.quantity > 0 AND cc.id IS NULL",
        &[SqlValue::Integer(user_id)],
    )?
    .unwrap_or(0);
    if count > 0 {
        return Ok(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "The collection contains cards whose details are unavailable. Repair their metadata before exporting.",
        ));
    }
    let detailed = cardlist_format(uri);

    let rows = get_rows_map(
        &conn,
        "SELECT c.quantity, cc.name, cc.set_id, cc.number
         FROM collection c
         JOIN card_cache cc ON c.card_id = cc.id
         WHERE c.user_id = ?1 AND c.quantity > 0
         ORDER BY c.added_at DESC, c.id DESC",
        &[SqlValue::Integer(user_id)],
    )?;

    // shared/cardListText.js buildCardListText, over exactly the selected
    // columns (no set_code/collector_number on these rows).
    let lines = card_list_lines(&rows, detailed);
    let text = lines.join("\n");
    let bytes = text.into_bytes();
    let tag = body_etag(&bytes);

    // Express send(): a matching If-None-Match answers 304, and express
    // strips Content-Type/Content-Length on 304 while keeping the ETag.
    let inm = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok());
    if inm.is_some_and(|inm| etag_matches(Some(inm), &tag)) {
        return Ok((
            StatusCode::NOT_MODIFIED,
            // INFALLIBLE: body/stat ETags are quoted hex/base64 (visible ASCII), always valid header values
            [(
                header::ETAG,
                HeaderValue::from_str(&tag).expect("etag header"),
            )],
        )
            .into_response());
    }
    Ok((
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            ),
            // INFALLIBLE: body/stat ETags are quoted hex/base64 (visible ASCII), always valid header values
            (
                header::ETAG,
                HeaderValue::from_str(&tag).expect("etag header"),
            ),
        ],
        Body::from(bytes),
    )
        .into_response())
}

#[cfg(test)]
mod worker_park_tests {
    //! LANE-A iter-14 (M5 family, audit follow-up to iter-13's search/health
    //! root-catch): the per-request checkouts on the collection WRITE
    //! handlers' hot paths — the `cardlist` probe below stands in for the
    //! whole converted set (`handle_cardlist`/`handle_entry`/`handle_bulk`/
    //! `handle_add`/`handle_bulk_add` and their helpers) — must not park the
    //! runtime worker on the `DbPool` live cap. During the iter-78/81/82/83/12
    //! bench freezes the workers themselves blocked in `pool.get()` while
    //! the multi-leg builds held every live slot. `cardlist` now checks out
    //! via `DbPool::get_async()` (idle-pop on the worker, blocking-pool hop
    //! on miss), so a capped pool can only ever stall the BLOCKING pool.
    //! RED before the conversion (measured): with `pool.get()` restored in
    //! `cardlist`, the 150 ms heartbeat never fires and the test panics.

    use super::*;
    use crate::db::{DbPool, PoolConfig};
    use axum::http::Uri;

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn cardlist_never_parks_a_runtime_worker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cardlist-park.db");
        // DbPool opens READ_WRITE without CREATE — the file must exist.
        rusqlite::Connection::open(&path).unwrap();
        let pool = Arc::new(
            DbPool::open_with(
                &path,
                PoolConfig {
                    max: 1,
                    cache_kb: 2048,
                    mmap_kb: 0,
                    live_max: 1,
                },
            )
            .unwrap(),
        );
        {
            let c = pool.get().unwrap();
            c.execute_batch(
                "CREATE TABLE collection (id INTEGER PRIMARY KEY, card_id INTEGER, user_id INTEGER, quantity INTEGER, added_at TEXT);
                 CREATE TABLE card_cache (id INTEGER PRIMARY KEY, name TEXT, set_id TEXT, number TEXT);
                 INSERT INTO collection (card_id, user_id, quantity, added_at) VALUES (1, 1, 2, '2026-01-01');
                 INSERT INTO card_cache (id, name, set_id, number) VALUES (1, 'Sol Ring', 'm19', '1');",
            )
            .unwrap();
        }
        // Occupy the only live slot: idle empty, live == live_max. Any
        // further get() parks its calling thread on the live-cap Condvar.
        let held = pool.get_owned().unwrap();
        std::thread::spawn(move || {
            // Release at 1.2 s so a RED run FAILS (the parked worker wakes,
            // the runtime joins) instead of deadlocking the test binary.
            std::thread::sleep(std::time::Duration::from_millis(1200));
            drop(held);
        });

        let p1 = Arc::clone(&pool);
        let probe = tokio::spawn(async move {
            cardlist(
                &p1,
                1,
                &Uri::from_static("/api/collection/cardlist"),
                &HeaderMap::new(),
            )
            .await
        });
        let beat = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        });
        // Drive from the test's main (NON-worker) thread: if the probe
        // parked the sole worker, the 150 ms heartbeat can never fire.
        // (Build the timeout futures INSIDE the runtime context —
        // tokio::time::timeout registers its timer at construction.)
        tokio::time::timeout(std::time::Duration::from_millis(400), beat)
            .await
            .expect("cardlist parked the runtime worker (heartbeat starved)")
            .expect("heartbeat task panicked");
        let resp = tokio::time::timeout(std::time::Duration::from_secs(5), probe)
            .await
            .expect("cardlist never completed after the cap released")
            .unwrap()
            .unwrap();
        assert!(
            resp.status().is_success(),
            "cardlist must answer through the async checkout"
        );
    }
}
