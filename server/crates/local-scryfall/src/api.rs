//! axum handlers. Responses are built by string assembly over pre-serialized
//! card JSON — zero re-serialization per request.

use crate::eval::eval;
use crate::index::prefix_edit_dist;
use crate::index::Index;
use axum::extract::{Json, Path, Query, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use rayon::iter::IntoParallelIterator;
use rayon::iter::ParallelIterator;
use roaring::RoaringBitmap;
use std::collections::{HashMap, HashSet};
use std::fmt::Arguments;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Instant;

pub struct AppState {
    pub ix: Index,
    pub started: Instant,
}

pub type SharedState = Arc<AppState>;

fn json_response(body: String, status: StatusCode) -> Response {
    (
        status,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        body,
    )
        .into_response()
}

fn err(status: StatusCode, msg: &str) -> Response {
    json_response(
        format!(
            "{{\"status_code\":{},\"details\":{}}}",
            status.as_u16(),
            json_str(msg)
        ),
        status,
    )
}

/// Append preformatted text to a String buffer.
/// INFALLIBLE: writing to a String never fails; the `fmt::Result` is consumed
/// via `unwrap_or` so no `must_use` value is silently discarded.
fn push_fmt(out: &mut String, args: Arguments<'_>) {
    out.write_fmt(args).unwrap_or(());
}

pub(crate) fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                push_fmt(&mut out, format_args!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

const SUGGEST_TOKENS: &[&str] = &[
    "c:",
    "c>",
    "c<",
    "c=",
    "c!",
    "ci:",
    "t:",
    "o:",
    "n:",
    "m:",
    "a:",
    "cmc=",
    "cmc>=",
    "cmc<=",
    "pow=",
    "tou=",
    "loy=",
    "r:",
    "s:",
    "f:",
    "k:",
    "is:",
    "is:legendary",
    "is:spell",
    "is:permanent",
    "is:creature",
    "is:basic",
    "is:snow",
    "is:vanilla",
    "is:multicolored",
    "is:token",
    "is:dfc",
    "layout:",
    "keyword:",
    "not ",
    "or ",
    "(",
    ")",
];

/// Walk the AST for a unique: filter (last one wins, like Scryfall).
fn collect_unique(nodes: &[crate::query::Node], out: &mut Option<u8>) {
    use crate::query::{Filter, Node};
    for n in nodes {
        match n {
            Node::And(v) | Node::Or(v) => collect_unique(v, out),
            Node::Not(b) => collect_unique(std::slice::from_ref(b), out),
            Node::Filter(Filter::Unique(m)) => *out = Some(*m),
            _ => {}
        }
    }
}

/// Walk the AST for in-query `order:`/`direction:` knobs (last one wins);
/// Scryfall lets them override the `order`/`dir` URL params.
fn apply_sort_knobs<'p>(nodes: &'p [crate::query::Node], paging: &mut SearchPaging<'p>) {
    use crate::query::{Filter, Node};
    for n in nodes {
        match n {
            Node::And(v) | Node::Or(v) => apply_sort_knobs(v, paging),
            Node::Filter(Filter::Order(o)) => paging.order = o,
            Node::Filter(Filter::Direction(d)) => paging.desc = *d,
            _ => {}
        }
    }
}

/// Percent-encode a query-string component (form style, space → %20). Only
/// needed for echoing params back into `self`/`next_page` links.
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                push_fmt(&mut out, format_args!("%{b:02X}"));
            }
        }
    }
    out
}

/// Scryfall-shaped absolute link for a paged search response, built from the
/// request's Host so links point back at whichever origin reached us (direct
/// or through the Scrybox /scryfall-portal proxy). Callers that follow
/// pagination links (cardSets.js fetchMtgSet) then work unchanged.
fn page_link(
    headers: &HeaderMap,
    p: &HashMap<String, String>,
    order: &[String],
    next_key: &str,
    next_val: usize,
) -> String {
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost:8420");
    let mut parts: Vec<String> = Vec::new();
    for k in order {
        if k == "page" || k == "offset" || k == next_key {
            continue;
        }
        if let Some(v) = p.get(k) {
            parts.push(format!("{}={}", urlencode(k), urlencode(v)));
        }
    }
    parts.push(format!("{next_key}={next_val}"));
    format!("http://{host}/cards/search?{}", parts.join("&"))
}

