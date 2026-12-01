use std::sync::Arc;

use axum::http::{header, HeaderMap, HeaderValue};
use serde_json::{Map, Value};

use crate::collq;
use crate::util::js_parse_int;

use super::lang::{lang_codes, to_name};

/// The `scope=collection` field-filter leg (`cardSearchSql.collectionQuery`,
/// reached from `runSearch` line 732): pure SQL over the user's OWN rows —
/// no Scryfall, no sidecar, no language filter (an owner sees every language
/// they own). An empty result IS the answer: Node returns `[]`, it never
/// falls through to an API. Prints/lang are inert on this leg (Node's
/// allPrints branch is gated `scope !== 'collection'`); `image` is not — the
/// route cvScan-ranks the rows after the search, so that stays on Node.
#[derive(Clone, Debug)]
pub struct CollectionOwned {
    pub user_id: i64,
    pub name: String,
    pub number: String,
    pub set: String,
    pub page: i64,
    pub limit: i64,
}

impl CollectionOwned {
    pub(super) fn cache_key(&self) -> String {
        format!(
            "o|{}|{}|{}|{}|{}|{}",
            self.user_id, self.name, self.number, self.set, self.page, self.limit
        )
    }
}

/// The normalized parameters the native path consumes. `PartialEq`/`Hash` via
/// the manual `cache_key`.
#[derive(Clone, Debug)]
pub struct SearchQuery {
    pub(super) user_id: i64,
    pub(super) name: String,
    pub(super) number: String,
    pub(super) set: String,
    pub(super) lang_name: String,
    pub(super) page: i64,
    pub(super) limit: i64,
    /// Zero-row local results may be answered by the sidecar leg instead of
    /// proxying: the name-only English field-filter branch (no number/set —
    /// the specific-query and set-browse legs stay on Node).
    pub(super) walkable: bool,
    /// Raw `lang` query param as Node's merge block keeps it: `langSearch`'s
    /// resolve input and the rawPageCache key's language element
    /// (`lang || ''`). `None` = param absent (Node's destructured null).
    pub(super) lang: Option<String>,
    /// scope=internet: Node skips queryLocal (upstream first), the route
    /// mergeSearchPrices the page before send, and the merge catch re-queries
    /// the cache. The response-cache key must separate the two scopes.
    pub(super) internet: bool,
}

impl SearchQuery {
    pub(super) fn cache_key(&self) -> String {
        format!(
            "s|{}|{}|{}|{}|{}|{}|{}|{}",
            self.user_id,
            self.name,
            self.number,
            self.set,
            self.lang_name,
            self.page,
            self.limit,
            if self.internet { "i" } else { "d" }
        )
    }
}

/// JS `(numberQuery || '').trim().replace(/^#/, '').split('/')[0].trim()`.
pub(super) fn clean_number(raw: &str) -> String {
    let t = raw.trim().trim_start_matches('#').to_string();
    t.split('/').next().unwrap_or("").trim().to_string()
}

/// Outcome of the native-gate decision.
pub enum Plan {
    Native(SearchQuery),
    /// Collection-scope free-text `q` leg (collq.rs).
    CollectionQ(Arc<collq::CollectionQ>),
    /// Collection-scope field-filter leg (this file, `collection_owned_sql`).
    CollectionOwned(Box<CollectionOwned>),
    /// `resolveCollectionQuery`'s `answerLocally` (mode 'local', upstream
    /// mode only): every term is data-backed, the owned rows ARE the answer.
    CollectionLocalRows(Arc<collq::LocalQ>),
    /// `supportsLocalCollectionQuery`: otag + `LOCAL_COLLECTION_OPERATORS`
    /// only, answered from the tag index when isReady holds — `walk` is the
    /// walk path Node falls through to when the readiness gate fails.
    CollectionLocalTags {
        tags: Arc<collq::LocalQ>,
        walk: Arc<collq::CollectionQ>,
    },
    /// Upstream mode only: a query Node's own parser provably rejects
    /// (route: `classifyQuery` throw → 400 `INVALID_QUERY`).
    InvalidQuery,
    Proxy,
}

