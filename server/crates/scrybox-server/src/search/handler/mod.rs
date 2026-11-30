//! `/api/search` entry point: auth, body parse, rate limit, plan dispatch,
//! then the native (response-cached) leg. The cache-miss build lives in
//! `build`, the collection-scope legs in `collection`, and the cached
//! response emitter in `respond`.

mod build;
mod collection;
mod respond;

use std::sync::Arc;

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{header, request::Parts, HeaderMap, HeaderValue, Method, StatusCode},
    response::Response,
};
use serde_json::{Map, Value};

use crate::db::DbPool;
use crate::util::json_error;
use crate::{auth, ip_limit, AppState};

use super::live::{
    live_sentinel_response, serve_raw_q_standalone, standalone_raw_q_plan, standalone_search,
    InternalSearch, SearchVerb, StandaloneReq,
};
use super::plan::{parse_big_json, plan, plan_post, plan_standalone, BigBody, Plan, SearchQuery};
use super::sql::bulk_refresh_stale;

use collection::{serve_collq, serve_local, serve_owned, LocalLeg};
pub(super) use respond::respond_entry;

// ---------------------------------------------------------------------------
// Handler
// ---------------------------------------------------------------------------

/// M5 (iter-13 freeze forensics): the per-request revision read used to be
/// an inline `pool.get()` on the runtime worker. When the 8 live slots sat
/// in multi-leg builds (the `ALL_mixed` shape), these parks froze whole
/// workers on the live-cap Condvar — the exact bench-freeze stack seen in
/// the `POOLDIAG` capture (`search::handle` parked at `live=8/live_max=8`).
/// `get_async` idle-pops on the worker and hops to the blocking pool only
/// when nothing is idle, so a stall can never pin a worker. Same SQL, same
/// value, same error→None arms — parity-neutral by construction.
pub(super) async fn probe_revision(pool: &Arc<DbPool>) -> Option<i64> {
    pool.get_async()
        .await
        .ok()
        .and_then(|c| crate::db::current_revision(&c).ok().flatten())
}

/// The bigJson 413 body (server.js:634-642 `entity.too.large`).
const TOO_LARGE: &str = "Upload too large. Try exporting/importing in smaller batches.";

/// One header value as an owned string (absent or non-ASCII → None).
fn header_string<K: header::AsHeaderName>(headers: &HeaderMap, name: K) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// The conditional / content-negotiation request headers a cached answer
/// honours: `If-None-Match` (304 replay) and `Accept-Encoding` (gzip).
struct CondHeaders {
    inm: Option<String>,
    ae: Option<String>,
}

impl CondHeaders {
    fn from_headers(headers: &HeaderMap) -> Self {
        Self {
            inm: header_string(headers, "if-none-match"),
            ae: header_string(headers, header::ACCEPT_ENCODING),
        }
    }

    fn respond(
        &self,
        entry: &Arc<super::cache::SearchEntry>,
        dyn_: Option<(&'static str, &'static str)>,
    ) -> Response {
        respond_entry(entry, self.inm.as_deref(), self.ae.as_deref(), dyn_)
    }
}

/// searchLimiter's `RateLimit-*` response headers for one request; a
/// Node-free internal re-dispatch already carries them, so it adds none.
#[derive(Clone, Copy)]
struct RateHeaders {
    internal: bool,
    blocked: bool,
    remaining: u64,
    reset_secs: u64,
}

impl RateHeaders {
    fn apply(self, mut res: Response) -> Response {
        if self.internal {
            return res;
        }
        let h = res.headers_mut();
        set_header(h, "ratelimit-policy", HeaderValue::from_static("300;w=900"));
        set_header(h, "ratelimit-limit", HeaderValue::from_static("300"));
        set_header(h, "ratelimit-remaining", HeaderValue::from(self.remaining));
        set_header(h, "ratelimit-reset", HeaderValue::from(self.reset_secs));
        if self.blocked {
            set_header(h, "retry-after", HeaderValue::from(self.reset_secs));
        }
        res
    }
}

/// `HeaderMap::try_insert`, logging the (map-full) failure instead of
/// panicking the request.
fn set_header(h: &mut HeaderMap, name: &'static str, value: HeaderValue) {
    if let Err(e) = h.try_insert(name, value) {
        tracing::warn!(header = name, error = ?e, "search: response header not set");
    }
}

/// Everything the dispatch legs need from one authenticated request.
struct SearchReq {
    st: AppState,
    pool: Arc<DbPool>,
    parts: Parts,
    bytes: Vec<u8>,
    headers: HeaderMap,
    user_id: i64,
    is_post: bool,
    internal: bool,
    raw_query: Option<String>,
    body_map: Option<Map<String, Value>>,
    cc: ConnectInfo<std::net::SocketAddr>,
    rate: RateHeaders,
}