/// Decode one form-urlencoded query component ('+' = space, %XX bytes).
fn form_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut pos = 0;
    while pos < bytes.len() {
        match bytes[pos] {
            b'+' => out.push(b' '),
            b'%' if pos + 2 < bytes.len() => {
                match (
                    (bytes[pos + 1] as char).to_digit(16),
                    (bytes[pos + 2] as char).to_digit(16),
                ) {
                    (Some(hi), Some(lo)) => {
                        out.push((hi * 16 + lo) as u8);
                        pos += 2;
                    }
                    _ => out.push(b'%'),
                }
            }
            byte => out.push(byte),
        }
        pos += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The request's param keys in their ORIGINAL order (first occurrence wins;
/// values still come from the parsed map, last-wins like `Query`). Echoing
/// the `HashMap`'s iteration order made `self`/`next_page` links differ between
/// otherwise identical requests. Keys absent from the raw query (none in
/// practice) are appended sorted, so the order is always deterministic.
fn param_order(raw: Option<&str>, p: &HashMap<String, String>) -> Vec<String> {
    let mut order: Vec<String> = Vec::new();
    for pair in raw.unwrap_or("").split('&').filter(|s| !s.is_empty()) {
        let k = form_decode(pair.split_once('=').map_or(pair, |(k, _)| k));
        if p.contains_key(&k) && !order.contains(&k) {
            order.push(k);
        }
    }
    let mut rest: Vec<String> = p.keys().filter(|k| !order.contains(k)).cloned().collect();
    rest.sort();
    order.extend(rest);
    order
}

/// Paging and ordering knobs for the search endpoint, read off the request
/// params (Scryfall accepts several spellings per knob).
struct SearchPaging<'p> {
    per: usize,
    page: u32,
    offset: usize,
    order: &'p str,
    desc: bool,
}

/// Scryfall's fixed /cards/search page size.
const SCRYFALL_PAGE_SIZE: usize = 175;

fn parse_search_paging(p: &HashMap<String, String>) -> SearchPaging<'_> {
    let per: usize = p
        .get("limit")
        .or(p.get("page_size"))
        .or(p.get("per_page"))
        .and_then(|s| s.parse().ok())
        // Scryfall's /cards/search pages are 175 cards and every caller
        // (scrybox-server's fetch_window, SCRY_PAGE_SIZE) maps offsets onto
        // that size; a smaller default made page N overlap page N-1.
        .unwrap_or(SCRYFALL_PAGE_SIZE)
        .clamp(1, 500);
    let page: u32 = p
        .get("page")
        .and_then(|s| s.parse().ok())
        .unwrap_or(1)
        .max(1);
    let offset: usize = p
        .get("offset")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or((page as usize - 1) * per);
    let order = p
        .get("order")
        .or(p.get("sort"))
        .map_or("name", String::as_str);
    let desc = p.get("dir").is_some_and(|d| d == "desc");
    SearchPaging {
        per,
        page,
        offset,
        order,
        desc,
    }
}

/// Wave-4 reject parity: filters/parse arms that mirror upstream's hard
/// 400s (unknown `k:` enums, `id:` junk letters, `frame:/lang:/r:/has:` bad
/// values, `m:{K}`, `!(`, `c:=`) push a `\u{1}`-sentinel warning; turn that into
/// the same 400 Scryfall returns. Wave-5 item 1: the body code is
/// `"bad_request"` — verified against the `gambit_w5` cached upstream error
/// bodies for the 65 THEIRS-REJECT rows (5 carry the full body:
/// code=`"bad_request"`, details="All of your terms were ignored."; the
/// other 60 are `_status=400`). Upstream never emits `invalid_search_syntax`
/// on /cards/search. None = no sentinel present.
fn reject_sentinel(warnings: &mut Vec<String>) -> Option<Response> {
    let pos = warnings.iter().position(|x| x.starts_with('\u{1}'))?;
    let msg = warnings.remove(pos).trim_start_matches('\u{1}').to_string();
    warnings.retain(|x| !x.starts_with('\u{1}'));
    Some(json_response(
        format!(
            "{{\"object\":\"error\",\"code\":\"bad_request\",\"details\":{},\"status_code\":400}}",
            json_str(&msg)
        ),
        StatusCode::BAD_REQUEST,
    ))
}

/// Oracle-deduplication mode for a search page: whether the page collapses
/// reprints and which identity defines "same card" (enum over the old
/// dedup/art bool pair).
#[derive(Clone, Copy, PartialEq, Eq)]
enum DedupMode {
    /// unique:prints — no dedup, every matching printing is listed.
    Prints,
    /// Default search — one printing per oracle.
    Oracle,
    /// unique:art — one printing per (oracle, illustration) pair.
    OracleArt,
}

impl DedupMode {
    /// The dedup rule selected by the parsed `unique:` knobs.
    fn from_knob(unique: Option<u8>) -> Self {
        match unique {
            Some(1) => DedupMode::Prints,
            Some(2) => DedupMode::OracleArt,
            _ => DedupMode::Oracle,
        }
    }

    /// The oracle-dedup identity of a printing: its oracle row, plus the
    /// illustration id in `OracleArt` mode.
    fn key(self, ix: &Index, i: u32) -> u64 {
        let row = u64::from(ix.card_oracle[i as usize]);
        if self == DedupMode::OracleArt {
            (row << 32) | u64::from(ix.cards[i as usize].illustration)
        } else {
            row
        }
    }
}