/// Decide whether Rust may answer this GET, mirroring the branches of
/// `searchCards`/`runSearch` that Node answers from `card_cache`. Anything
/// that could reach Scryfall/the sidecar (raw `q`, `prints`, `image`, other
/// scopes) or that uses query-param shapes too odd to model (repeated keys
/// → qs produces arrays) is left to Node.
pub fn plan(user_id: i64, raw_query: Option<&str>, engine: ScryfallMode) -> Plan {
    let pairs: Vec<(String, String)> = raw_query
        .map(|q| form_urlencoded::parse(q.as_bytes()).into_owned().collect())
        .unwrap_or_default();
    let first = |k: &str| pairs.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.clone());
    for k in [
        "name", "number", "set", "q", "scope", "lang", "prints", "image", "page", "limit",
    ] {
        if pairs.iter().filter(|(kk, _)| kk == k).count() > 1 {
            return Plan::Proxy;
        }
    }
    // `q` present and non-blank: Node takes the raw-query path (parser +
    // sidecar). A blank q is trimmed to '' and behaves as absent — same here.
    if let Some(qraw) = first("q").filter(|v| !v.trim().is_empty()) {
        return plan_collection_q_branch(user_id, &pairs, first, &qraw, engine);
    }
    // Destructure default only fires when the key is absent; `scope=` (empty)
    // stays '' and is neither collection nor internet — same as Node.
    let scope = first("scope").unwrap_or_else(|| "database".to_string());
    if scope == "collection" {
        return plan_collection_owned(user_id, first);
    }
    // scope=internet skips queryLocal (Node's `if (scope !== 'internet')`
    // gate at scryfallApi.js:752) and answers from the live merge block
    // below — lane-B iter-10 ported that leg, so internet rides Native with
    // the internet flag set. prints/image stay proxied for both scopes.
    let internet = scope == "internet";
    if first("prints").as_deref() == Some("1") {
        return Plan::Proxy; // allPrints can reach the live printing walk
    }
    if has_nonempty_param(first, "image") {
        return Plan::Proxy; // cvScan ranking lives in Node
    }

    // page = Math.max(1, parseInt(page, 10) || 1); limit = min(250, max(1,
    // parseInt(limit,10) || 60)) — maxLimit is 250 for every scope this gate
    // admits (2000 belongs to the proxied collection+q path).
    let page = parse_page(first);
    let limit = parse_limit(first, 250);
    let name = first("name").unwrap_or_default();
    let number = clean_number(first("number").as_deref().unwrap_or(""));
    let set = first("set").unwrap_or_default();
    // The walked leg exists only for the name-only English branch; an
    // empty name has no query to walk (Node answers [] from the cache
    // path with no sidecar call — the build path's proxy covers it).
    let walkable = !name.trim().is_empty()
        && number.is_empty()
        && set.is_empty()
        && to_name(first("lang").as_deref()) == "English";
    Plan::Native(SearchQuery {
        user_id,
        name: name.trim().to_string(),
        number,
        set,
        lang_name: to_name(first("lang").as_deref()),
        page,
        limit,
        walkable,
        lang: first("lang"),
        internet,
    })
}

/// The Rust `AppState.local_scrayfall` setting (read from
/// `LOCAL_SCRYFALL_ENABLED`) as a two-variant enum — the planner gates
/// take this instead of a bool so the mode decision reads at every use
/// site. Named `ScryfallMode` deliberately: `crate::lsf::ScryfallEngine`
/// is the unrelated transport trait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScryfallMode {
    /// Engine enabled: the q path is judged by local-scryfall itself.
    Enabled,
    /// Upstream mode: Node's parser (or the sidecar) is the authority.
    Upstream,
}

impl From<bool> for ScryfallMode {
    fn from(local_scrayfall: bool) -> Self {
        if local_scrayfall {
            ScryfallMode::Enabled
        } else {
            ScryfallMode::Upstream
        }
    }
}

/// Route-level `page = Math.max(1, parseInt(page, 10) || 1)` applied to an
/// already-parsed value — the single home of the page default/clamp.
pub(super) fn normalize_page(page: i64) -> i64 {
    if page == 0 { 1 } else { page }.max(1)
}

/// Route-level `limit = min(max_limit, max(1, parseInt(limit, 10) || 60))`
/// applied to an already-parsed value — the single home of the limit
/// default/clamp.
pub(super) fn normalize_limit(limit: i64, max_limit: i64) -> i64 {
    if limit == 0 { 60 } else { limit }.clamp(1, max_limit)
}

/// Route-level `page = Math.max(1, parseInt(page, 10) || 1)`, shared by the
/// query-param planning gates.
pub(super) fn parse_page(first: impl Fn(&str) -> Option<String>) -> i64 {
    normalize_page(first("page").and_then(|v| js_parse_int(&v)).unwrap_or(0))
}