pub async fn handle(
    method: Method,
    State(st): State<AppState>,
    cc: ConnectInfo<std::net::SocketAddr>,
    req: Request,
) -> Response {
    // GET and POST share the native path (Node mounts the same searchCards
    // on both, collection.js:233-234; POST is how the scanner client carries
    // its JSON body). Every other method proxies verbatim — Express's
    // router.post/router.get would not match either, and Node answers.
    let is_post = method == Method::POST;
    if method != Method::GET && !is_post {
        return crate::proxy(State(st.clone()), req).await;
    }
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st.clone()), req).await;
    };
    // Express runs authenticateToken (server.js:454) BEFORE bigJson parses
    // the body on /api/search (server.js:462): the 401/403 arms must not
    // depend on body validity, and a malformed body must not reach the
    // limiter. POST bytes are buffered here (read_parts/rebuild precedent
    // from collection_writes) but only INTERPRETED after auth; every proxy
    // leg below re-attaches the original bytes untouched.
    let (parts, bytes, oversize) =
        crate::collection_writes::read_parts(req, crate::collection_writes::BODY_BIG).await;
    let headers = parts.headers.clone();

    // authenticateToken runs before the route in Node; same 401/403 bodies.
    // µs-cached SQLite, inline on the worker (iter 6). API keys are GET-only
    // reads (authenticate's is_get), so a POST with an api key gets Node's
    // 403 before any body parse — same as Node's gate.
    let token = auth::bearer_token(&headers).map(str::to_string);
    let user = match auth::authenticate_async(&pool, token.as_deref(), !is_post).await {
        Ok(u) => u,
        Err(res) => return res,
    };

    // bigJson (15mb) mounts AFTER authenticateToken (server.js:462): an
    // oversize JSON body answers the parser's 413 only once auth passed.
    // Non-JSON content-types skip the parser — the empty (abandoned) body
    // is the equivalent and the proxy legs forward it body-less.
    if oversize && crate::collection_writes::is_json_ct(&headers) {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, TOO_LARGE);
    }
    let body_map = if is_post {
        match read_body_map(&headers, &bytes) {
            Ok(m) => m,
            Err(reject) => return reject.response(),
        }
    } else {
        None
    };

    let internal = parts.extensions.get::<InternalSearch>().is_some();
    let rate = rate_limit(&st, &parts, cc);
    if rate.blocked {
        return rate.apply(json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many searches. Please slow down and try again shortly.",
        ));
    }

    let raw_query = parts.uri.query().map(str::to_string);
    let r = SearchReq {
        st,
        pool,
        parts,
        bytes,
        headers,
        user_id: user.id,
        is_post,
        internal,
        raw_query,
        body_map,
        cc,
        rate,
    };
    dispatch(plan_for(&r), r).await
}

/// express.json({limit:'15mb'}) twin (bigJson, server.js:204/462). Parse
/// failures answer the GLOBAL handler's 500 (server.js:634-642: only
/// entity.too.large gets a bespoke body; everything else — including
/// strict-mode `SyntaxError` — logs and 500s), and happen BEFORE the
/// limiter counts the request.
fn read_body_map(
    headers: &HeaderMap,
    bytes: &[u8],
) -> Result<Option<Map<String, Value>>, BodyReject> {
    match parse_big_json(headers, bytes) {
        BigBody::Parsed(m) => Ok(m),
        BigBody::Invalid => Err(BodyReject::Invalid),
        BigBody::TooLarge => Err(BodyReject::TooLarge),
    }
}

/// A POST body bigJson refuses.
enum BodyReject {
    Invalid,
    TooLarge,
}

impl BodyReject {
    fn response(self) -> Response {
        match self {
            Self::Invalid => {
                tracing::error!("search: invalid JSON body (express.json strict)");
                json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
            }
            Self::TooLarge => json_error(StatusCode::PAYLOAD_TOO_LARGE, TOO_LARGE),
        }
    }
}

/// searchLimiter (middleware/auth.js:86, mounted ahead of searchCards on
/// both GET and POST): 300 / 15 min / client IP, AFTER auth. The bucket is
/// hit exactly once per authenticated request so it advances in lockstep
/// with the Node limiter's bucket (which counts every request, including
/// the ones Rust re-serves through the proxy). A Node-free internal
/// re-dispatch (`standalone_search`) already counted this request against
/// the limiter on its way in.
fn rate_limit(st: &AppState, parts: &Parts, cc: ConnectInfo<std::net::SocketAddr>) -> RateHeaders {
    let internal = parts.extensions.get::<InternalSearch>().is_some();
    let rl_key = ip_limit::client_ip_key(Some(cc.0.ip()), &parts.headers, &st.trust_proxy);
    let rl = if internal {
        ip_limit::Verdict {
            blocked: false,
            remaining: 0,
            reset_secs: 0,
        }
    } else {
        crate::cvscan::search_limiter().hit(&rl_key, crate::cvscan::now_ms())
    };
    RateHeaders {
        internal,
        blocked: rl.blocked,
        remaining: rl.remaining,
        reset_secs: rl.reset_secs,
    }
}

fn plan_for(r: &SearchReq) -> Plan {
    let q = r.raw_query.as_deref();
    if r.is_post {
        plan_post(r.user_id, q, r.body_map.as_ref())
    } else if r.st.cfg.node_upstream.is_empty() {
        plan_standalone(r.user_id, q, r.st.local_scrayfall.into())
    } else {
        plan(r.user_id, q, r.st.local_scrayfall.into())
    }
}