/// THE DEFAULT-SEARCH POOL GATE (wave3, evidence-derived): upstream hides
/// oracles whose only printings live in hidden set_types/layouts/set-codes
/// (token sheets, memorabilia, promo boxes, minigames, art series, …).
/// Proven by the t:creature full-set diff: ours 20214 vs upstream 18859;
/// 1312 of 1368 extras are pool-invisible (759 token-only oracles, rest
/// hidden-set printings); masking with the calibrated id-pool bitmap
/// predicts 18899 (+0.22%). Skip the gate for include:extras/all, explicit
/// extras targeting (t:scheme, is:token, …) and set-targeted queries —
/// upstream auto-shows those — and for otag: queries (their bitmap is
/// gated by the otag calibration already guarding the guardrails).
fn apply_pool_gate(
    ix: &Index,
    nodes: &[crate::query::Node],
    mode: DedupMode,
    bm: &mut RoaringBitmap,
) {
    if mode == DedupMode::Oracle
        && !crate::eval::uses_otag(nodes)
        && !crate::eval::wants_extras(nodes)
        && !crate::eval::uses_print_mode(nodes)
    {
        *bm &= &ix.id_vis_bits;
    }
}

/// `total_cards` for the page: one hit per oracle (or oracle+art pair) in the
/// dedup modes, every printing in `Prints` mode.
fn result_total(ix: &Index, bm: &RoaringBitmap, mode: DedupMode) -> u64 {
    if mode == DedupMode::Prints {
        return bm.len();
    }
    let mut seen: HashSet<u64> = HashSet::with_capacity(bm.len() as usize);
    for i in bm {
        seen.insert(mode.key(ix, i));
    }
    seen.len() as u64
}

/// The precomputed sort order matching the requested `order` knob; unknown
/// values — and no knob at all — fall back to name order.
fn order_vectors<'ix>(ix: &'ix Index, order: &str) -> &'ix Vec<u32> {
    match order {
        "cmc" | "mana" | "mv" => &ix.orders.cmc,
        "rarity" => &ix.orders.rarity,
        "set" => &ix.orders.set,
        "released" | "date" => &ix.orders.released,
        _ => &ix.orders.name,
    }
}

/// Walk the sort order collecting one page of ids: result-bitmap membership,
/// oracle-dedup skip, offset skip, then page fill.
fn select_page_ids(
    ix: &Index,
    ord: &[u32],
    bm: &RoaringBitmap,
    mode: DedupMode,
    paging: &SearchPaging<'_>,
) -> Vec<u32> {
    let mut ids: Vec<u32> = Vec::with_capacity(paging.per);
    let mut skipped = 0usize;
    let mut seen_rows: Option<HashSet<u64>> =
        (mode != DedupMode::Prints).then(|| HashSet::with_capacity(paging.per * 2));
    let iter: Box<dyn Iterator<Item = u32>> = if paging.desc {
        Box::new(ord.iter().rev().copied())
    } else {
        Box::new(ord.iter().copied())
    };
    for i in iter {
        if !bm.contains(i) {
            continue;
        }
        if let Some(rows) = &mut seen_rows {
            if !rows.insert(mode.key(ix, i)) {
                continue; // another printing of an already-listed oracle
            }
        }
        if skipped < paging.offset {
            skipped += 1;
            continue;
        }
        ids.push(i);
        if ids.len() == paging.per {
            break;
        }
    }
    ids
}

/// Join the page's pre-serialized card JSON into a data-array body.
fn join_card_json(ix: &Index, ids: &[u32]) -> String {
    let mut out =
        String::with_capacity(ids.iter().map(|&i| ix.jsons.raw_len(i as usize) + 1).sum());
    let mut rd = ix.jsons.reader();
    for (k, &i) in ids.iter().enumerate() {
        if k > 0 {
            out.push(',');
        }
        rd.append_to(i as usize, &mut out);
    }
    out
}

/// The pieces of a /cards/search request the link/envelope builders need.
struct SearchRequest<'p> {
    headers: &'p HeaderMap,
    params: &'p HashMap<String, String>,
    param_keys: &'p [String],
    paging: SearchPaging<'p>,
}

/// One assembled result page: joined card JSON plus pagination state.
struct SearchPage {
    joined: String,
    total: u64,
    has_more: bool,
    self_link: String,
    next_link: Option<String>,
}

/// The `self`/`next_page` links for one search page, plus the `has_more` flag
/// derived from the page fill vs. the total. Follows the request's own
/// paging style: offset in, offset out; otherwise page+1.
fn search_page_links(
    req: &SearchRequest<'_>,
    ids: &[u32],
    total: u64,
) -> (String, Option<String>, bool) {
    let has_more = ((req.paging.offset + ids.len()) as u64) < total;
    let (self_link, next_link) = if req.params.contains_key("offset") {
        (
            page_link(
                req.headers,
                req.params,
                req.param_keys,
                "offset",
                req.paging.offset,
            ),
            has_more.then(|| {
                page_link(
                    req.headers,
                    req.params,
                    req.param_keys,
                    "offset",
                    req.paging.offset + ids.len(),
                )
            }),
        )
    } else {
        (
            page_link(
                req.headers,
                req.params,
                req.param_keys,
                "page",
                req.paging.page as usize,
            ),
            has_more.then(|| {
                page_link(
                    req.headers,
                    req.params,
                    req.param_keys,
                    "page",
                    req.paging.page as usize + 1,
                )
            }),
        )
    };
    (self_link, next_link, has_more)
}