/// Route-level `limit = min(max_limit, max(1, parseInt(limit, 10) || 60))`.
pub(super) fn parse_limit(first: impl Fn(&str) -> Option<String>, max_limit: i64) -> i64 {
    normalize_limit(
        first("limit").and_then(|v| js_parse_int(&v)).unwrap_or(0),
        max_limit,
    )
}

/// JS `if (query[key])` gate on a string param: present and non-empty.
pub(super) fn has_nonempty_param(first: impl Fn(&str) -> Option<String>, key: &str) -> bool {
    first(key).is_some_and(|s| !s.is_empty())
}

/// The collection-scope `q` branch of [`plan`]: Node routes it to
/// resolveCollectionQuery BEFORE the field-filter path. Route order:
/// classifyQuery pre-reject → answerLocally (mode 'local', upstream mode
/// only) → supportsLocalCollectionQuery → walk. All three Rust-served legs
/// live in collq.rs; anything outside their accepted subsets (any operator
/// syntax, other scopes) keeps the walk/proxy contract.
pub(super) fn plan_collection_q_branch(
    user_id: i64,
    pairs: &[(String, String)],
    first: impl Fn(&str) -> Option<String>,
    qraw: &str,
    engine: ScryfallMode,
) -> Plan {
    if first("scope").unwrap_or_else(|| "database".to_string()) != "collection" {
        return Plan::Proxy;
    }
    let upstream = engine == ScryfallMode::Upstream;
    if upstream && collq::definitely_invalid(qraw) {
        return Plan::InvalidQuery;
    }
    if pairs.iter().filter(|(kk, _)| kk == "count").count() > 1 {
        return Plan::Proxy;
    }
    // maxLimit for the collection+q path is 2000 (route line 91).
    let page = parse_page(&first);
    let limit = parse_limit(&first, 2000);
    let has_window = pairs.iter().any(|(kk, _)| kk == "page" || kk == "limit");
    let include_total = first("count").as_deref() != Some("0");
    // Route line 140: `typeof query.snapshot === 'string' ?
    // query.snapshot : null` — a duplicated key parses as an
    // array in qs, so Node performs NO snapshot check anywhere
    // (and does not proxy on it).
    let dup_snapshot = pairs.iter().filter(|(kk, _)| kk == "snapshot").count() > 1;
    let expected_snapshot = if dup_snapshot {
        None
    } else {
        first("snapshot")
    };
    if upstream {
        if let Some(lq) = collq::local_plan(
            user_id,
            qraw,
            has_window,
            page,
            limit,
            include_total,
            expected_snapshot.clone(),
            false,
        ) {
            return Plan::CollectionLocalRows(Arc::new(lq));
        }
    }
    let Some(walk) = plan_collection_q(user_id, pairs, qraw, first, expected_snapshot.clone())
    else {
        return Plan::Proxy;
    };
    if let Some(tags) = collq::local_plan(
        user_id,
        qraw,
        has_window,
        page,
        limit,
        include_total,
        expected_snapshot,
        true,
    ) {
        return Plan::CollectionLocalTags {
            tags: Arc::new(tags),
            walk: Arc::new(walk),
        };
    }
    Plan::CollectionQ(Arc::new(walk))
}

/// The field-filter collection leg of [`plan`] (F8-TC5). Node answers it
/// with ONE pure-SQL cardSearchSql.collectionQuery (runSearch line 732):
/// owned rows joined across every language the user owns them in, with
/// `owned_qty` from the logical-key SUM. No Scryfall, no sidecar, no lang
/// filter, and empty rows are the answer (not a fall-through). `image`
/// still gets cvScan ranking in the ROUTE after the search
/// (routes/collection.js), so that stays on Node.
pub(super) fn plan_collection_owned(user_id: i64, first: impl Fn(&str) -> Option<String>) -> Plan {
    if has_nonempty_param(&first, "image") {
        return Plan::Proxy;
    }
    // Route-level parse; maxLimit stays 250 (2000 belongs to the q path).
    let page = parse_page(&first);
    let limit = parse_limit(&first, 250);
    Plan::CollectionOwned(Box::new(CollectionOwned {
        user_id,
        name: first("name").unwrap_or_default().trim().to_string(),
        number: clean_number(first("number").as_deref().unwrap_or("")),
        set: first("set").unwrap_or_default(),
        page,
        limit,
    }))
}

