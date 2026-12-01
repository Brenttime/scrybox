// ---------------------------------------------------------------------------
// POST /api/cards/highlight
// ---------------------------------------------------------------------------

use std::collections::HashSet;

use axum::{
    extract::{Request, State},
    http::{header, Method, StatusCode},
    response::Response,
};
use serde_json::Value;

use crate::collection_writes;
use crate::decks_reads::js_trim;
use crate::mfx_payload::js_truthy;
use crate::AppState;

use super::{
    err_json, fetch_window, gate_core, is_js_ws, js_len, js_str, local_base, obj, replay_post_raw,
    res_json, Cond, WinErr, WindowRequest,
};

/// `stats.js` `HIGHLIGHT_CHUNK`.
const HIGHLIGHT_CHUNK: usize = 100;

/// The bare-word gate a query must clear for native answering: ASCII
/// alphanumerics and JS whitespace only, and no standalone `or`/`and`
/// (tokenize.js:331 matches /^or|and$/i). With that, the tokenizer can
/// only produce bare name leaves — analyze(q) cannot throw.
pub fn safe_free_text(q: &str) -> bool {
    if q.is_empty()
        || !q.chars().any(|c| !is_js_ws(c))
        || !q.chars().all(|c| c.is_ascii_alphanumeric() || is_js_ws(c))
    {
        return false;
    }
    q.split(is_js_ws).all(|t| {
        let l = t.to_ascii_lowercase();
        l != "or" && l != "and"
    })
}

/// `analyze(q)`'s `QuerySyntaxError` message, from local-scryfall's parser
/// (via scryq). None = the query parses (the engine decides).
pub fn provable_syntax_error(q: &str) -> Option<String> {
    crate::collq::syntax_reject(q)
}

/// `stats.js` `exact`: `!"${n.replace(/\\/g,'\\\\').replace(/"/g,'\\"')}"`.
pub(super) fn exact_name_query(n: &str) -> String {
    format!("!\"{}\"", n.replace('\\', "\\\\").replace('"', "\\\""))
}

/// express.json(strict) verdict for the raw request body.
enum BodyVerdict {
    /// `req.body` destructures (object/array) or stays undefined.
    Parsed(Option<Value>),
    /// A ready-to-send error response (Node-free strict-mode `SyntaxError`).
    Respond(Response),
    /// Malformed / strict-rejected JSON: replay the raw bytes to Node.
    ReplayNode,
}

/// Whether the request carried a JSON content type (express.json's check).
#[derive(Clone, Copy)]
enum JsonContentType {
    Yes,
    No,
}

/// Whether the deployment runs without a Node upstream.
#[derive(Clone, Copy)]
enum NodeUpstream {
    Free,
    Present,
}

/// express.json(strict) verdicts:
///  - non-JSON content type / empty body → req.body stays undefined →
///    `req.body?.q` is undefined → q='' → the 400 downstream (natively —
///    that IS Node's answer);
///  - JSON object/array → normal destructuring (array: .q/.names
///    undefined → same 400);
///  - malformed JSON or a strict-rejected scalar → body-parser's
///    error-middleware path → replay the raw bytes to Node verbatim.
fn highlight_body_json(
    bytes: &[u8],
    content_type: JsonContentType,
    upstream: NodeUpstream,
) -> BodyVerdict {
    let json_ct = matches!(content_type, JsonContentType::Yes);
    if !json_ct || bytes.is_empty() {
        return BodyVerdict::Parsed(None);
    }
    match serde_json::from_slice::<Value>(bytes) {
        Ok(v @ (Value::Object(_) | Value::Array(_))) => BodyVerdict::Parsed(Some(v)),
        // Node-free: body-parser's error reaches the global handler —
        // strict-mode SyntaxError → `500 {error:'Internal server error'}`.
        _ if matches!(upstream, NodeUpstream::Free) => BodyVerdict::Respond(err_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error",
        )),
        Ok(_) | Err(_) => BodyVerdict::ReplayNode,
    }
}

/// `isJsonContentType`: lowercased, spaces stripped, `application/json`
/// prefix (what express.json's type checker accepts).
fn is_json_content_type(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.to_ascii_lowercase()
                .replace(' ', "")
                .starts_with("application/json")
        })
}

/// Body destructuring: `q` (trimmed) and the deduped `names` list
/// (`[...new Set(body.names.filter(n => typeof n==='string' && n.trim()))]`).
fn highlight_query_and_names(parsed: Option<&Value>) -> (String, Vec<String>) {
    // const q = typeof req.body?.q === 'string' ? req.body.q.trim() : ''
    let q = match parsed.and_then(|p| p.get("q")) {
        Some(Value::String(s)) => js_trim(s).to_string(),
        _ => String::new(),
    };
    let mut names: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(Value::Array(a)) = parsed.and_then(|p| p.get("names")) {
        for n in a {
            if let Value::String(s) = n {
                if !js_trim(s).is_empty() && seen.insert(s.clone()) {
                    names.push(s.clone());
                }
            }
        }
    }
    (q, names)
}

/// The route's 400 shape check (`q` 1-500 chars, `names` 1-1000).
fn highlight_shape_reject(q: &str, names: &[String]) -> Option<Response> {
    if q.is_empty() || js_len(q) > 500 || names.is_empty() || names.len() > 1000 {
        return Some(err_json(
            StatusCode::BAD_REQUEST,
            "q (1-500 chars) and names (1-1000) are required",
        ));
    }
    None
}