/// Count the page, pick its ids, build the links and join the card JSON.
fn build_search_page(
    ix: &Index,
    req: &SearchRequest<'_>,
    mode: DedupMode,
    bm: &RoaringBitmap,
) -> SearchPage {
    let total = result_total(ix, bm, mode);
    let ids = select_page_ids(
        ix,
        order_vectors(ix, req.paging.order),
        bm,
        mode,
        &req.paging,
    );
    // Scryfall puts its pagination cursor in `next_page`; callers that loop on
    // it (cardSets.js fetchMtgSet) stop after one page without it.
    let (self_link, next_link, has_more) = search_page_links(req, &ids, total);
    SearchPage {
        joined: join_card_json(ix, &ids),
        total,
        has_more,
        self_link,
        next_link,
    }
}

/// The full /cards/search JSON envelope.
fn search_body(
    req: &SearchRequest<'_>,
    page: &SearchPage,
    warnings: &[String],
    took_ms: f64,
) -> String {
    let warnings_json = serde_json::to_string(warnings).unwrap_or_else(|_| "[]".into());
    // Envelope parity with Scryfall's /cards/search: object/type/context list
    // markers plus self/next_page links (additive for existing consumers).
    format!(
        "{{\"object\":\"list\",\"type\":\"card\",\"context\":\"search\",\"data\":[{}],\"cards\":[{}],\"total_cards\":{},\"total\":{},\"page\":{},\"page_size\":{},\"per_page\":{},\"offset\":{},\"has_more\":{},\"self\":{},\"next_page\":{},\"took_ms\":{},\"warnings\":{}}}",
        page.joined,
        page.joined,
        page.total,
        page.total,
        req.paging.page,
        req.paging.per,
        req.paging.per,
        req.paging.offset,
        page.has_more,
        json_str(&page.self_link),
        match &page.next_link { Some(u) => json_str(u), None => "null".into() },
        took_ms,
        warnings_json,
    )
}

#[expect(
    clippy::implicit_hasher,
    reason = "axum's Query extractor requires a concrete HashMap in the handler signature"
)]
pub async fn search(
    State(st): State<SharedState>,
    headers: HeaderMap,
    RawQuery(raw_q): RawQuery,
    Query(p): Query<HashMap<String, String>>,
) -> Response {
    run_search(&st, &headers, raw_q.as_deref(), &p, EmptyPage::List)
}

/// `/cards/search` on the standalone server ([`crate::boot::scryfall_router`]):
/// same engine as [`search`], but an empty page answers like
/// api.scryfall.com (probed): no matches → 404 `not_found`, a page past the
/// last → 422 `validation_error`.
#[expect(
    clippy::implicit_hasher,
    reason = "axum's Query extractor requires a concrete HashMap in the handler signature"
)]
pub async fn search_scryfall(
    State(st): State<SharedState>,
    headers: HeaderMap,
    RawQuery(raw_q): RawQuery,
    Query(p): Query<HashMap<String, String>>,
) -> Response {
    run_search(
        &st,
        &headers,
        raw_q.as_deref(),
        &p,
        EmptyPage::ScryfallError,
    )
}

/// How a search route answers a page with no cards on it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EmptyPage {
    /// 200 with an empty `data` list (portal JSON API).
    List,
    /// Scryfall's 404 (no matches) / 422 (past the last page).
    ScryfallError,
}

/// Scryfall's error answer for an empty /cards/search page: 404 when the
/// query matched nothing, 422 when the page is past the last one. Details
/// text is upstream's (probed).
fn empty_page_error(total: u64) -> Response {
    let (status, code, details) = if total == 0 {
        (
            StatusCode::NOT_FOUND,
            "not_found",
            "Your query didn’t match any cards. Adjust your search terms or refer to the syntax guide at https://scryfall.com/docs/reference",
        )
    } else {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_error",
            "You have paginated beyond the end of these results, reduce your `page` parameter or refer to the syntax guide at https://scryfall.com/docs/reference",
        )
    };
    json_response(
        format!(
            "{{\"object\":\"error\",\"code\":\"{code}\",\"status\":{},\"details\":{}}}",
            status.as_u16(),
            json_str(details)
        ),
        status,
    )
}