// ---------------------------------------------------------------------------
// POST /api/search — bigJson twin + the `{ ...req.query, ...req.body }` merge
// ---------------------------------------------------------------------------

/// body-parser limit for `express.json({ limit: '15mb' })` (bytes npm: mb =
/// 1024^2). server.js:204/462.
pub(super) const BIG_JSON_LIMIT: usize = 15 * 1024 * 1024;

/// body-parser `type` check for express.json's default 'json': the mime must
/// be application/json or an application/*+json suffix; anything else makes
/// the parser skip the body entirely (req.body stays undefined — the route's
/// `|| {}` turns that into no keys).
pub(super) fn body_parser_is_json(ct: Option<&HeaderValue>) -> bool {
    ct.and_then(|v| v.to_str().ok()).is_some_and(|ct| {
        let main = ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        main == "application/json" || (main.starts_with("application/") && main.ends_with("+json"))
    })
}

/// Outcome of the bigJson parse, pre-gate (order mirrors body-parser:
/// content-type first — a non-JSON 200 MB body is SKIPPED, not 413'd).
pub(super) enum BigBody {
    /// Some(map) = JSON object properties (spread into the query);
    /// None = parser skipped / empty / array body — contributes no keys.
    Parsed(Option<Map<String, Value>>),
    /// entity.parse.failed (incl. strict-mode scalars) → global 500.
    Invalid,
    /// entity.too.large → global 413.
    TooLarge,
}

pub(super) fn parse_big_json(headers: &HeaderMap, bytes: &[u8]) -> BigBody {
    if !body_parser_is_json(headers.get(header::CONTENT_TYPE)) {
        return BigBody::Parsed(None);
    }
    if bytes.len() > BIG_JSON_LIMIT {
        return BigBody::TooLarge;
    }
    if bytes.is_empty() {
        // body-parser hands back undefined for an empty body; the route's
        // `|| {}` makes that identical to {}.
        return BigBody::Parsed(Some(Map::new()));
    }
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(m)) => BigBody::Parsed(Some(m)),
        // strict:true allows arrays; spreading one yields only numeric keys,
        // and searchCards reads none — same as no body.
        Ok(Value::Array(_)) => BigBody::Parsed(Some(Map::new())),
        // scalars (incl. null) violate strict mode → SyntaxError → global 500.
        _ => BigBody::Invalid,
    }
}

/// `String(n)` for JSON numbers, JS-faithful on the shapes the native gate
/// can consume. Tri-state instead of `Option<Option<String>>`: stringified
/// text, a falsy number (the `if (x)` / `|| ''` gates never let `String()`
/// see it), or an exotic we deliberately leave to Node.
pub(super) enum JsNumStr {
    Text(String),
    Falsy,
    /// |n| >= 1e21 switches to JS exponential notation we do not model.
    Exotic,
}

pub(super) fn js_number_to_string(n: &serde_json::Number) -> JsNumStr {
    // JS truthiness first: +0 and -0 are falsy, so the `if (x)` / `|| ''`
    // gates never let String() see them (checked BEFORE as_i64, which would
    // otherwise hand "0" to the LIKE param and answer a `%0%` search Node
    // runs as no-name-at-all — live probe {"name":0} vs :3312).
    if n.as_f64() == Some(0.0) {
        return JsNumStr::Falsy;
    }
    if let Some(i) = n.as_i64() {
        return JsNumStr::Text(i.to_string());
    }
    let Some(f) = n.as_f64() else {
        return JsNumStr::Exotic;
    };
    if f.is_nan() {
        return JsNumStr::Falsy;
    }
    if !f.is_finite() {
        return JsNumStr::Text("Infinity".to_string()); // parseInt → NaN → defaults
    }
    if f.abs() >= 1e21 {
        return JsNumStr::Exotic; // "1e+21" exponential form — leave to Node
    }
    if f.fract() == 0.0 {
        return JsNumStr::Text(format!("{}", f as i64));
    }
    JsNumStr::Text(format!("{f}")) // shortest round-trip, same as JS
}

