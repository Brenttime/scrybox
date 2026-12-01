//! Admin catalog routes (admin.js catalogs block): list, build, progress,
//! stop.

use super::{
    authenticate, bearer_token, cvscan, header, js_to_string, json_response, last_result, list,
    node_exact, parse_outer_json, start, state, stop, truthy, AppState, Body, JobCore, LangEntry,
    Map, Method, Request, Response, StartOpts, State, StatusCode, Value,
};

fn json_error(status: StatusCode, msg: &str) -> Response {
    let mut m = Map::new();
    m.insert("error".into(), msg.into());
    json_response(status, &Value::Object(m))
}

/// normalJson twin (express.json 1 mb strict, runs BEFORE the admin auth
/// gate) — shared by the POST /build arm and the POST/PUT arms (identical
/// code in the Node chain). Ok(parsed value + rebuilt request); Err is the
/// response to return untouched (413/500/forward): content-length above the
/// cap answers the parser's 413 for JSON (REVIEW-auth.md H1), non-JSON skips
/// the parser (empty body, cleared content-length), and a stream error past
/// the cap forwards body-less for Node's own verdict.
#[expect(
    clippy::result_large_err,
    reason = "route-edge error type: the Response is what the caller returns anyway"
)]
async fn parse_body_like_node(st: &AppState, req: Request) -> Result<(Value, Request), Response> {
    let (mut parts, body) = req.into_parts();
    let cl_over_cap = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        .is_some_and(|n| n > crate::collection_writes::BODY_NORMAL);
    let bytes = match axum::body::to_bytes(body, crate::collection_writes::BODY_NORMAL + 1).await {
        Ok(b) => b,
        Err(_) if cl_over_cap && crate::collection_writes::is_json_ct(&parts.headers) => {
            return Err(crate::collection_writes::too_large());
        }
        Err(_) if cl_over_cap => {
            parts.headers.remove(header::CONTENT_LENGTH);
            axum::body::Bytes::new()
        }
        // Node-zero: a chunked stream past the cap is body-parser's
        // 413 for JSON; non-JSON skips the parser (empty body).
        Err(_)
            if st.cfg.node_upstream.is_empty()
                && crate::collection_writes::is_json_ct(&parts.headers) =>
        {
            return Err(crate::collection_writes::too_large());
        }
        Err(_) if st.cfg.node_upstream.is_empty() => {
            parts.headers.remove(header::CONTENT_LENGTH);
            axum::body::Bytes::new()
        }
        Err(_) => {
            parts.headers.remove(header::CONTENT_LENGTH);
            return Err(
                crate::proxy(State(st.clone()), Request::from_parts(parts, Body::empty())).await,
            );
        }
    };
    match parse_outer_json(&parts.headers, &bytes) {
        Ok(v) => Ok((v, Request::from_parts(parts, Body::from(bytes.to_vec())))),
        // Node-zero: normalJson SyntaxError → global handler 500.
        Err(()) if st.cfg.node_upstream.is_empty() => {
            Err(crate::collection_writes::internal_error())
        }
        Err(()) => Err(crate::proxy(
            State(st.clone()),
            Request::from_parts(parts, Body::from(bytes.to_vec())),
        )
        .await),
    }
}

/// `router.use(authenticateToken)` half of the admin gate. Err carries the
/// `authenticate` response for the caller's `node_exact` (the `requireAdmin`
/// 403s stay in the caller so the invalidate-on-write keeps its Node
/// position between the two middlewares).
#[expect(
    clippy::result_large_err,
    reason = "route-edge error type: the Response is what the caller returns anyway"
)]
fn authenticate_admin(st: &AppState, req: &Request) -> Result<crate::auth::AuthUser, Response> {
    let Some(pool) = st.db.clone() else {
        // Route guard above required st.db.is_some(); unreachable.
        return Err(crate::collection_writes::internal_error());
    };
    let headers = req.headers().clone();
    let token = bearer_token(&headers).map(ToString::to_string);
    authenticate(&pool, token.as_deref(), req.method() == Method::GET)
}

/// GET /api/admin/catalogs row payload: `list()` + progress + last.
fn catalogs_list_response(st: &AppState) -> Response {
    let Ok(conn) = open_conn(st) else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not list catalogs");
    };
    let model = st.model_dir.clone().or_else(cvscan::model_dir_pub);
    match list(&conn, model.as_deref(), "mtg") {
        Ok(catalogs) => {
            let mut m = Map::new();
            m.insert("catalogs".into(), catalogs);
            m.insert("progress".into(), state());
            m.insert("last".into(), last_result());
            json_response(StatusCode::OK, &Value::Object(m))
        }
        Err(e) => {
            tracing::error!("catalog list failed: {e}");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not list catalogs")
        }
    }
}