/// One search request through the engine; `empty` picks how a page with
/// no cards answers.
fn run_search(
    st: &AppState,
    headers: &HeaderMap,
    raw_q: Option<&str>,
    p: &HashMap<String, String>,
    empty: EmptyPage,
) -> Response {
    let t0 = Instant::now();
    let param_keys = param_order(raw_q, p);
    let q = p.get("q").cloned().unwrap_or_default();
    let ix = &st.ix;
    let (nodes, mut warnings) = crate::query::parse_with(&q, Some(&ix.kw_enum));
    let mut paging = parse_search_paging(p);
    apply_sort_knobs(&nodes, &mut paging);
    let req = SearchRequest {
        headers,
        params: p,
        param_keys: &param_keys,
        paging,
    };

    let mut bm = eval(&nodes, ix, &mut warnings);
    if let Some(reject) = reject_sentinel(&mut warnings) {
        return reject;
    }
    // Scryfall default search dedups to one printing per oracle in BOTH
    // total_cards and data (unique:cards). unique:prints disables dedup;
    // unique:art dedups per (oracle, illustration). otag:/id: queries were
    // already oracle-deduplicated via their gated bitmaps — same rule now
    // applies uniformly.
    let mut unique: Option<u8> = None;
    collect_unique(&nodes, &mut unique);
    let mode = DedupMode::from_knob(unique);
    apply_pool_gate(ix, &nodes, mode, &mut bm);

    let page = build_search_page(ix, &req, mode, &bm);
    if empty == EmptyPage::ScryfallError && page.joined.is_empty() {
        return empty_page_error(page.total);
    }
    let body = search_body(
        &req,
        &page,
        &warnings,
        t0.elapsed().as_micros() as f64 / 1000.0,
    );
    json_response(body, StatusCode::OK)
}

/// One /api/suggest entry: the five fields the search box renders.
fn suggest_item(ix: &Index, i: u32) -> String {
    let c = &ix.cards[i as usize];
    let mut j = String::with_capacity(512);
    j.push_str("{\"name\":");
    j.push_str(&json_str(ix.s(c.name)));
    j.push_str(",\"set\":");
    j.push_str(&json_str(ix.s(c.set)));
    j.push_str(",\"type_line\":");
    j.push_str(&json_str(ix.s(c.type_line)));
    j.push_str(",\"image_small\":");
    j.push_str(&json_str(ix.s(c.image_small)));
    j.push_str(",\"id\":");
    j.push_str(&json_str(ix.s(c.id)));
    j.push('}');
    j
}

/// Prefix-name suggestions: the sorted prefix table scanned from q's binary
/// position, one entry per name (reprints skipped) up to `limit`.
fn prefix_suggestions(ix: &Index, q: &str, limit: usize) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    let mut last_name: u32 = u32::MAX;
    let start = ix
        .prefix
        .binary_search_by(|&(off, _)| ix.s(off).cmp(q))
        .unwrap_or_else(|pp| pp);
    for &(off, i) in &ix.prefix[start..] {
        if !ix.s(off).starts_with(q) {
            break;
        }
        let c = &ix.cards[i as usize];
        if c.name == last_name {
            continue; // dedupe reprints
        }
        last_name = c.name;
        items.push(suggest_item(ix, i));
        if items.len() >= limit {
            break;
        }
    }
    items
}

/// Best prefix-edit distance between q and any card-name token (len>=1), or
/// None when no token is close enough. Parallel-scan unit for the fuzzy
/// fallback.
fn fuzzy_hit(ix: &Index, q: &str, i: u32) -> Option<(u8, u32)> {
    let mut best = u8::MAX;
    crate::index::for_each_token(ix.name_lc(i), 1, &mut |t| {
        if let Some(d) = prefix_edit_dist(q, t) {
            if d < best {
                best = d;
            }
        }
    });
    (best != u8::MAX).then_some((best, i))
}

/// Scryfall-style fuzzy fallback when prefix matching is thin (e.g. "darc"
/// -> Dark Ritual): parallel prefix-edit-distance scan, closest first, one
/// entry per name, appended to `items` up to `limit`.
fn fuzzy_suggestions(ix: &Index, q: &str, limit: usize, items: &mut Vec<String>) {
    let cand = ix.fuzzy_name_cards(q);
    let ids: Vec<u32> = cand.iter().collect();
    let mut hits: Vec<(u8, u32)> = ids
        .into_par_iter()
        .filter_map(|i| fuzzy_hit(ix, q, i))
        .collect();
    hits.sort_unstable(); // distance first, then id
    let mut seen: HashSet<u32> = HashSet::new();
    for (_, i) in hits {
        if items.len() >= limit {
            break;
        }
        let name_off = ix.cards[i as usize].name;
        if !seen.insert(name_off) {
            continue;
        }
        items.push(suggest_item(ix, i));
    }
}

/// Token completions when the query ends with a partial operator key.
fn token_completions(q: &str) -> Vec<&'static str> {
    let Some(last) = q.split_whitespace().last() else {
        return Vec::new();
    };
    if last.contains(':') || last.starts_with("is:") || last.starts_with('c') {
        SUGGEST_TOKENS
            .iter()
            .copied()
            .filter(|t| t.starts_with(last) && *t != last)
            .take(8)
            .collect()
    } else {
        Vec::new()
    }
}