/// Merge lookup for POST: a JSON-object body property wins over the FIRST
/// query value for the key (`{...query, ...body}`), otherwise the qs
/// first-value rule applies. Returns Err for value shapes deliberately left
/// to Node (arrays/objects on stringified keys, |n| >= 1e21).
pub(super) enum Merged<'a> {
    Query(&'a str),
    Str(String),
    /// falsy JSON value (null / false / 0 / NaN) — JS-gated keys treat it
    /// exactly like an absent/empty one.
    Falsy,
    Exotic,
}

/// JS-semantics gate for the searchCards field-filter path:
/// `if (value)` truthiness plus the `String(value)` SQL parameter.
/// Returns the parameter string ('' = no clause). Err = exotic shape.
pub(super) fn merged_param(m: Option<Merged<'_>>) -> Result<String, ()> {
    match m {
        None | Some(Merged::Falsy) => Ok(String::new()), // falsy (null/false/0/NaN) or
        // absent: `if (x)` gate never opens, and the query-string empty case
        // is gated by the caller's is_empty().
        Some(Merged::Query(s)) => Ok(s.to_string()),
        Some(Merged::Str(s)) => Ok(s),
        Some(Merged::Exotic) => Err(()),
    }
}

/// The `{...query, ...body}` merge view for POST planning: a JSON-object
/// body property wins over the FIRST query value for the key, otherwise the
/// qs first-value rule applies. Encapsulates every shape probe the gate
/// needs so `plan_post` reads as the Node route it mirrors.
pub(super) struct PostMerge<'a> {
    pub(super) pairs: Vec<(String, String)>,
    pub(super) body: Option<&'a Map<String, Value>>,
}

/// Tri-state result of [`PostMerge::parse_int`] (`parseInt(x, 10)` over the
/// merged value): parsed digits, absent/NaN (the `|| default` leg), or an
/// exotic shape that must stay on Node.
pub(super) enum IntParse {
    Parsed(i64),
    Defaulted,
    Exotic,
}

impl<'a> PostMerge<'a> {
    pub(super) fn new(raw_query: Option<&'a str>, body: Option<&'a Map<String, Value>>) -> Self {
        Self {
            pairs: raw_query
                .map(|q| form_urlencoded::parse(q.as_bytes()).into_owned().collect())
                .unwrap_or_default(),
            body,
        }
    }

