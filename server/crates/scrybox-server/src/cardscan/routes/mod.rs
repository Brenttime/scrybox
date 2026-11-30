//! Route shared plumbing: group ownership, auth preamble, the Node replay
//! helper and the hydrate legs shared by the frame/scan routes.

pub(super) mod cards;
pub(super) mod detect;
pub(super) mod scan;
pub(super) mod status;
pub(super) mod telemetry;

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde_json::Value;

use crate::auth::bearer_token;
use crate::cards_tags::{json_error, read_body};
use crate::db::DbPool;
use crate::AppState;

use super::body::oversize_ct_is_parsed;
use super::hydrate::{hydrate, Hydrate, MissPolicy};
use super::js::truthy;

/// Node-zero: a forward site's replacement when no Node upstream exists.
/// Hybrid mode keeps the byte-for-byte replay to Node; standalone answers
/// Node's own global-handler 500 (`server.js:634` — body-parser `SyntaxError`
/// and any other non-413 error: `{error:'Internal server error'}`).
pub(super) async fn forward_or_500(st: &AppState, req: Request) -> Response {
    if super::standalone(st) {
        return crate::collection_writes::internal_error();
    }
    crate::proxy(State(st.clone()), req).await
}

pub(super) fn owns(st: &AppState) -> bool {
    st.owns("cardscan")
}

/// `authed()`'s access class: GET routes take the read scope, writes bump the
/// stats-generation counter (the `invalidateOnWrite` twin).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
    ReadOnly,
    Write,
}

#[expect(
    clippy::result_large_err,
    reason = "the Err is the final HTTP response, returned once per request; matches post_auth()"
)]
pub(super) async fn authed(
    st: &AppState,
    headers: &HeaderMap,
    access: Access,
) -> Result<i64, Response> {
    // M5 (REVIEW) same-class (iter-55): authenticate via get_async (idle-pop /
    // blocking-pool hop, never a worker park) — marketplace iter-83/84 shape,
    // cardscan_park status/detect/telemetry pins (red-before-fix measured).
    let Some(pool) = st.db.clone() else {
        return Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error",
        ));
    };
    let token = bearer_token(headers).map(str::to_string);
    let id = crate::auth::authenticate_async(&pool, token.as_deref(), access == Access::ReadOnly)
        .await
        .map(|u| u.id)?;
    // statsCache.`invalidateOnWrite` twin: authenticated non-GET bumps the
    // user's stats gen before the handler body (REVIEW-writes L1).
    if access == Access::Write {
        crate::stats::on_native_write(st, id);
    }
    Ok(id)
}

/// The four POST routes' shared preamble (M5 iter-83/84 shape): pool
/// checkout via `get_async` (idle-pop / blocking-pool hop, never a worker
/// park) + the statsCache.`invalidateOnWrite` twin. Returns the pool and the
/// user id, or the auth/pool error response for `node_exact`.
#[expect(
    clippy::result_large_err,
    reason = "the Err is the final HTTP response, returned once per request; matches authed()"
)]
pub(super) async fn post_auth(
    st: &AppState,
    headers: &HeaderMap,
) -> Result<(Arc<DbPool>, i64), Response> {
    let Some(pool) = st.db.clone() else {
        return Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error",
        ));
    };
    let token = bearer_token(headers).map(str::to_string);
    let uid = crate::auth::authenticate_async(&pool, token.as_deref(), false)
        .await
        .map(|u| u.id)?;
    crate::stats::on_native_write(st, uid);
    Ok((pool, uid))
}

/// A POST body already read at the route's parser ceiling, with the headers
/// clone the sidecar/forward legs need kept alongside the original parts.
pub(super) struct PostBody {
    pub(super) parts: axum::http::request::Parts,
    pub(super) bytes: Vec<u8>,
    pub(super) headers: HeaderMap,
}

impl PostBody {
    /// Re-attach the retained headers + body so the untouched request can
    /// be replayed to Node.
    pub(super) fn into_request(self) -> Request {
        replay(self.parts, self.bytes, self.headers)
    }