#[expect(
    clippy::implicit_hasher,
    reason = "axum's Query extractor requires a concrete HashMap in the handler signature"
)]
pub async fn suggest(
    State(st): State<SharedState>,
    Query(p): Query<HashMap<String, String>>,
) -> Response {
    let q = p
        .get("q")
        .cloned()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let limit: usize = p
        .get("limit")
        .and_then(|s| s.parse().ok())
        .unwrap_or(12)
        .clamp(1, 50);
    let ix = &st.ix;

    let mut items: Vec<String> = if q.is_empty() {
        Vec::new()
    } else {
        prefix_suggestions(ix, &q, limit)
    };

    if !q.is_empty() && items.len() < limit.min(4) && q.len() >= 3 {
        fuzzy_suggestions(ix, &q, limit, &mut items);
    }

    let tokens_json = token_completions(&q)
        .iter()
        .map(|t| json_str(t))
        .collect::<Vec<_>>()
        .join(",");
    let body = format!(
        "{{\"suggestions\":[{}],\"tokens\":[{}]}}",
        items.join(","),
        tokens_json
    );
    json_response(body, StatusCode::OK)
}

pub async fn card(State(st): State<SharedState>, Path(id): Path<String>) -> Response {
    match lookup_card(&st.ix, &id) {
        Some(i) => json_response(st.ix.jsons.get(i), StatusCode::OK),
        None => err(StatusCode::NOT_FOUND, &format!("card not found: {id}")),
    }
}

/// Resolve `id` by Scryfall uuid, `set/collector_number` (trailing `/lang`
/// ignored — this dump is English), or exact case-insensitive name.
fn lookup_card(ix: &Index, id: &str) -> Option<usize> {
    let id = id.trim_end_matches('/');
    // 1) by scryfall uuid
    if let Some(&i) = ix.id_map.get(id) {
        return Some(i as usize);
    }
    // 2) by set/collector_number e.g. "m19/295" (and "lea/1/en" from
    // getPrintingInLang — the third segment is the language we don't have)
    let segs: Vec<&str> = id.split('/').collect();
    if (segs.len() == 2 || segs.len() == 3) && !segs[0].is_empty() && !segs[1].is_empty() {
        if let Some(bm) = ix.set_idx.get(segs[0].to_lowercase().as_str()) {
            for i in bm {
                if ix.s(ix.cards[i as usize].collector_number) == segs[1] {
                    return Some(i as usize);
                }
            }
        }
    }
    // 3) exact name match (case-insensitive)
    let want = id.to_lowercase();
    ix.orders
        .name
        .iter()
        .find(|&&i| ix.name_lc(i) == want.as_str())
        .map(|&i| i as usize)
}

/// POST /cards/collection — Scryfall's bulk identifier lookup (≤75 per
/// request). The backend leans on this for price refresh and limited-mode
/// matching, so the local sidecar answers it or those features break under
/// `LOCAL_SCRYFALL_ENABLED`. Same shape: `{object:"list", data:[…], not_found:[…]}`.
pub async fn collection(
    State(st): State<SharedState>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let ix = &st.ix;
    let identifiers: Vec<serde_json::Value> = body
        .get("identifiers")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if identifiers.len() > 75 {
        return err(
            StatusCode::BAD_REQUEST,
            "identifiers cannot contain more than 75 elements",
        );
    }
    let mut found: Vec<String> = Vec::with_capacity(identifiers.len());
    let mut not_found: Vec<String> = Vec::new();
    for ident in identifiers {
        let key = if let Some(id) = ident.get("id").and_then(|v| v.as_str()) {
            id.to_string()
        } else if let (Some(set), Some(num)) = (
            ident.get("set").and_then(|v| v.as_str()),
            ident.get("collector_number").and_then(|v| v.as_str()),
        ) {
            format!("{set}/{num}")
        } else if let Some(name) = ident.get("name").and_then(|v| v.as_str()) {
            name.to_string()
        } else {
            not_found.push(ident.to_string());
            continue;
        };
        match lookup_card(ix, &key) {
            Some(i) => found.push(ix.jsons.get(i)),
            None => not_found.push(ident.to_string()),
        }
    }
    json_response(
        format!(
            "{{\"object\":\"list\",\"uri\":null,\"total_cards\":{},\"has_more\":false,\"data\":[{}],\"not_found\":[{}]}}",
            found.len(),
            found.join(","),
            not_found.join(",")
        ),
        StatusCode::OK,
    )
}

/// GET /api/sets — startup-cached set summaries (see `Index::sets`).
/// Query params:
///   `q=<name/code substring>`
///   `type=<set_type>[,<set_type>…]`   (multi allowed, e.g. type=box,core)
///   `order=date|set|block|cards`       (default: date desc)
/// Response keeps the historical fields (`code`,`name`,`set_type`,`released_at`,
/// `card_count`,`sample_image`) and adds `block`/`parent_set`/`icon_svg_uri`/
/// `printed_size`/`digital`/`foil_only`/`nonfoil_only` from the vendored Scryfall
/// set metadata (additive only).
#[expect(
    clippy::implicit_hasher,
    reason = "axum's Query extractor requires a concrete HashMap in the handler signature"
)]
pub async fn sets(
    State(st): State<SharedState>,
    Query(p): Query<HashMap<String, String>>,
) -> Response {
    sets_response(&st, &p, SetsEnvelope::Portal)
}