    pub(super) fn bq(&self, k: &str) -> Option<&'a Value> {
        self.body.and_then(|b| b.get(k))
    }

    pub(super) fn qq(&self, k: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(kk, _)| kk == k)
            .map(|(_, v)| v.as_str())
    }

    /// A repeated query key only matters while the body does not define the
    /// key (the spread wins).
    pub(super) fn dup_unshadowed(&self, k: &str) -> bool {
        self.pairs.iter().filter(|(kk, _)| kk == k).count() > 1 && self.bq(k).is_none()
    }

    /// Merge lookup: body first, then the qs first value. Returns `Exotic`
    /// for value shapes deliberately left to Node (arrays/objects on
    /// stringified keys, |n| >= 1e21).
    pub(super) fn mv(&self, k: &str) -> Option<Merged<'_>> {
        match self.bq(k) {
            Some(Value::String(s)) => Some(Merged::Str(s.clone())),
            Some(Value::Null | Value::Bool(false)) => Some(Merged::Falsy),
            Some(Value::Bool(true)) => Some(Merged::Str("true".to_string())),
            Some(Value::Number(n)) => match js_number_to_string(n) {
                JsNumStr::Text(s) => Some(Merged::Str(s)),
                JsNumStr::Falsy => Some(Merged::Falsy),
                JsNumStr::Exotic => Some(Merged::Exotic),
            },
            Some(_) => Some(Merged::Exotic), // array / object
            None => self.qq(k).map(Merged::Query),
        }
    }

    /// JS `String(x) === target` gate on the raw (unmerged) values.
    pub(super) fn raw_is(&self, k: &str, target: &str) -> bool {
        match self.bq(k) {
            Some(Value::String(s)) => s == target,
            Some(_) => false,
            None => self.qq(k) == Some(target),
        }
    }

    /// The route's try/catch behaviour: a TRUTHY non-string on a key the
    /// route `.trim()`s throws inside the route's try and the catch answers
    /// the generic 500 {"error":"Search failed"} — Rust must not answer
    /// those natively. Falsy non-strings (0/-0/false/null) take the `|| ''`
    /// leg and survive.
    pub(super) fn node_crashes(&self, k: &str) -> bool {
        match self.bq(k) {
            None | Some(Value::String(_) | Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(Value::Number(n)) => n.as_f64().is_none_or(|f| f != 0.0),
            Some(_) => true, // array / object
        }
    }

    /// `parseInt(x, 10)` semantics over the merged value. parseInt is
    /// ToString-first, so numbers stringify exactly like JS before the
    /// digit scan.
    pub(super) fn parse_int(&self, k: &str) -> IntParse {
        match self.mv(k) {
            None | Some(Merged::Falsy) => IntParse::Defaulted, // absent key / parseInt("null"/"false"/"0"…) gates to ||-default
            Some(Merged::Query(s)) => js_parse_int(s).map_or(IntParse::Defaulted, IntParse::Parsed),
            Some(Merged::Str(s)) => js_parse_int(&s).map_or(IntParse::Defaulted, IntParse::Parsed),
            Some(Merged::Exotic) => IntParse::Exotic, // parseInt([5]) etc. — exotic
        }
    }

    /// Every gate that keeps a POST away from the native path: a non-blank
    /// q (parser/sidecar leg is GET-only), collection/internet scopes,
    /// prints=1, an `image` string (cvScan ranking lives in Node), and a
    /// truthy non-string on a route-`.trim()`d key (must ride Node's own
    /// 500). `None` = Rust may answer natively.
    pub(super) fn proxy_gates(&self) -> Option<Plan> {
        // q: `typeof query.q === 'string' ? query.q.trim() : ''`.
        let q_nonblank = match self.mv("q") {
            Some(Merged::Str(s)) => !s.trim().is_empty(),
            Some(Merged::Query(s)) => !s.trim().is_empty(),
            _ => false,
        };
        // scope: only the raw === 'collection' / 'internet' comparisons
        // gate; any other value (non-strings included) behaves like
        // 'database'.
        if q_nonblank
            || self.raw_is("scope", "collection")
            || self.raw_is("scope", "internet")
            || self.raw_is("prints", "1")
        {
            return Some(Plan::Proxy);
        }
        // image: `image && typeof image === 'string' && image.length > 0`.
        let image_leg = match self.bq("image") {
            Some(Value::String(s)) => !s.is_empty(),
            Some(_) => false,
            None => self.qq("image").is_some_and(|s| !s.is_empty()),
        };
        if image_leg {
            return Some(Plan::Proxy);
        }
        if ["name", "number", "set"]
            .iter()
            .any(|k| self.node_crashes(k))
        {
            return Some(Plan::Proxy);
        }
        None
    }
}

/// Decide whether Rust may answer a POST, mirroring `searchCards`'
/// `query = { ...req.query, ...req.body }` merge on top of the GET gate.
/// Deliberate exclusions (proxy): a non-blank `q` — the collq/sidecar q-leg
/// twin is pinned for GET only; `image` strings (cvScan ranking lives in
/// Node); `prints=1`; collection/internet scopes; duplicate query keys the
/// body does not override; and exotic body shapes (arrays/objects, huge
/// floats) on the stringified keys.
pub fn plan_post(user_id: i64, raw_query: Option<&str>, body: Option<&Map<String, Value>>) -> Plan {
    let pm = PostMerge::new(raw_query, body);
    for k in [
        "name", "number", "set", "q", "scope", "lang", "prints", "image", "page", "limit",
    ] {
        if pm.dup_unshadowed(k) {
            return Plan::Proxy;
        }
    }
    if let Some(proxy) = pm.proxy_gates() {
        return proxy;
    }

    let page = match pm.parse_int("page") {
        IntParse::Parsed(v) => normalize_page(v),
        IntParse::Defaulted => normalize_page(0),
        IntParse::Exotic => return Plan::Proxy,
    };
    let limit = match pm.parse_int("limit") {
        IntParse::Parsed(v) => normalize_limit(v, 250),
        IntParse::Defaulted => normalize_limit(0, 250),
        IntParse::Exotic => return Plan::Proxy,
    };

    let Ok(name) = merged_param(pm.mv("name")) else {
        return Plan::Proxy;
    };
    let Ok(number_raw) = merged_param(pm.mv("number")) else {
        return Plan::Proxy;
    };
    let Ok(set) = merged_param(pm.mv("set")) else {
        return Plan::Proxy;
    };
    // languages.resolve(): falsy → DEFAULT; else String(input).trim().lower.
    let lang_name = match pm.mv("lang") {
        None | Some(Merged::Falsy) => to_name(None),
        Some(Merged::Query(s)) => to_name(Some(s)),
        Some(Merged::Str(s)) => to_name(Some(&s)),
        Some(Merged::Exotic) => return Plan::Proxy,
    };

    // Walk leg: strings only (numbers stringify into a LIKE param but Node's
    // sidecar leg for them is unproven — conservative: never walk those).
    let all_strings = ["name", "number", "set", "lang"].iter().all(|k| {
        matches!(
            pm.mv(k),
            None | Some(Merged::Query(_) | Merged::Str(_) | Merged::Falsy)
        )
    });
    let walkable = all_strings
        && !name.trim().is_empty()
        && clean_number(&number_raw).is_empty()
        && set.is_empty()
        && lang_name == "English";

    Plan::Native(SearchQuery {
        user_id,
        name: name.trim().to_string(),
        number: clean_number(&number_raw),
        set,
        lang_name,
        page,
        limit,
        walkable,
        // plan_post proxies scope=collection/internet wholesale, so the
        // merge leg here is always the database scope. Raw lang for the
        // langSearch resolve + rawPageCache key (`lang || ''`): Falsy shapes
        // key as '' (== absent), Exotic already returned Plan::Proxy above.
        internet: false,
        lang: match pm.mv("lang") {
            Some(Merged::Query(s)) => Some(s.to_string()),
            Some(Merged::Str(s)) => Some(s),
            _ => None,
        },
    })
}