/// POST /api/admin/catalogs/build — the route's whole body, taking `st` and
/// `req` by value so the langs-missing forward can hand the untouched
/// request to the proxy like the Node chain does.
async fn catalogs_build_response(
    st: AppState,
    langs: Option<Vec<LangEntry>>,
    body_val: Value,
    req: Request,
) -> Response {
    let Some(langs) = langs else {
        // Node-zero: no languages table (SCRYBOX_SHARED_DIR unset —
        // Node's require() would have failed); nothing to forward to.
        if st.cfg.node_upstream.is_empty() {
            return crate::collection_writes::internal_error();
        }
        let (parts, _) = req.into_parts();
        return crate::proxy(State(st), Request::from_parts(parts, Body::empty())).await;
    };
    let sets = body_val
        .get("sets")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| js_to_string(Some(v))).collect())
        .unwrap_or_default();
    let opts = StartOpts {
        skip_cache: truthy(body_val.get("skipCache")),
        keep_going: false,
        sets,
    };
    let Some(db) = st.cfg.db_path.clone() else {
        return crate::collection_writes::internal_error();
    };
    let core = JobCore {
        db,
        model: st.model_dir.clone().or_else(cvscan::model_dir_pub),
        scry: std::sync::Arc::clone(&st.scry),
        memo: std::sync::Arc::clone(&st.scryfall_sets),
    };
    match start(
        core,
        &langs,
        body_val.get("game"),
        body_val.get("lang"),
        opts,
    ) {
        Ok(progress) => {
            let mut m = Map::new();
            m.insert("progress".into(), progress);
            json_response(StatusCode::OK, &Value::Object(m))
        }
        Err(e) => {
            let mut m = Map::new();
            m.insert("error".into(), e.into());
            m.insert("progress".into(), state());
            json_response(StatusCode::CONFLICT, &Value::Object(m))
        }
    }
}

/// GET /api/admin/catalogs/progress — progress + last.
fn progress_response() -> Response {
    let mut m = Map::new();
    m.insert("progress".into(), state());
    m.insert("last".into(), last_result());
    json_response(StatusCode::OK, &Value::Object(m))
}

/// POST /api/admin/catalogs/stop — stopped flag + post-stop progress.
fn stop_response() -> Response {
    let mut m = Map::new();
    m.insert("stopped".into(), stop().into());
    m.insert("progress".into(), state());
    json_response(StatusCode::OK, &Value::Object(m))
}

/// GET /api/admin/catalogs + /progress + POST /build + POST /stop.
pub async fn handle_catalogs(State(st): State<AppState>, mut req: Request) -> Response {
    if !(st.db.is_some()
        && (st.cfg.rust_routes.contains("*") || st.cfg.rust_routes.contains("catalog_build")))
    {
        return crate::proxy(State(st), req).await;
    }
    let path = req.uri().path().to_string();
    let is_get = req.method() == Method::GET;

    // server.js chain: normalJson (1 mb strict) runs BEFORE the admin
    // auth gate — parse first, Forward the untouched request on a parse
    // failure (Node's SyntaxError/413 page is authoritative). POST/PUT to
    // stop (or anything else) parses too: Node's router ignores the body
    // there but express.json still ran (empty parse), forward-safe.
    let body_val: Value = if req.method() == Method::POST || req.method() == Method::PUT {
        match parse_body_like_node(&st, req).await {
            Ok((v, r)) => {
                req = r;
                v
            }
            Err(res) => return res,
        }
    } else {
        Value::Object(Map::new())
    };

    // router.use(authenticateToken, requireAdmin) — 401/403 before route
    // matching, so before the method dispatch too.
    let user = match authenticate_admin(&st, &req) {
        Ok(u) => u,
        Err(res) => return node_exact(res).await,
    };
    // statsCache.invalidateOnWrite twin: Node bumps before requireAdmin.
    if !is_get {
        crate::stats::on_native_write(&st, user.id);
    }
    if user.via_api_key {
        return json_error(
            StatusCode::FORBIDDEN,
            "API keys cannot access admin endpoints. Use a login session.",
        );
    }
    if user.role.as_deref() != Some("admin") {
        return json_error(
            StatusCode::FORBIDDEN,
            "Access denied. Administrator privileges required.",
        );
    }

    let langs = crate::catalog_read::load_languages(&st);

    // express serves HEAD through router.get (Node-zero only; hybrid keeps
    // HEAD on Node).
    let method = if req.method() == Method::HEAD && st.cfg.node_upstream.is_empty() {
        Method::GET
    } else {
        req.method().clone()
    };
    match (method, path.as_str()) {
        (Method::GET, "/api/admin/catalogs") => catalogs_list_response(&st),
        (Method::GET, "/api/admin/catalogs/progress") => progress_response(),
        (Method::POST, "/api/admin/catalogs/build") => {
            catalogs_build_response(st, langs, body_val, req).await
        }
        (Method::POST, "/api/admin/catalogs/stop") => stop_response(),
        _ => {
            // Any other method/path on this prefix: Node's router owns the 404.
            // Node-zero: auth + requireAdmin ran above; no admin route
            // matches → finalhandler 404.
            if st.cfg.node_upstream.is_empty() {
                return crate::static_assets::express_default_404(req.method(), req.uri().path());
            }
            let (parts, _) = req.into_parts();
            crate::proxy(State(st), Request::from_parts(parts, Body::empty())).await
        }
    }
}

fn open_conn(st: &AppState) -> Result<rusqlite::Connection, String> {
    let p = st.cfg.db_path.as_ref().ok_or("no db")?;
    let conn = rusqlite::Connection::open(p).map_err(|e| e.to_string())?;
    conn.busy_timeout(std::time::Duration::from_millis(5000))
        .map_err(|e| e.to_string())?;
    Ok(conn)
}