/// Forward the original request (bytes untouched) to Node.
async fn to_node(st: &AppState, parts: Parts, bytes: &[u8]) -> Response {
    crate::proxy(
        State(st.clone()),
        crate::collection_writes::rebuild(parts, bytes),
    )
    .await
}

/// Route the plan to its leg: the response-cached native path, or one of
/// the collection / proxy legs.
async fn dispatch(plan: Plan, r: SearchReq) -> Response {
    let res = match plan {
        Plan::Native(p) => return serve_native(r, p).await,
        Plan::CollectionQ(cq) => {
            let req = crate::collection_writes::rebuild(r.parts, &r.bytes);
            serve_collq(r.st, req, r.pool, cq).await
        }
        Plan::CollectionOwned(o) => {
            serve_owned(r.st, r.pool, o, CondHeaders::from_headers(&r.headers)).await
        }
        Plan::CollectionLocalRows(lq) => {
            let cond = CondHeaders::from_headers(&r.headers);
            serve_local(LocalLeg {
                st: r.st,
                pool: r.pool,
                lq,
                cond,
                fallback: None,
            })
            .await
        }
        Plan::CollectionLocalTags { tags, walk } => {
            let cond = CondHeaders::from_headers(&r.headers);
            let req = crate::collection_writes::rebuild(r.parts, &r.bytes);
            serve_local(LocalLeg {
                st: r.st,
                pool: r.pool,
                lq: tags,
                cond,
                fallback: Some((req, walk)),
            })
            .await
        }
        Plan::InvalidQuery => json_error(StatusCode::BAD_REQUEST, "INVALID_QUERY"),
        Plan::Proxy => return proxy_leg(r).await,
    };
    r.rate.apply(res)
}

/// `Plan::Proxy`: Node answers, unless this deployment is Node-free.
async fn proxy_leg(r: SearchReq) -> Response {
    let node_free = r.st.cfg.node_upstream.is_empty();
    if node_free && !r.is_post {
        if let Some(rq) = standalone_raw_q_plan(r.user_id, r.raw_query.as_deref()) {
            return r
                .rate
                .apply(serve_raw_q_standalone(&r.st, &r.pool, rq).await);
        }
    }
    if node_free && !r.internal {
        // Node-free: canonicalize Node's merged `query` (POST body over
        // query string, qs arrays for repeated keys) and answer the prints /
        // image / POST-q legs natively.
        let res = standalone_search(StandaloneReq {
            st: &r.st,
            pool: &r.pool,
            user_id: r.user_id,
            verb: if r.is_post {
                SearchVerb::Post
            } else {
                SearchVerb::Get
            },
            raw_query: r.raw_query.as_deref(),
            body: r.body_map.as_ref(),
            headers: &r.headers,
            cc: r.cc,
        })
        .await;
        return r.rate.apply(res);
    }
    to_node(&r.st, r.parts, &r.bytes).await
}

/// The native leg: rev-gated response cache, coalesced build on a miss.
async fn serve_native(r: SearchReq, p: SearchQuery) -> Response {
    // Express's res.json sets the body ETag on POST too, but conditional
    // revalidation only applies to GET/HEAD — a POST never replays as 304.
    let inm = if r.is_post {
        None
    } else {
        header_string(&r.headers, "if-none-match")
    };
    let ae = header_string(&r.headers, header::ACCEPT_ENCODING);

    let rev_i = probe_revision(&r.pool).await.unwrap_or(-1);
    let key = p.cache_key();
    let entry = if let Some(e) = r.st.search_cache.get(&key, rev_i) {
        e
    } else {
        match build::coalesced(&r.st, &r.pool, key, p, rev_i).await {
            build::Coalesced::Entry(e) => e,
            build::Coalesced::Proxy => return to_node(&r.st, r.parts, &r.bytes).await,
            build::Coalesced::Failed(res) => return r.rate.apply(res),
        }
    };

    // Stale background refresh (queryLocal's floating bulkFetchByIdentifier):
    // while the entry was built on >3-day-old rows, every served request
    // re-fires the fetch until the refreshed write bumps the revision and a
    // fresh entry replaces it. Fire-and-forget, exactly like Node's floating
    // promise — the cached answer goes out untouched either way.
    if r.st.stale_refresh && !entry.stale.is_empty() {
        let st_bg = r.st.clone();
        let rows = Arc::clone(&entry.stale);
        tokio::spawn(async move { bulk_refresh_stale(&st_bg, &rows).await });
    }

    // Express's default body ETag on res.json(cards): a matching conditional
    // GET replays as an empty 304, with the headers set before send().
    r.rate
        .apply(respond_entry(&entry, inm.as_deref(), ae.as_deref(), None))
}

/// A failed native build: the live-merge sentinels answer Node's own
/// 429/503; anything else is the route catch's 500.
fn build_failed(e: &str) -> Response {
    if let Some(res) = live_sentinel_response(e) {
        return res;
    }
    tracing::error!(error = %e, "search build failed");
    json_error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed")
}