/// Paging/snapshot window shared by the walk and local legs of
/// [`plan_standalone`] (the route's page/limit/count/snapshot parsing).
pub(super) struct StandaloneWindow {
    has_window: bool,
    page: i64,
    limit: i64,
    include_total: bool,
    expected_snapshot: Option<String>,
}

/// Which `collq::LocalQ` leaf set a standalone leg answers: the plain rows
/// leg or the Oracle Tags leg (SB011 — enum over bool).
#[derive(Clone, Copy, PartialEq, Eq)]
enum LocalLeg {
    Rows,
    Tags,
}

impl StandaloneWindow {
    /// The `answerLocally` shape over the parsed AST (`outage_fallback`
    /// stays false on this leg — the parser already judged the query).
    fn local_q(&self, user_id: i64, ast: &crate::scryq::Node, leg: LocalLeg) -> collq::LocalQ {
        collq::LocalQ {
            user_id,
            tag_leg: leg == LocalLeg::Tags,
            has_window: self.has_window,
            page: self.page,
            limit: self.limit,
            include_total: self.include_total,
            expected_snapshot: self.expected_snapshot.clone(),
            ast: ast.clone(),
            outage_fallback: false,
        }
    }
}

/// Node-free planner: identical to [`plan`] except that a collection-scope
/// `q` is classified by local-scryfall's parser via scryq (the
/// Scrybox normalization layer in front of local-scryfall), so every q
/// answers natively instead of falling back to a Node proxy:
///  * parse error → 400 `INVALID_QUERY` (upstream mode) / verbatim walk
///    (sidecar mode, the engine judges);
///  * mode 'local' + upstream mode → `answerLocally` over the AST;
///  * `supportsLocalCollectionQuery` → Oracle Tags leg (walk on `NotReady`);
///  * else the engine walk on `toScryfall(stripDirectives(ast))`, by
///    printing id when `analyze().printing`.
pub fn plan_standalone(user_id: i64, raw_query: Option<&str>, engine: ScryfallMode) -> Plan {
    let pairs: Vec<(String, String)> = raw_query
        .map(|q| form_urlencoded::parse(q.as_bytes()).into_owned().collect())
        .unwrap_or_default();
    let first = |k: &str| pairs.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.clone());
    let dup = |k: &str| pairs.iter().filter(|(kk, _)| kk == k).count() > 1;
    let fallback = || plan(user_id, raw_query, engine);
    if [
        "name", "number", "set", "q", "scope", "lang", "prints", "image", "page", "limit", "count",
    ]
    .iter()
    .any(|k| dup(k))
    {
        return fallback();
    }
    let Some(qraw) = first("q").filter(|v| !v.trim().is_empty()) else {
        return fallback();
    };
    if first("scope").as_deref() != Some("collection") {
        return fallback();
    }
    let clean = crate::scryq::js_trim(&qraw).to_string();
    let parsed = match crate::scryq::analyze(&clean) {
        Ok(a) => Some(a),
        Err(_) if engine == ScryfallMode::Upstream => return Plan::InvalidQuery,
        Err(_) => None,
    };
    let window = StandaloneWindow {
        has_window: pairs.iter().any(|(kk, _)| kk == "page" || kk == "limit"),
        page: parse_page(first),
        limit: parse_limit(first, 2000),
        include_total: first("count").as_deref() != Some("0"),
        expected_snapshot: if dup("snapshot") {
            None
        } else {
            first("snapshot")
        },
    };
    if let Some(a) = &parsed {
        if a.local && engine == ScryfallMode::Upstream {
            return Plan::CollectionLocalRows(Arc::new(window.local_q(
                user_id,
                &a.ast,
                LocalLeg::Rows,
            )));
        }
    }
    let walk_base = parsed
        .as_ref()
        .and_then(|a| crate::scryq::strip_directives(&a.ast))
        .map_or_else(|| clean.clone(), |n| crate::scryq::to_scryfall(&n));
    let (lang_code, scry_code) = lang_codes(first("lang").as_deref());
    let walk = collq::CollectionQ {
        user_id,
        walk_base,
        lang_code,
        scry_code,
        has_window: window.has_window,
        page: window.page,
        limit: window.limit,
        include_total: window.include_total,
        expected_snapshot: window.expected_snapshot.clone(),
        by_printing: parsed.as_ref().is_some_and(|a| a.printing),
        fallback_ast: parsed
            .as_ref()
            .filter(|a| a.local && engine == ScryfallMode::Enabled)
            .map(|a| a.ast.clone()),
    };
    if let Some(a) = parsed
        .as_ref()
        .filter(|a| crate::scryq::supports_local_collection_query(a))
    {
        return Plan::CollectionLocalTags {
            tags: Arc::new(window.local_q(user_id, &a.ast, LocalLeg::Tags)),
            walk: Arc::new(walk),
        };
    }
    Plan::CollectionQ(Arc::new(walk))
}

