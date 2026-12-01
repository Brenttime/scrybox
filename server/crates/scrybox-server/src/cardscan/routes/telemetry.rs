//! POST /api/cardscan/telemetry — local JSONL sink (NO sidecar leg).

use std::io::Write;
use std::sync::OnceLock;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value};

use crate::collection_writes::node_exact;
use crate::mfx_payload::js_to_string;
use crate::AppState;

use super::{authed, forward_or_500, owns, replay, Access};
use crate::cardscan::body::{content_type, parse_telemetry_body};
use crate::cardscan::js::truthy;
use crate::cardscan::respond::{chrono_day, chrono_iso, js_stringify, res_json};

/// The Node telemetry handler slices to the first 200 records.
const TELEMETRY_RECORDS_CAP: usize = 200;
/// The JSONL file cap Node's `stat()` arm enforces before appending.
const TELEMETRY_FILE_CAP: usize = 50 * 1024 * 1024;

/// POST /api/cardscan/telemetry — local JSONL sink (NO sidecar leg).
pub async fn handle_telemetry(State(st): State<AppState>, req: Request) -> Response {
    if req.method() != Method::POST || !owns(&st) {
        return crate::proxy(State(st), req).await;
    }
    let uid = match authed(&st, req.headers(), Access::Write).await {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    // REVIEW-auth H1: capped stream read at the route's Node parser ceiling.
    let (parts, bytes, oversize) =
        crate::cards_tags::read_body(req, crate::collection_writes::BODY_TELEMETRY).await;
    if oversize && telemetry_ct_is_parsed(&parts.headers) {
        return crate::collection_writes::too_large();
    }
    let Ok(body) = parse_telemetry_body(&parts.headers, &bytes) else {
        let headers = parts.headers.clone();
        return forward_or_500(&st, replay(parts, bytes, headers)).await;
    };
    if telemetry_disabled() {
        return StatusCode::NO_CONTENT.into_response();
    }
    let records = telemetry_records(&body);
    if records.is_empty() {
        return res_json(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({"ok":false,"error":"No records"}),
        );
    }
    let lines = telemetry_lines(&body, &records, uid, &parts.headers);
    // Node's promise chain: mkdir → stat(size) → append (skipped over cap)
    // → 204; any failure → 500 {}. A skip-over-cap still 204s.
    if append_telemetry(&telemetry_dir(&st), &lines).await {
        StatusCode::NO_CONTENT.into_response()
    } else {
        res_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &serde_json::json!({"ok":false}),
        )
    }
}

/// `process.env.SCAN_TELEMETRY === '0'` — reads the env per request, the
/// way Node's handler does.
fn telemetry_disabled() -> bool {
    std::env::var("SCAN_TELEMETRY").is_ok_and(|v| v == "0")
}

/// The `body.records` slice: first `TELEMETRY_RECORDS_CAP` entries of a
/// JSON array, empty otherwise.
fn telemetry_records(body: &Value) -> Vec<Value> {
    match body.get("records") {
        Some(Value::Array(a)) => a.iter().take(TELEMETRY_RECORDS_CAP).cloned().collect(),
        _ => vec![],
    }
}

/// Content types telemetry's own `express.json` arm would have parsed; an
/// oversize body of either type is Node's 413.
fn telemetry_ct_is_parsed(headers: &HeaderMap) -> bool {
    let first = content_type(headers)
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(first.as_str(), "application/json" | "text/plain")
}

/// The JSONL payload: one `JSON.stringify`'d object per record, spreading
/// the shared meta (user, session, platform?, device?, ua) then the record
/// keys, with a fresh recv stamp per line.
fn telemetry_lines(body: &Value, records: &[Value], uid: i64, headers: &HeaderMap) -> String {
    let ua = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .chars()
        .take(200)
        .collect::<String>();
    let session = match body.get("session") {
        Some(v) if truthy(Some(v)) => js_to_string(v).chars().take(20).collect(),
        _ => String::new(),
    };
    let mut lines = String::new();
    for r in records {
        let mut m = Map::new();
        m.insert("user".into(), serde_json::json!(uid));
        m.insert("session".into(), Value::String(session.clone()));
        // `JSON.stringify` drops undefined: only present keys ride.
        if let Some(v) = body.get("platform") {
            m.insert("platform".into(), v.clone());
        }
        if let Some(v) = body.get("device") {
            m.insert("device".into(), v.clone());
        }
        m.insert("ua".into(), Value::String(ua.clone()));
        if let Value::Object(o) = r {
            for (k, v) in o {
                m.insert(k.clone(), v.clone());
            }
        }
        m.insert("recv".into(), Value::String(chrono_iso())); // fresh Date per record
                                                              // `JSON.stringify`({...meta, ...r, recv}) — canonical numbers, and
                                                              // undefined slots (absent keys) never enter the object.
        lines.push_str(&js_stringify(&Value::Object(m)));
        lines.push('\n');
    }
    lines
}

/// Append the JSONL lines to today's file on the blocking pool, reproducing
/// Node's mkdir → stat(cap check) → append chain; true = the 204 verdict
/// (including a skip-over-cap), false = the 500 verdict.
async fn append_telemetry(dir: &std::path::Path, lines: &str) -> bool {
    let day = chrono_day();
    let dir_c = dir.to_path_buf();
    let file = dir.join(format!("{day}.jsonl"));
    let lines_c = lines.to_string();
    let file_c = file;
    tokio::task::spawn_blocking(move || {
        if std::fs::create_dir_all(&dir_c).is_err() {
            return false;
        }
        let size = std::fs::metadata(&file_c).map_or(0, |m| m.len() as usize);
        if size + lines_c.len() > TELEMETRY_FILE_CAP {
            return true;
        }
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&file_c)
        {
            Ok(mut f) => f.write_all(lines_c.as_bytes()).is_ok(),
            Err(_) => false,
        }
    })
    .await
    .unwrap_or(false)
}

fn telemetry_dir(st: &AppState) -> std::path::PathBuf {
    // `SCAN_TELEMETRY_DIR` || <repo>/database/scan-telemetry — module-load
    // snapshot like Node's top-level const; for the container that is the
    // DB dir, so mirror the rules-cache convention (dirname(DB)).
    static DIR: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
    if let Some(d) = DIR
        .get_or_init(|| {
            std::env::var("SCAN_TELEMETRY_DIR")
                .ok()
                .filter(|d| !d.is_empty())
                .map(std::path::PathBuf::from)
        })
        .as_ref()
    {
        return d.clone();
    }
    st.cfg
        .db_path
        .as_ref()
        .and_then(|p| p.parent().map(|d| d.join("scan-telemetry")))
        .unwrap_or_else(|| std::path::PathBuf::from("scan-telemetry"))
}