/// Scryfall-compatible alias for `GET /sets` (the path the backend hits when
/// `LOCAL_SCRYFALL_ENABLED` swaps the baseURL). Content-negotiated: Scrybox
/// sends `Accept: application/json` and gets the Scryfall /sets envelope
/// (object:"list", data[] with per-record object:"set"); a browser
/// navigating to /sets keeps getting the 301 to the sets SPA.
#[expect(
    clippy::implicit_hasher,
    reason = "axum's Query extractor requires a concrete HashMap in the handler signature"
)]
pub async fn sets_list_scryfall(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Query(p): Query<HashMap<String, String>>,
) -> Response {
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if accept.contains("application/json") {
        sets_response(&st, &p, SetsEnvelope::Scryfall)
    } else {
        (
            StatusCode::MOVED_PERMANENTLY,
            [(header::LOCATION, "/sets.html")],
        )
            .into_response()
    }
}

/// Which wire envelope the set list gets: the Scryfall /sets list shape or
/// the sidecar portal shape (enum over the old `scryfall: bool` parameter).
#[derive(Clone, Copy)]
enum SetsEnvelope {
    Scryfall,
    Portal,
}

fn sets_response(
    st: &SharedState,
    p: &HashMap<String, String>,
    envelope: SetsEnvelope,
) -> Response {
    let t0 = Instant::now();
    let ix = &st.ix;
    let types = parse_set_type_filter(p);
    let q = p.get("q").map(|s| s.to_lowercase()).unwrap_or_default();
    let order = p.get("order").map_or("date", String::as_str);

    let mut rows: Vec<&crate::index::SetEntry> = ix
        .sets
        .iter()
        .filter(|e| set_row_matches(ix, e, &types, &q))
        .collect();

    // Same records under both envelopes; only the wrapper differs (additive
    // fields are harmless to the portal, which reads `.sets`).
    sort_set_rows(ix, &mut rows, order);
    let rows_json = rows
        .iter()
        .map(|e| set_record_json(ix, e))
        .collect::<Vec<_>>()
        .join(",");
    let took_ms = t0.elapsed().as_micros() as f64 / 1000.0;
    let body = match envelope {
        // Scryfall's /sets is single-page: has_more is always false.
        SetsEnvelope::Scryfall => format!(
            "{{\"object\":\"list\",\"data\":[{rows_json}],\"has_more\":false,\"total\":{},\"took_ms\":{took_ms:.3}}}",
            rows.len(),
        ),
        SetsEnvelope::Portal => format!(
            "{{\"sets\":[{rows_json}],\"total\":{},\"took_ms\":{took_ms:.3}}}",
            rows.len(),
        ),
    };
    json_response(body, StatusCode::OK)
}