    /// A replayable request built from clones (the original stays owned for
    /// a later sidecar-leg Forward).
    pub(super) fn clone_for_forward(&self) -> Request {
        replay(self.parts.clone(), self.bytes.clone(), self.headers.clone())
    }
}

/// The POST routes' shared read: capped stream read at the route's Node
/// parser ceiling (REVIEW-auth H1), answering 413 when the outer parser
/// would have owned the oversize body.
#[expect(
    clippy::result_large_err,
    reason = "the Err is the final HTTP response, returned once per request; matches authed()"
)]
pub(super) async fn read_post_body(req: Request) -> Result<PostBody, Response> {
    let (parts, bytes, oversize) = read_body(req, crate::collection_writes::BODY_BIG).await;
    if oversize && oversize_ct_is_parsed(&parts.headers) {
        return Err(crate::collection_writes::too_large());
    }
    let headers = parts.headers.clone();
    Ok(PostBody {
        parts,
        bytes,
        headers,
    })
}

/// Re-attach the retained headers + body onto the original request parts so
/// the untouched request can be replayed to Node.
pub(super) fn replay(
    parts: axum::http::request::Parts,
    bytes: Vec<u8>,
    headers: HeaderMap,
) -> Request {
    let mut req = Request::from_parts(parts, Body::from(bytes));
    *req.headers_mut() = headers;
    req
}

/// Whether the frame/scan hydrate loop re-inserts the per-result `cached`
/// slot (frame does, scan never did).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CachedMark {
    /// frame: `results.map(x => ({...out, cached: !!x.cached}))`.
    Keep,
    /// scan: no cached slot on the out rows.
    Skip,
}

/// M5 (REVIEW) hop outcome for the frame/scan hydrate loops (one
/// `spawn_blocking` leg each): the pool checkout, the loop and its three
/// failure classes. Pool/Throw map to `upstream_error`'s Failed arm exactly
/// as the inline code did; Forward re-plays the original request to Node.
pub(super) enum ScanLeg {
    Done(Vec<Value>),
    Pool,
    Forward,
    Throw,
}

/// One blocking-pool hop running `hydrate()` over every sidecar result
/// (`cardscan_park` frame/scan pins: the checkout + loop is ONE leg, since
/// db.rs `get()` parks on the live-cap Condvar, which must never happen on
/// a worker).
pub(super) async fn hydrate_results_leg(
    pool: Arc<DbPool>,
    results_in: Vec<Value>,
    miss: MissPolicy,
    cached: CachedMark,
) -> ScanLeg {
    tokio::task::spawn_blocking(move || -> ScanLeg {
        let Ok(conn) = pool.get() else {
            return ScanLeg::Pool;
        };
        let mut results: Vec<Value> = Vec::new();
        for x in &results_in {
            match hydrate(&conn, x, miss) {
                Ok(Hydrate::Done(mut m)) => {
                    if cached == CachedMark::Keep {
                        m.insert("cached".into(), Value::Bool(truthy(x.get("cached"))));
                    }
                    results.push(Value::Object(m));
                }
                Ok(Hydrate::Forward) | Err(_) => return ScanLeg::Forward,
                Ok(Hydrate::Throw) => return ScanLeg::Throw,
            }
        }
        ScanLeg::Done(results)
    })
    .await
    .unwrap_or(ScanLeg::Pool)
}

/// The shared non-2xx (or falsy-ok) sidecar arm: pass the parsed body
/// through with the sidecar status; a 200-that-is-not-ok downgrades to 422
/// the way Node's falsy-`ok` arm did; an unparsed body is the 502 arm.
pub(super) fn sidecar_reject(status: u16, json: Option<Value>) -> Response {
    use super::upstream::{upstream_error, Up};
    let out_status = if status == 200 {
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::from_u16(status).unwrap_or(StatusCode::OK)
    };
    match json {
        Some(v) => super::respond::res_json(out_status, &v),
        None => upstream_error(&Up::Failed),
    }
}

/// The generic 502 arm shared by the frame/scan success legs (a falsy-ok
/// non-object, a non-array results list, or a pool/throw leg failure).
pub(super) fn sidecar_service_error() -> Response {
    super::upstream::upstream_error(&super::upstream::Up::Failed)
}