/// Gate + normalization for the collection-scope q leg
/// (`searchCards`' `scope === 'collection' && q.trim()` branch). Returns
/// None (→ proxy) whenever anything outside the ported name + operator-
/// conjunction subset is involved (duplicate `count` keys carry qs array
/// semantics). The `snapshot` parameter is carried natively since iter-16:
/// the string lands in `expected_snapshot` (a duplicated key is a qs array,
/// which Node reads as `null` → no check).
pub(super) fn plan_collection_q(
    user_id: i64,
    pairs: &[(String, String)],
    qraw: &str,
    first: impl Fn(&str) -> Option<String>,
    expected_snapshot: Option<String>,
) -> Option<collq::CollectionQ> {
    if pairs.iter().filter(|(k, _)| k == "count").count() > 1 {
        return None;
    }
    let walk_base = collq::walk_base(qraw)?;
    let (lang_code, scry_code) = lang_codes(first("lang").as_deref());
    // Route-level parsing, collection+q variant: maxLimit is 2000 here.
    let page = parse_page(&first);
    let limit = parse_limit(&first, 2000);
    let has_window = pairs.iter().any(|(k, _)| k == "page" || k == "limit");
    let include_total = first("count").as_deref() != Some("0");
    Some(collq::CollectionQ {
        user_id,
        walk_base,
        lang_code,
        scry_code,
        has_window,
        page,
        limit,
        include_total,
        expected_snapshot,
        by_printing: false,
        fallback_ast: None,
    })
}

// ---------------------------------------------------------------------------
// localCacheQuery + parseCardRow + attachOwnedQty
// ---------------------------------------------------------------------------

/// Node's merged `query` for searchCards: `req.query` parsed by qs (a
/// repeated key becomes an ARRAY of strings) with `req.body`'s own keys
/// spread over it on POST.
pub(super) fn merged_query(
    raw_query: Option<&str>,
    body: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let mut m: Map<String, Value> = Map::new();
    if let Some(q) = raw_query {
        for (k, v) in form_urlencoded::parse(q.as_bytes()).into_owned() {
            match m.get_mut(&k) {
                Some(Value::Array(a)) => a.push(Value::String(v)),
                Some(prev) => {
                    let first = prev.take();
                    *prev = Value::Array(vec![first, Value::String(v)]);
                }
                None => {
                    m.insert(k, Value::String(v));
                }
            }
        }
    }
    if let Some(b) = body {
        for (k, v) in b {
            m.insert(k.clone(), v.clone());
        }
    }
    m
}