/// `type=a,b` filter values, trimmed + lowercased; empty = no filter.
fn parse_set_type_filter(p: &HashMap<String, String>) -> Vec<String> {
    p.get("type")
        .map(|s| {
            s.split(',')
                .map(|t| t.trim().to_lowercase())
                .filter(|t| !t.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Row filter: optional `set_type` list (exact match on lowercased values)
/// plus the q substring over name and code.
fn set_row_matches(ix: &Index, e: &crate::index::SetEntry, types: &[String], q: &str) -> bool {
    if !types.is_empty() && !types.iter().any(|t| ix.s(e.set_type) == *t) {
        return false;
    }
    if !q.is_empty()
        && !ix.s(e.name).to_lowercase().contains(q)
        && !ix.s(e.code).to_lowercase().contains(q)
    {
        return false;
    }
    true
}

/// Sort modes for the set list; default is release-date desc.
fn sort_set_rows(ix: &Index, rows: &mut [&crate::index::SetEntry], order: &str) {
    let has_blocks = ix.sets.iter().any(|e| e.block_rank != u32::MAX);
    match order {
        "set" | "name" => rows.sort_unstable_by_key(|e| ix.s(e.name).to_lowercase()),
        "cards" => rows.sort_unstable_by(|a, b| {
            b.card_count
                .cmp(&a.card_count)
                .then_with(|| b.released.cmp(&a.released))
                .then_with(|| ix.s(a.name).cmp(ix.s(b.name)))
        }),
        "block" | "group" => {
            if has_blocks {
                // Blocks in vendored (chronological) order first — sets within a
                // block by release date asc; unblocked sets after, newest first.
                rows.sort_unstable_by(|a, b| {
                    let ua = a.block_rank == u32::MAX;
                    let ub = b.block_rank == u32::MAX;
                    match (ua, ub) {
                        (true, true) => b
                            .released
                            .cmp(&a.released)
                            .then_with(|| ix.s(a.name).cmp(ix.s(b.name))),
                        (true, false) => std::cmp::Ordering::Greater,
                        (false, true) => std::cmp::Ordering::Less,
                        (false, false) => a
                            .block_rank
                            .cmp(&b.block_rank)
                            .then_with(|| a.released.cmp(&b.released))
                            .then_with(|| ix.s(a.name).cmp(ix.s(b.name))),
                    }
                });
            } else {
                rows.sort_unstable_by(|a, b| {
                    ix.s(a.set_type)
                        .cmp(ix.s(b.set_type))
                        .then_with(|| b.released.cmp(&a.released))
                        .then_with(|| ix.s(a.name).cmp(ix.s(b.name)))
                });
            }
        }
        _ => rows.sort_unstable_by(|a, b| {
            b.released
                .cmp(&a.released)
                .then_with(|| ix.s(a.name).cmp(ix.s(b.name)))
        }),
    }
}

/// Append `off`'s arena string as a JSON string, or `null` for the `u32::MAX`
/// "absent" sentinel.
fn push_arena_or_null(ix: &Index, out: &mut String, off: u32) {
    if off == u32::MAX {
        out.push_str("null");
    } else {
        out.push_str(&json_str(ix.s(off)));
    }
}

/// One set-list record: the historical portal fields plus the additive
/// vendored Scryfall set-metadata fields.
fn set_record_json(ix: &Index, e: &crate::index::SetEntry) -> String {
    let mut out = String::with_capacity(320);
    out.push_str("{\"object\":\"set\",\"code\":");
    out.push_str(&json_str(ix.s(e.code)));
    out.push_str(",\"name\":");
    out.push_str(&json_str(ix.s(e.name)));
    out.push_str(",\"set_type\":");
    out.push_str(&json_str(ix.s(e.set_type)));
    out.push_str(",\"released_at\":");
    if e.released == 0 {
        out.push_str("null");
    } else {
        let d = e.released.to_string();
        push_fmt(
            &mut out,
            format_args!("\"{}-{}-{}\"", &d[0..4], &d[4..6], &d[6..8]),
        );
    }
    out.push_str(",\"card_count\":");
    push_fmt(&mut out, format_args!("{}", e.card_count));
    out.push_str(",\"sample_image\":");
    push_arena_or_null(ix, &mut out, e.sample_image);
    // --- additive fields (vendored Scryfall set metadata) ---
    out.push_str(",\"block\":");
    push_arena_or_null(ix, &mut out, e.block);
    out.push_str(",\"parent_set\":");
    push_arena_or_null(ix, &mut out, e.parent_set);
    // Scryfall's /sets shape names the parent's code `parent_set_code`;
    // the backend's listAllSets filters on it to skip child sets.
    out.push_str(",\"parent_set_code\":");
    push_arena_or_null(ix, &mut out, e.parent_set);
    out.push_str(",\"icon_svg_uri\":");
    push_arena_or_null(ix, &mut out, e.icon);
    out.push_str(",\"printed_size\":");
    if e.printed_size == u32::MAX {
        out.push_str("null");
    } else {
        push_fmt(&mut out, format_args!("{}", e.printed_size));
    }
    push_fmt(
        &mut out,
        format_args!(
            ",\"digital\":{},\"foil_only\":{},\"nonfoil_only\":{}",
            e.digital, e.foil_only, e.nonfoil_only
        ),
    );
    out.push('}');
    out
}

/// GET /api/set/{code} — detail envelope for one set (record + block +
/// `parent_set` + type counts), pre-serialized once at startup
/// (`Index::load_set_meta`). 404 mirrors Scryfall's error shape.
pub async fn set_detail(State(st): State<SharedState>, Path(code): Path<String>) -> Response {
    let want = code.trim().to_lowercase();
    if want.is_empty() || want.len() > 32 {
        return json_response(
            format!(
                "{{\"object\":\"error\",\"code\":\"not_found\",\"status_code\":404,\"details\":\"Set {want} not found\"}}"
            ),
            StatusCode::NOT_FOUND,
        );
    }
    let ix = &st.ix;
    for e in &ix.sets {
        if ix.s(e.code).eq_ignore_ascii_case(&want) {
            if let Some(j) = ix.set_detail_json.get(&e.code) {
                return json_response(j.to_string(), StatusCode::OK);
            }
            break;
        }
    }
    json_response(
        format!(
            "{{\"object\":\"error\",\"code\":\"not_found\",\"status_code\":404,\"details\":\"Set {want} not found\"}}"
        ),
        StatusCode::NOT_FOUND,
    )
}

pub async fn health(State(st): State<SharedState>) -> Response {
    let ix = &st.ix;
    let rss_mb = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<f64>().ok())
                .map(|kb| (kb / 1024.0) as usize)
        })
        .unwrap_or(0);
    let body = format!(
        "{{\"status\":\"ok\",\"cards\":{},\"unique_strings\":{},\"index_build_ms\":{},\"index_parse_and_build_ms\":{},\"uptime_s\":{},\"rss_mb\":{},\"formats\":{},\"server\":\"scryfall-api/local\"}}",
        ix.cards.len(),
        ix.strings.len(),
        ix.build_ms,
        ix.build_ms,
        st.started.elapsed().as_secs(),
        rss_mb,
        crate::index::NFORMATS,
    );
    json_response(body, StatusCode::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_pages_default_to_scryfall_size_so_offsets_line_up() {
        let mut params = HashMap::new();
        params.insert("page".to_string(), "3".to_string());
        let paging = parse_search_paging(&params);
        assert_eq!(paging.per, 175, "default page size must match Scryfall's");
        assert_eq!(paging.offset, 350, "page 3 starts after two full pages");
    }
}