/// Chunked `fetchWindow` walk: for each `HIGHLIGHT_CHUNK` of names, ask the
/// sidecar for `(<q>) (<exact names or-joined>)` and collect the
/// lowercased full + front-side names it matched. Errors become the
/// route's ready-to-send response (400 / 404-shape / 502).
async fn matched_name_set(
    st: &AppState,
    base: &str,
    q: &str,
    names: &[String],
    wanted: &HashSet<String>,
) -> Result<HashSet<String>, Box<Response>> {
    let mut matched: HashSet<String> = HashSet::new();
    let mut start = 0usize;
    while start < names.len() {
        let end = (start + HIGHLIGHT_CHUNK).min(names.len());
        let chunk_q = names[start..end]
            .iter()
            .map(|n| exact_name_query(n))
            .collect::<Vec<_>>()
            .join(" or ");
        let chunk_len = (end - start) as i64;
        start = end;
        let full_q = format!("({q}) ({chunk_q})");
        let win = match fetch_window(
            st,
            &WindowRequest {
                base,
                q: &full_q,
                offset: 0,
                limit: chunk_len * 4,
                order: Some("name"),
            },
        )
        .await
        {
            Ok(w) => w,
            Err(WinErr::Status(s @ (400 | 422))) => {
                return Err(Box::new(err_json(
                    StatusCode::BAD_REQUEST,
                    &format!("Request failed with status code {s}"),
                )))
            }
            Err(WinErr::Status(404)) => {
                return Err(Box::new(res_json(
                    &obj(&[("names", Value::Array(vec![]))]),
                    &Cond::Post,
                )))
            }
            Err(_) => {
                return Err(Box::new(err_json(
                    StatusCode::BAD_GATEWAY,
                    "Search engine unavailable",
                )))
            }
        };
        for c in win.cards {
            // const full = String(c.name || '')
            let full = match c.get("name") {
                Some(v) if js_truthy(Some(v)) => js_str(v),
                _ => String::new(),
            };
            let front = full.split(" // ").next().unwrap_or("");
            let lf = full.to_lowercase();
            let lfr = front.to_lowercase();
            if wanted.contains(&lf) {
                matched.insert(lf);
            }
            if wanted.contains(&lfr) {
                matched.insert(lfr);
            }
        }
    }
    Ok(matched)
}

/// Keeps the requested names whose full or front-face name matched.
fn highlighted_names(names: Vec<String>, matched: &HashSet<String>) -> Vec<Value> {
    names
        .into_iter()
        .filter(|n| {
            let ln = n.to_lowercase();
            if matched.contains(&ln) {
                return true;
            }
            let front = n.split(" // ").next().unwrap_or("").to_lowercase();
            matched.contains(&front)
        })
        .map(Value::String)
        .collect()
}

pub async fn handle_highlight(State(st): State<AppState>, req: Request) -> Response {
    if !st.owns("cards_meta") || req.method() != Method::POST || st.db.is_none() {
        return crate::proxy(State(st), req).await;
    }
    let headers = req.headers().clone();
    let (_pool, _cond, _uid) = match gate_core(&st, &headers, &Method::POST) {
        Ok(v) => v,
        Err(res) => return *res,
    };

    let (_parts, bytes, oversize) =
        collection_writes::read_parts(req, collection_writes::BODY_NORMAL).await;
    let is_json_ct = is_json_content_type(&headers);
    if oversize && is_json_ct {
        // normalJson (1mb) ceiling exceeded: body-parser's entity.too.large
        // error-middleware answer — the same 413 the raw-bytes replay would
        // have produced from Node, minus buffering the whole stream first
        // (REVIEW-auth.md H1). Non-JSON content-types skip the parser: the
        // abandoned (empty) body parses as `req.body === undefined` below.
        return collection_writes::too_large();
    }
    let parsed = match highlight_body_json(
        &bytes,
        if is_json_ct {
            JsonContentType::Yes
        } else {
            JsonContentType::No
        },
        if st.cfg.node_upstream.is_empty() {
            NodeUpstream::Free
        } else {
            NodeUpstream::Present
        },
    ) {
        BodyVerdict::Parsed(p) => p,
        BodyVerdict::Respond(r) => return r,
        BodyVerdict::ReplayNode => {
            return replay_post_raw(&st, &headers, "/api/cards/highlight", &bytes).await
        }
    };

    let (q, names) = highlight_query_and_names(parsed.as_ref());
    if let Some(res) = highlight_shape_reject(&q, &names) {
        return res;
    }

    // analyze(q) validation gate: bare words provably never throw; anything
    // else is Node's grammar to judge (raw replay before any engine call).
    // Node-free: local-scryfall's parser (scryq) judges the query and a
    // syntax error answers 400 with the parser's message.
    if st.cfg.node_upstream.is_empty() && !safe_free_text(&q) {
        if let Some(msg) = provable_syntax_error(&q) {
            return err_json(StatusCode::BAD_REQUEST, &msg);
        }
    }
    if (!safe_free_text(&q) && !st.cfg.node_upstream.is_empty()) || local_base(&st).is_none() {
        return replay_post_raw(&st, &headers, "/api/cards/highlight", &bytes).await;
    }
    let Some(base) = local_base(&st) else {
        return replay_post_raw(&st, &headers, "/api/cards/highlight", &bytes).await;
    };

    let wanted: HashSet<String> = names.iter().map(|n| n.to_lowercase()).collect();
    let matched = match matched_name_set(&st, &base, &q, &names, &wanted).await {
        Ok(m) => m,
        Err(r) => return *r,
    };
    let out = highlighted_names(names, &matched);
    res_json(&obj(&[("names", Value::Array(out))]), &Cond::Post)
}
