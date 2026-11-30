use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use http_body_util::BodyExt;
use hyper::header::{ACCEPT, USER_AGENT};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use serde_json::{json, Map, Value};

use crate::collection_writes::{js_falsy, js_to_string};
use crate::decks_reads::{js_number, js_trim, root_collator};

const USER_AGENT_NAME: &str = "Scrybox";
const MANAPOOL_DEFAULT_BASE: &str = "https://manapool.com/api/v1";
const MANAPOOL_LIST_PATH: &str = "/buyer/orders";
const MP_CRED_UNSET_MESSAGE: &str = "ManaPool credentials are not configured";

pub const MP_UNAUTH_MESSAGE: &str = "ManaPool rejected the saved credentials. Check the account email and the access token under ManaPool \u{2192} account \u{2192} Integration settings, then save them again.";
pub const MP_RATE_LIMIT_MESSAGE: &str = "ManaPool is rate-limiting this account right now (too many requests or too much traffic). Wait a minute and try again.";

// ---------------------------------------------------------------------------
// Outbound leg (httpGet twin). Trait so tests inject a stub client exactly
// like the Node unit tests inject httpGet.
// ---------------------------------------------------------------------------

pub struct MpResponse {
    pub status: u16,
    pub body: Value,
}

#[derive(Debug)]
pub struct MpError {
    /// JS `err.status` (route fold uses `err.status ? : 502` — 0 behaves as
    /// absent, hence Option).
    pub status: Option<u16>,
    pub message: String,
    pub list_unavailable: bool,
    /// err.observedKeys (only the detail-not-found and parse arms set it;
    /// never reaches the slice-1 responses — the recent route never sees it).
    pub observed_keys: Option<Vec<Value>>,
}

impl MpError {
    /// Plain status+message error (every `err()` site is a list-available
    /// failure; the two `list_unavailable` errors are built as literals).
    fn err(status: u16, message: impl Into<String>) -> Self {
        Self {
            status: Some(status),
            message: message.into(),
            list_unavailable: false,
            observed_keys: None,
        }
    }
}

pub trait MpHttp: Send + Sync {
    fn get(
        &self,
        url: String,
        extra_headers: Vec<(String, String)>,
    ) -> Pin<Box<dyn Future<Output = Result<MpResponse, MpError>> + Send + 'static>>;
}

type MpClient = Client<HttpsConnector<HttpConnector>, String>;

/// Shared HTTPS connector, cached. `with_native_roots` returns Err on hosts
/// with no usable native root certificates (slim images, broken
/// ca-certificates), so the `OnceLock` caches the whole `Result` and callers
/// fold the error into their own 502 path instead of panicking on a request
/// path.
fn mp_connector() -> Result<&'static HttpsConnector<HttpConnector>, String> {
    static CONNECTOR: OnceLock<Result<HttpsConnector<HttpConnector>, String>> = OnceLock::new();
    CONNECTOR
        .get_or_init(|| {
            HttpsConnectorBuilder::new()
                .with_native_roots()
                .map(|b| b.https_or_http().enable_http1().build())
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(String::clone)
}

fn mp_client_with(https: HttpsConnector<HttpConnector>) -> MpClient {
    Client::builder(hyper_util::rt::TokioExecutor::new())
        .pool_idle_timeout(Duration::from_secs(30))
        .build(https)
}

/// Fallible shared client for the marketplace HTTP leg: a native-roots
/// failure surfaces as `Err`, which `RealHttp::get` maps through `net_fail`
/// to the existing 502 "Marketplace request failed: …" response.
pub(crate) fn mp_client_checked() -> Result<&'static MpClient, String> {
    static CLIENT: OnceLock<Result<MpClient, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| mp_connector().cloned().map(mp_client_with))
        .as_ref()
        .map_err(String::clone)
}

/// Shared client for sibling legs that carry no typed error of their own
/// (`decks_combos` providers). Its signature is owned outside this lane, so
/// on the (already certificate-broken) zero-root host it degrades to a client
/// with an EMPTY trust store instead of panicking: every TLS handshake then
/// fails with a typed per-request error, which those callers fold into their
/// existing network-failure arms. The marketplace request path never touches
/// this — it goes through `mp_client_checked` and answers the existing 502.
pub(crate) fn mp_client() -> &'static MpClient {
    match mp_client_checked() {
        Ok(client) => client,
        Err(e) => {
            static ZERO_ROOTS: OnceLock<MpClient> = OnceLock::new();
            tracing::error!(error = %e, "marketplace: no native root certificates; TLS requests will fail per-request");
            ZERO_ROOTS.get_or_init(mp_client_with_zero_roots)
        }
    }
}

/// The zero-root fallback connector: same http1-or-http shape as
/// `mp_connector`, but trusting no roots so the client still builds and
/// every handshake fails `UnknownIssuer` at request time.
fn mp_client_with_zero_roots() -> MpClient {
    // INFALLIBLE: an empty trust store has nothing to parse and the
    // default verifier accepts it — ClientConfig::builder() only fails on
    // malformed roots/ciphers, neither of which is supplied here.
    let config = tokio_rustls::rustls::ClientConfig::builder()
        .with_root_certificates(tokio_rustls::rustls::RootCertStore::empty())
        .with_no_client_auth();
    let https = HttpsConnector::from((HttpConnector::new(), Arc::new(config)));
    mp_client_with(https)
}

/// `Number(process.env.MARKETPLACE_TIMEOUT_MS || 16000)` — the `||` runs on
/// the RAW string (unset/'' take the default); Number('0')=0 keeps axios'
/// "no timeout" (modelled with `u64::MAX`), a `NaN` timeout arms an instant
/// axios timer (clamped to 1 ms; tokio rejects 0 with the same observable
/// instant failure).
fn http_timeout_ms() -> u64 {
    match std::env::var("MARKETPLACE_TIMEOUT_MS") {
        Ok(raw) if !raw.is_empty() => {
            let n = js_number(Some(&Value::String(raw)));
            if n.is_nan() {
                1
            } else if n <= 0.0 {
                u64::MAX / 2
            } else {
                (n as u64).max(1)
            }
        }
        _ => 16000,
    }
}

fn net_fail(err: impl std::fmt::Display) -> MpError {
    MpError::err(502, format!("Marketplace request failed: {err}"))
}

pub struct RealHttp;

impl MpHttp for RealHttp {
    fn get(
        &self,
        url: String,
        extra_headers: Vec<(String, String)>,
    ) -> Pin<Box<dyn Future<Output = Result<MpResponse, MpError>> + Send + 'static>> {
        Box::pin(async move {
            let mut b = hyper::Request::builder()
                .method(hyper::Method::GET)
                .uri(&url)
                .header(USER_AGENT, USER_AGENT_NAME)
                .header(ACCEPT, "application/json");
            for (k, v) in extra_headers {
                b = b.header(k, v);
            }
            let req = match b.body(String::new()) {
                Ok(r) => r,
                Err(e) => return Err(net_fail(e)),
            };
            let timeout = http_timeout_ms();
            let client = match mp_client_checked() {
                Ok(c) => c,
                Err(e) => return Err(net_fail(e)),
            };
            let res = tokio::time::timeout(Duration::from_millis(timeout), client.request(req))
                .await
                .map_err(|e| {
                    tracing::debug!(error = ?e, elapsed_ms = timeout, "marketplace request timeout");
                    net_fail(format!("timeout of {timeout}ms exceeded"))
                })?
                .map_err(net_fail)?;
            let status = res.status().as_u16();
            let bytes = res
                .into_body()
                .collect()
                .await
                .map_err(net_fail)?
                .to_bytes();
            let text = String::from_utf8_lossy(&bytes).into_owned();
            // axios: a JSON body arrives parsed; a string body that will not
            // parse folds to {raw} for the callers.
            let body =
                serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!({ "raw": text }));
            Ok(MpResponse { status, body })
        })
    }
}

fn manapool_base() -> String {
    std::env::var("MANAPOOL_API_BASE").unwrap_or_else(|_| MANAPOOL_DEFAULT_BASE.to_string())
}

fn mp_headers(creds: &Creds) -> Vec<(String, String)> {
    vec![
        ("X-ManaPool-Email".to_string(), creds.email.clone()),
        ("X-ManaPool-Access-Token".to_string(), creds.token.clone()),
    ]
}

/// JS encodeURIComponent (unreserved: A-Za-z0-9 - _ . ! ~ * ' ( )).
fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii_alphanumeric()
            || matches!(c, '-' | '_' | '.' | '!' | '~' | '*' | '\'' | '(' | ')')
        {
            out.push(c);
        } else {
            for b in c.to_string().as_bytes() {
                out.push('%');
                out.push(upper_hex_nibble(b >> 4));
                out.push(upper_hex_nibble(b & 0x0f));
            }
        }
    }
    out
}

fn upper_hex_nibble(nibble: u8) -> char {
    char::from(if nibble < 10 {
        b'0' + nibble
    } else {
        b'A' + nibble - 10
    })
}

// ---------------------------------------------------------------------------
// JS math/string helpers (UTF-16 code-unit semantics, matching V8)
// ---------------------------------------------------------------------------

/// JS number -> JSON: whole f64s serialise like JS (2, not 2.0).
pub(super) fn js_num_json(x: f64) -> Value {
    if x.fract() == 0.0 && x.abs() <= 9.007_199_254_740_991e15 {
        Value::Number(serde_json::Number::from(x as i64))
    } else {
        Value::from(x)
    }
}

fn u16s(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn js_slice(s: &str, start: usize, end: usize) -> String {
    let u = u16s(s);
    let hi = end.min(u.len());
    if start >= hi {
        return String::new();
    }
    String::from_utf16_lossy(&u[start..hi])
}

pub(super) fn js_len(s: &str) -> usize {
    u16s(s).len()
}

/// `String(x || '')` — falsy takes the empty string.
pub(super) fn to_str_or_empty(v: Option<&Value>) -> String {
    if v.is_none() || js_falsy(v) {
        String::new()
    } else {
        js_to_string(v)
    }
}

/// settingsViews... (utils/marketplaceOrders.js) maskSecret twin; '•' and
/// '…' are one UTF-16 code unit each.
pub fn mask_secret(secret: Option<&Value>) -> String {
    let s = to_str_or_empty(secret);
    if s.is_empty() {
        return String::new();
    }
    let n = js_len(&s);
    if n <= 8 {
        return "\u{2022}\u{2022}\u{2022}\u{2022}".to_string();
    }
    format!(
        "{}\u{2026}{} ({} chars)",
        js_slice(&s, 0, 3),
        js_slice(&s, n - 4, n),
        n
    )
}

/// maskEmail twin: keep 2 local chars + stable-width bullets + full domain;
/// anything without a usable '@' keeps first char + '…' (never blanked).
pub fn mask_email(email: Option<&Value>) -> String {
    let s = to_str_or_empty(email);
    if s.is_empty() {
        return String::new();
    }
    let at = u16s(&s).iter().position(|c| *c == u16::from(b'@'));
    match at {
        None | Some(0) => format!("{}\u{2026}", js_slice(&s, 0, 1)),
        Some(at) => {
            let user = js_slice(&s, 0, at);
            let domain = js_slice(&s, at + 1, usize::MAX);
            let n = ((js_len(&user) as i64) - 2).clamp(2, 8);
            format!(
                "{}{}@{}",
                js_slice(&user, 0, 2),
                "\u{2022}".repeat(n as usize),
                domain
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Pure folds (utils/marketplaceOrders.js twins)
// ---------------------------------------------------------------------------

fn is_js_ws(c: char) -> bool {
    matches!(
        c,
        ' ' | '\t'
            | '\u{000b}'
            | '\u{000c}'
            | '\r'
            | '\n'
            | '\u{00a0}'
            | '\u{feff}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
    )
}

/// `/^[^@\s]+@[^@\s]+\.[^@\s]+$/` with JS's exact \s class (JS \s excludes
/// `U+0085` and includes `U+FEFF` — not `Rust`'s `\p{White_Space}`).
pub(super) fn email_valid(email: &str) -> bool {
    let in_class = |c: char| c != '@' && !is_js_ws(c);
    let chars: Vec<char> = email.chars().collect();
    let Some(at) = chars.iter().position(|c| *c == '@') else {
        return false;
    };
    // Both segments forbid '@', so a second '@' anywhere fails both ways.
    if at < 1 || !chars[..at].iter().all(|c| in_class(*c)) {
        return false;
    }
    let rest = &chars[at + 1..];
    if rest.is_empty() || !rest.iter().all(|c| in_class(*c)) {
        return false;
    }
    // The '\.' needs a dot at rest-index >= 1 with >= 1 class char after it.
    match rest.iter().position(|c| *c == '.') {
        Some(dot) => dot >= 1 && dot < rest.len() - 1,
        None => false,
    }
}

/// /^[A-Za-z0-9_-]{1,64}$/
pub(super) fn order_number_shape_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub(super) fn mp_uuid(num: &str) -> bool {
    // /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i
    let parts: Vec<&str> = num.split('-').collect();
    let lens = [8usize, 4, 4, 4, 12];
    parts.len() == 5
        && parts
            .iter()
            .zip(lens)
            .all(|(p, l)| p.len() == l && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// utils `pick()`: first name where `obj && obj[n] != null && obj[n] !== ''`.
/// (obj falsy — null/0/''/false — reads nothing at all.)
pub(super) fn pick(obj: Option<&Value>, names: &[&str]) -> Option<Value> {
    let o = obj.filter(|v| !js_falsy(Some(v)))?;
    for n in names {
        if let Some(v) = o.get(n) {
            let ok = !v.is_null() && v.as_str().is_none_or(|s| !s.is_empty());
            if ok {
                return Some(v.clone());
            }
        }
    }
    None
}

/// A non-empty JSON array whose every entry is an object.
fn all_object_array(v: &Value) -> Option<Vec<Value>> {
    let Value::Array(a) = v else {
        return None;
    };
    if a.is_empty() || !a.iter().all(Value::is_object) {
        return None;
    }
    Some(a.clone())
}

/// First non-empty array under any of `keys` (no object gate — matches the
/// Node inner-loop `Array.isArray(body[k][ik]) && body[k][ik].length`).
fn first_nonempty_array(v: &Value, keys: &[&str]) -> Option<Vec<Value>> {
    for ik in keys {
        if let Some(Value::Array(inner)) = v.get(ik) {
            if !inner.is_empty() {
                return Some(inner.clone());
            }
        }
    }
    None
}

pub(super) fn order_array(body: &Value) -> Vec<Value> {
    if let Value::Array(a) = body {
        return a.clone();
    }
    if !body.is_object() {
        return Vec::new();
    }
    for k in [
        "data",
        "orders",
        "results",
        "items",
        "list",
        "records",
        "orderResults",
    ] {
        let Some(v) = body.get(k) else { continue };
        if let Some(a) = all_object_array(v) {
            return a;
        }
        if v.is_object() {
            if let Some(a) = first_nonempty_array(v, &["data", "orders", "results"]) {
                return a;
            }
        }
    }
    Vec::new()
}

pub(super) fn sum_item_counts(order: &Value) -> f64 {
    // sellers.reduce((n, s) => n + (Number(s && s.item_count) || 0), 0)
    match order.get("order_seller_details") {
        Some(Value::Array(sellers)) => sellers
            .iter()
            .map(|s| {
                let x = match s {
                    v if js_falsy(Some(v)) => js_number(Some(&Value::Null)), // Number(falsy s)
                    v => js_number(v.get("item_count")),
                };
                if js_falsy(Some(&Value::from(x))) {
                    0.0
                } else {
                    x
                }
            })
            .sum(),
        _ => 0.0,
    }
}

/// `Number(x) || 0`, Math.trunc'd by the caller where JS truncates.
pub(super) fn number_or_zero(v: Option<&Value>) -> f64 {
    let x = js_number(v);
    if js_falsy(Some(&Value::from(x))) {
        0.0
    } else {
        x
    }
}

pub(super) fn unwrap_manapool_order(body: &Value) -> Option<&Value> {
    if !(body.is_object() || body.is_array()) {
        return None; // !body || typeof !== 'object' (arrays are 'object')
    }
    if let Some(o) = body.get("order") {
        if o.is_object() {
            return Some(o);
        }
    }
    Some(body)
}

pub(super) fn manapool_nested_items(order: &Value) -> Vec<Value> {
    match order.get("order_seller_details") {
        Some(Value::Array(sellers)) => sellers
            .iter()
            .filter_map(|s| match s.get("items") {
                Some(Value::Array(items)) if !items.is_empty() => Some(items.clone()),
                _ => None,
            })
            .flatten()
            .collect(),
        _ => Vec::new(),
    }
}

fn is_manapool_sealed(product: Option<&Value>) -> bool {
    let p = match product {
        Some(p) if p.is_object() => p,
        _ => return false,
    };
    let type_s = to_str_or_empty(p.get("product_type")).to_lowercase();
    if !type_s.is_empty() && type_s != "mtg_single" {
        return true;
    }
    p.get("sealed").is_some_and(|x| !js_falsy(Some(x))) && p.get("single").is_none()
}

pub(super) const LINE_KEYS: [&str; 8] = [
    "items",
    "lineItems",
    "line_items",
    "products",
    "orderItems",
    "cards",
    "contents",
    "entries",
];
const SEALED_KINDS: [&str; 8] = [
    "sealed",
    "bundle",
    "box",
    "case",
    "display",
    "accessory",
    "accessories",
    "supplies",
];

/// eachProductLines: returns (product-to-read-identity, wider-row).
fn each_product_lines(item: &Value) -> (Value, Value) {
    if let Some(p) = item.get("product") {
        if p.is_object() {
            // `p.single || p.sealed || p.product || p` — first TRUTHY (every
            // object is truthy; primitives need truthiness).
            let s = ["single", "sealed", "product"]
                .iter()
                .filter_map(|k| p.get(k))
                .find(|v| !js_falsy(Some(v)))
                .cloned()
                .unwrap_or_else(|| p.clone());
            if s.is_object() || s.is_array() {
                return (s, p.clone());
            }
        }
    }
    for k in ["card", "single", "sku", "printing"] {
        if let Some(v) = item.get(k) {
            if v.is_object() {
                return (v.clone(), item.clone());
            }
        }
    }
    (item.clone(), item.clone())
}

macro_rules! static_re {
    ($name:ident, $pattern:literal) => {
        fn $name() -> &'static regex::Regex {
            static RE: OnceLock<regex::Regex> = OnceLock::new();
            // INFALLIBLE: static regex literal, compiled once and exercised by unit tests (macro only accepts literals)
            RE.get_or_init(|| regex::Regex::new($pattern).expect("static regex"))
        }
    };
}

static_re!(
    re_sealed_kind_word,
    r"\b(sealed|booster|bundle|display|case|brick)\b"
);
static_re!(
    re_box_accessory,
    r"(?i)\bbox(es)?\b|binder|sleeves|protector|playmat|deck box|storage"
);
static_re!(
    re_foil_finish,
    r"holofoil|etched|showcase|textless|overlay|borderless"
);
static_re!(re_foil_word, r"\bfoil\b");
static_re!(re_nonfoil_word, r"non-?foil");
static_re!(re_digits, r"^\d+$");

pub(super) fn is_sealed_line(prod: &Value, item: &Value) -> bool {
    let kind = pick(
        Some(prod),
        &["kind", "product_type", "productType", "type", "category"],
    )
    .or_else(|| {
        pick(
            Some(item),
            &["kind", "product_type", "productType", "type", "category"],
        )
    })
    .map(|v| js_to_string(Some(&v)).to_lowercase())
    .unwrap_or_default();
    let sealed_flag = pick(Some(prod), &["is_sealed", "isSealed", "sealed"])
        .or_else(|| pick(Some(item), &["is_sealed", "isSealed", "sealed"]));
    let flag_hit = match sealed_flag.as_ref() {
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_f64() == Some(1.0),
        Some(Value::String(s)) => s == "1",
        _ => false,
    };
    if flag_hit {
        return true;
    }
    if SEALED_KINDS.contains(&kind.as_str()) {
        return true;
    }
    let name = pick(Some(prod), &["name", "title"])
        .or_else(|| pick(Some(item), &["name", "productName"]))
        .map(|v| js_to_string(Some(&v)).to_lowercase())
        .unwrap_or_default();
    if re_sealed_kind_word().is_match(&name) {
        return true;
    }
    if re_box_accessory().is_match(&name)
        && pick(
            Some(prod),
            &[
                "scryfallId",
                "scryfall_id",
                "tcgplayerProductId",
                "product_id",
            ],
        )
        .is_none()
        && pick(Some(prod), &["set", "setCode", "set_code"]).is_none()
    {
        return true;
    }
    false
}

fn is_foilish(item: &Value) -> bool {
    // `item.isFoil ?? item.foil ?? item.is_foil` — ?? skips ONLY null/undefined.
    let flag = ["isFoil", "foil", "is_foil"]
        .iter()
        .filter_map(|k| item.get(k))
        .find(|v| !v.is_null())
        .cloned();
    match flag.as_ref() {
        Some(Value::Bool(true)) => return true,
        Some(Value::Number(n)) if n.as_f64() == Some(1.0) => return true,
        Some(Value::String(s)) if s == "1" => return true,
        _ => {}
    }
    let fid = {
        let raw = ["finish_id", "finishId"]
            .iter()
            .filter_map(|k| item.get(k))
            .find(|v| !v.is_null())
            .map(|v| js_to_string(Some(v)))
            .unwrap_or_default();
        js_trim(&raw).to_uppercase()
    };
    if fid == "FO" || fid == "FOIL" {
        return true;
    }
    let finish = ["finish", "printing", "edge"]
        .iter()
        .map(|k| to_str_or_empty(item.get(k)))
        .find(|s| !s.is_empty())
        .unwrap_or_default()
        .to_lowercase();
    let name = ["name", "productName"]
        .iter()
        .map(|k| to_str_or_empty(item.get(k)))
        .find(|s| !s.is_empty())
        .unwrap_or_default()
        .to_lowercase();
    if re_foil_finish().is_match(&format!("{finish} {name}")) {
        return true;
    }
    if re_foil_word().is_match(&name) && !re_nonfoil_word().is_match(&name) {
        return true;
    }
    if finish.contains("foil") && !finish.contains("non") {
        return true;
    }
    false
}

pub(super) fn unit_price_cents(item: &Value) -> Option<f64> {
    let cents = ["price_cents", "priceCents", "unit_price_cents"]
        .iter()
        .filter_map(|k| item.get(k))
        .find(|v| !v.is_null());
    if let Some(c) = cents {
        let n = js_number(Some(c));
        if n.is_finite() && n >= 0.0 {
            return Some(n.round());
        }
    }
    let dollars = ["price", "unitPrice", "pricePaid", "unit_price"]
        .iter()
        .filter_map(|k| item.get(k))
        .find(|v| !v.is_null());
    let d = js_number(Some(dollars?));
    if !d.is_finite() || d < 0.0 {
        return None;
    }
    Some(if d > 500.0 {
        d.round()
    } else {
        (d * 100.0).round()
    })
}

/// mapCondition(raw, fallback='Near Mint'): `CONDITION_MAP` exact, then
/// uppercased, else fallback. ''/null take the fallback directly.
pub fn map_condition(raw: Option<&Value>) -> String {
    map_condition_fb(raw, "Near Mint")
}

/// `CONDITION_MAP` twin — exact match first, then the uppercased input.
const CONDITION_TABLE: &[(&str, &str)] = &[
    ("NM", "Near Mint"),
    ("LP", "Lightly Played"),
    ("MP", "Moderately Played"),
    ("HP", "Heavily Played"),
    ("DAM", "Damaged"),
    ("MT", "Damaged"),
    ("GP", "Lightly Played"),
    ("EXC", "Near Mint"),
    ("VG", "Moderately Played"),
    ("G", "Heavily Played"),
    ("P", "Damaged"),
    ("Near Mint", "Near Mint"),
    ("Lightly Played", "Lightly Played"),
    ("Moderately Played", "Moderately Played"),
    ("Heavily Played", "Heavily Played"),
    ("Damaged", "Damaged"),
];

fn map_condition_fb(raw: Option<&Value>, fallback: &str) -> String {
    let is_blank = raw.is_none_or(|v| v.is_null() || v.as_str() == Some(""));
    if is_blank {
        return fallback.to_string();
    }
    let s = js_trim(&js_to_string(raw)).to_string();
    let lookup = |k: &str| -> Option<&'static str> {
        CONDITION_TABLE
            .iter()
            .find(|(from, _)| *from == k)
            .map(|(_, to)| *to)
    };
    lookup(&s)
        .or_else(|| lookup(&s.to_uppercase()))
        .unwrap_or(fallback)
        .to_string()
}

#[derive(Clone, Debug)]
pub struct OrderLine {
    pub name: String,
    pub set_code: Value,
    pub number: Value,
    pub scryfall_id: Value,
    pub tcgplayer_product_id: Value,
    pub quantity: f64,
    pub price_cents: Value,
    pub is_foil: bool,
    pub condition: String,
    pub year: Value,
    pub sealed: bool,
    pub junk: bool,
}

#[derive(Clone, Debug)]
pub struct OrderLines {
    pub lines: Vec<OrderLine>,
    pub card_copies: f64,
    pub card_lines: usize,
    /// `out.__extras` — every sealed and every junk line, counted whether the
    /// line was kept (includeExtras) or dropped. The preview/add totals read
    /// it as `Number(lines.__extras || 0)`.
    pub extras: usize,
}

impl OrderLine {
    /// The JS line object (key order of the literal; slice-2 parity uses it).
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("name".into(), Value::String(self.name.clone()));
        m.insert("set_code".into(), self.set_code.clone());
        m.insert("number".into(), self.number.clone());
        m.insert("scryfall_id".into(), self.scryfall_id.clone());
        m.insert(
            "tcgplayer_product_id".into(),
            self.tcgplayer_product_id.clone(),
        );
        m.insert("quantity".into(), js_num_json(self.quantity));
        m.insert("price_cents".into(), self.price_cents.clone());
        m.insert("is_foil".into(), json!(self.is_foil));
        m.insert("condition".into(), Value::String(self.condition.clone()));
        m.insert("year".into(), self.year.clone());
        m.insert("sealed".into(), json!(self.sealed));
        m.insert("junk".into(), json!(self.junk));
        Value::Object(m)
    }
}

/// The `includeExtras` flag of the orderLines twin: sealed/junk
/// (`__extras`) lines are always counted; this decides whether they are
/// kept. Rust call sites pass the variant explicitly (enum over bool);
/// bool call sites (the integration test and the JS-shaped bool entry
/// point) convert via the `From<bool>` bridge below.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IncludeExtras {
    Yes,
    No,
}

impl From<bool> for IncludeExtras {
    /// Bridge kept for the bool-shaped call sites (integration tests and
    /// the JS-shaped `parse_order_payload` parameter); new Rust call sites
    /// pass the variants directly.
    fn from(on: bool) -> Self {
        if on {
            IncludeExtras::Yes
        } else {
            IncludeExtras::No
        }
    }
}

impl IncludeExtras {
    pub(crate) fn on(self) -> bool {
        matches!(self, IncludeExtras::Yes)
    }
}

/// orderLines twin (utils/marketplaceOrders.js): `LINE_KEYS` selection,
/// per-item product flattening, sealed/junk classification, and the
/// `__cardCopies` / `__cardLines` fold the recent picker reads.
///
/// Takes `impl Into<IncludeExtras>` so the bool-shaped integration-test
/// call sites keep compiling while Rust callers pass the variants.
pub fn order_lines(raw: &Value, include_extras: impl Into<IncludeExtras>) -> OrderLines {
    let include_extras = include_extras.into();
    let src = if raw.is_object() || raw.is_array() {
        raw.clone()
    } else {
        Value::Null
    };
    let lines = select_line_items(&src);
    let mut out: Vec<OrderLine> = Vec::new();
    let mut extras: usize = 0;
    for item in &lines {
        let (prod, _ctx) = each_product_lines(item);
        if let Some(line) = classify_line(item, &prod, include_extras, &mut extras) {
            out.push(line);
        }
    }
    let card_copies = out.iter().fold(0.0f64, |n, l| {
        n + if l.sealed || l.junk {
            0.0
        } else if js_falsy(Some(&Value::from(l.quantity))) {
            1.0
        } else {
            l.quantity
        }
    });
    let card_lines = out.iter().filter(|l| !l.sealed && !l.junk).count();
    OrderLines {
        lines: out,
        card_copies,
        card_lines,
        extras,
    }
}

/// The `LINE_KEYS` selection with its two fallbacks (`orderItems`, then the
/// nested seller items), preserving the Node `length`-gate order.
fn select_line_items(src: &Value) -> Vec<Value> {
    for k in LINE_KEYS {
        if let Some(Value::Array(a)) = src.get(k) {
            if !a.is_empty() && a.iter().all(Value::is_object) {
                return a.clone();
            }
        }
    }
    let mut lines = Vec::new();
    if let Some(Value::Array(a)) = src.get("orderItems") {
        a.clone_into(&mut lines);
    }
    if lines.is_empty() {
        lines = manapool_nested_items(src);
    }
    lines
}

/// One line item's fold: the sealed/junk counting (always counted), the
/// `includeExtras` gate (`None` = dropped), and the `OrderLine` fields.
fn classify_line(
    item: &Value,
    prod: &Value,
    include_extras: IncludeExtras,
    extras: &mut usize,
) -> Option<OrderLine> {
    let sealed_line = is_sealed_line(prod, item) || is_manapool_sealed(item.get("product"));
    if sealed_line {
        *extras += 1;
        if !include_extras.on() {
            return None;
        }
    }
    let name = line_name(prod, item);
    let (set, number) = line_set_and_number(prod, item);
    let scryfall = pick(Some(prod), &["scryfallId", "scryfall_id"])
        .filter(|v| !js_falsy(Some(v)))
        .or_else(|| pick(Some(item), &["scryfallId"]).filter(|v| !js_falsy(Some(v))));
    let tcg_id = line_tcg_id(item, prod);
    let set_number = set.is_some() && number.is_some();
    let junk_line = name.is_empty() && scryfall.is_none() && !set_number && tcg_id.is_none();
    if junk_line {
        *extras += 1;
        if !include_extras.on() {
            return None;
        }
    }
    let set_code = match set {
        Some(v) => Value::String(js_trim(&js_to_string(Some(&v))).to_lowercase()),
        None => Value::Null,
    };
    let number_json = match number {
        Some(v) if !(v.is_null() || v.as_str() == Some("")) => {
            Value::String(js_trim(&js_to_string(Some(&v))).to_string())
        }
        _ => Value::Null,
    };
    Some(OrderLine {
        name,
        set_code,
        number: number_json,
        scryfall_id: scryfall.unwrap_or(Value::Null),
        tcgplayer_product_id: tcg_id.unwrap_or(Value::Null),
        quantity: line_quantity(item, prod),
        price_cents: unit_price_cents(item)
            .or_else(|| unit_price_cents(prod))
            .map_or(Value::Null, js_num_json),
        is_foil: is_foilish(item) || is_foilish(prod),
        condition: line_condition(item, prod),
        year: pick(Some(prod), &["year", "printed_year", "printedYear"]).unwrap_or(Value::Null),
        sealed: sealed_line,
        junk: junk_line,
    })
}

fn line_name(prod: &Value, item: &Value) -> String {
    js_trim(
        &pick(Some(prod), &["name", "cardName", "title"])
            .filter(|v| !js_falsy(Some(v)))
            .or_else(|| {
                pick(Some(item), &["name", "productName", "description"])
                    .filter(|v| !js_falsy(Some(v)))
            })
            .map(|v| js_to_string(Some(&v)))
            .unwrap_or_default(),
    )
    .to_string()
}

fn line_set_and_number(prod: &Value, item: &Value) -> (Option<Value>, Option<Value>) {
    let set = pick(
        Some(prod),
        &["set", "setCode", "set_code", "expansion", "expansionName"],
    )
    .filter(|v| !js_falsy(Some(v)))
    .or_else(|| pick(Some(item), &["set", "setCode"]).filter(|v| !js_falsy(Some(v))));
    let number = pick(
        Some(prod),
        &[
            "number",
            "collectorNumber",
            "cardNumber",
            "collector_number",
        ],
    )
    .or_else(|| pick(Some(item), &["number", "collectorNumber"]));
    (set, number)
}

/// First non-null quantity key on the item, else prod.quantity, else 1;
/// floored when finite and positive (the Node `Math.floor` guard).
fn line_quantity(item: &Value, prod: &Value) -> f64 {
    let q = ["quantity", "qty", "count", "quantityFulfilled"]
        .iter()
        .filter_map(|k| item.get(k))
        .find(|v| !v.is_null())
        .cloned()
        .or_else(|| prod.get("quantity").filter(|v| !v.is_null()).cloned())
        .unwrap_or(json!(1));
    let qty = js_number(Some(&q));
    if qty.is_finite() && qty > 0.0 {
        qty.floor()
    } else {
        1.0
    }
}

/// The tcgplayerProductId field: present only when the raw value's string
/// form is all digits (the same gate the junk check and the add path's
/// toLowerCase crash rely on).
fn line_tcg_id(item: &Value, prod: &Value) -> Option<Value> {
    let tcg_raw = [
        "tcgplayerProductId",
        "tcgplayer_product_id",
        "product_id",
        "id",
    ]
    .iter()
    .filter_map(|k| prod.get(k))
    .find(|v| !v.is_null())
    .cloned()
    .or_else(|| {
        ["tcgplayerProductId", "product_id"]
            .iter()
            .filter_map(|k| item.get(k))
            .find(|v| !v.is_null())
            .cloned()
    })?;
    let s = js_to_string(Some(&tcg_raw));
    if re_digits().is_match(&s) {
        Some(Value::String(s))
    } else {
        None
    }
}

fn line_condition(item: &Value, prod: &Value) -> String {
    let raw_c = [
        "condition",
        "conditionCode",
        "grade",
        "conditionText",
        "condition_id",
    ]
    .iter()
    .filter_map(|k| item.get(k))
    .find(|v| !v.is_null())
    .cloned()
    .or_else(|| {
        ["condition", "conditionCode", "condition_id"]
            .iter()
            .filter_map(|k| prod.get(k))
            .find(|v| !v.is_null())
            .cloned()
    });
    map_condition(raw_c.as_ref())
}

pub(super) fn stamp_of(row: &Value) -> String {
    // String(pick(o, [...]) || '')
    pick(
        Some(row),
        &[
            "created_at",
            "createdAt",
            "created",
            "date",
            "placedAt",
            "orderDate",
        ],
    )
    .filter(|v| !js_falsy(Some(v)))
    .map(|v| js_to_string(Some(&v)))
    .unwrap_or_default()
}

pub(super) fn order_number_matches(order: &Value, want: &str) -> bool {
    if want.is_empty() {
        return true;
    }
    let mut cands: Vec<String> = Vec::new();
    for k in [
        "number",
        "orderNumber",
        "order_number",
        "friendly_id",
        "friendlyId",
        "name",
        "id",
        "orderId",
        "order_id",
        "key",
        "reference",
    ] {
        if let Some(v) = order.get(k) {
            if !v.is_null() {
                cands.push(js_to_string(Some(v)));
            }
        }
    }
    let norm_raw = want.strip_prefix('#').unwrap_or(want);
    let norm = js_trim(norm_raw).to_lowercase();
    cands
        .iter()
        .map(|c| c.to_lowercase())
        .any(|c| c == norm || c == format!("#{norm}") || c == format!("order-{norm}"))
}

pub(super) fn body_keys(body: &Value) -> Vec<Value> {
    if !body.is_object() && !body.is_array() {
        return Vec::new();
    }
    // Object.keys order: insertion for parsed JSON (serde_json preserves it
    // with preserve_order; without it, key order only decorates errors).
    let keys: Vec<Value> = match body {
        Value::Object(m) => m.keys().map(|k| Value::String(k.clone())).collect(),
        Value::Array(a) => (0..a.len()).map(|i| Value::String(i.to_string())).collect(),
        _ => return Vec::new(),
    };
    if keys.len() <= 25 {
        keys
    } else {
        let mut out = keys[..25].to_vec();
        out.push(Value::String(format!("(+{} more)", keys.len() - 25)));
        out
    }
}

// ---------------------------------------------------------------------------
// ManaPool client folds
// ---------------------------------------------------------------------------

pub struct Creds {
    pub email: String,
    pub token: String,
}

/// mpGuard twin: auth/rate rejections are AUTH problems; otherwise returns
/// the 2xx verdict (the `what` parameter is unused in Node today).
fn mp_guard(status: u16) -> Result<bool, MpError> {
    if status == 401 || status == 403 {
        return Err(MpError::err(401, MP_UNAUTH_MESSAGE));
    }
    if status == 429 {
        return Err(MpError::err(429, MP_RATE_LIMIT_MESSAGE));
    }
    Ok((200..=299).contains(&status))
}

/// fetchManapoolOrderList twin. NOTE: the live API ignores paging, so the
/// URL carries NO query params and all sorting/slicing lives in the caller.
pub async fn fetch_manapool_order_list(
    http: &dyn MpHttp,
    creds: &Creds,
) -> Result<Vec<Value>, MpError> {
    if creds.email.is_empty() || creds.token.is_empty() {
        return Err(MpError::err(400, MP_CRED_UNSET_MESSAGE));
    }
    let url = format!("{}{}", manapool_base(), MANAPOOL_LIST_PATH);
    let r = http.get(url, mp_headers(creds)).await?;
    if !mp_guard(r.status)? {
        return Err(MpError {
            status: Some(502),
            message: format!(
                "ManaPool did not return an order list (status {}).",
                r.status
            ),
            list_unavailable: true,
            observed_keys: None,
        });
    }
    Ok(order_array(&r.body))
}

/// fetchManapoolOrder twin: a human number resolves through the list first
/// (the detail route is UUID-keyed); the detail GET then rides through any
/// remaining status for the caller to interpret.
pub async fn fetch_manapool_order(
    http: &dyn MpHttp,
    creds: &Creds,
    order_number: &str,
) -> Result<MpResponse, MpError> {
    if creds.email.is_empty() || creds.token.is_empty() {
        return Err(MpError::err(400, MP_CRED_UNSET_MESSAGE));
    }
    let num = js_trim(order_number).to_string();
    if !order_number_shape_ok(&num) {
        return Err(MpError::err(400, "Order number is not valid"));
    }
    let headers = mp_headers(creds);
    let mut id = num.clone();
    if !mp_uuid(&num) {
        let rows = fetch_manapool_order_list(http, creds)
            .await
            .unwrap_or_default();
        if let Some(hit) = rows.iter().find(|o| order_number_matches(o, &num)) {
            if let Some(cand) = pick(Some(hit), &["id", "order_id", "orderId", "uuid"]) {
                id = js_to_string(Some(&cand));
            }
        }
    }
    let url = format!(
        "{}/buyer/orders/{}",
        manapool_base(),
        encode_uri_component(&id)
    );
    let r = http.get(url, headers).await?;
    let is2xx = mp_guard(r.status)?;
    if !is2xx {
        let status = if r.status == 404 || r.status == 400 {
            404
        } else {
            502
        };
        return Err(MpError {
            status: Some(status),
            message: format!("ManaPool has no order {num} for this account. Check the number on ManaPool \u{2192} account \u{2192} Orders."),
            list_unavailable: false,
            observed_keys: Some(body_keys(&r.body)),
        });
    }
    Ok(r)
}

/// manapoolRecentOrderSummaries twin: whole-list fetch, filter rows with a
/// non-null number, sort NEWEST-first by stampOf (localeCompare, stable),
/// slice from the offset, then upgrade each shown row's counts from the
/// UUID-keyed detail (a detail failure keeps the list numbers).
pub async fn manapool_recent_order_summaries(
    http: &dyn MpHttp,
    creds: &Creds,
    limit: usize,
    offset: f64,
) -> Result<(Vec<Value>, Option<i64>), MpError> {
    let rows = fetch_manapool_order_list(http, creds).await?;
    let mut numbered: Vec<Value> = rows
        .into_iter()
        .filter(|r| pick(Some(r), &["order_number", "orderNumber", "number", "id"]).is_some())
        .collect();
    numbered.sort_by(|a, b| root_collator().compare(&stamp_of(b), &stamp_of(a)));
    let total = Some(numbered.len() as i64);
    let start = {
        let n = if js_falsy(Some(&Value::from(offset))) {
            0.0
        } else {
            offset
        };
        (n.floor().max(0.0)) as usize
    };
    let mut out: Vec<Value> = Vec::new();
    for row in numbered.into_iter().skip(start) {
        if out.len() >= limit {
            break;
        }
        let Some(number) = pick(Some(&row), &["order_number", "orderNumber", "number", "id"])
        else {
            continue;
        };
        let mut summary = order_summary_base(&row, &number);
        if let Some(id) = pick(Some(&row), &["id", "order_id", "orderId", "uuid"]) {
            let id_s = js_to_string(Some(&id));
            if mp_uuid(&id_s) {
                hydrate_summary_counts(http, creds, &id_s, &mut summary).await;
            }
        }
        out.push(Value::Object(summary));
    }
    Ok((out, total))
}

/// The summary row built from the LIST entry (lineCount stays 0 until the
/// detail hydration replaces the counts).
fn order_summary_base(row: &Value, number: &Value) -> Map<String, Value> {
    let stamp = stamp_of(row);
    let mut summary = Map::new();
    summary.insert("number".into(), Value::String(js_to_string(Some(number))));
    summary.insert(
        "placedAt".into(),
        if stamp.is_empty() {
            Value::Null
        } else {
            Value::String(stamp)
        },
    );
    summary.insert(
        "status".into(),
        pick(
            Some(row),
            &[
                "status",
                "orderStatus",
                "fulfillmentStatus",
                "fulfillment_status",
            ],
        )
        .filter(|v| !js_falsy(Some(v)))
        .unwrap_or(Value::Null),
    );
    summary.insert("cardCount".into(), js_num_json(sum_item_counts(row)));
    summary.insert("lineCount".into(), json!(0));
    summary.insert(
        "total_cents".into(),
        pick(
            Some(row),
            &["total_cents", "totalCents", "total", "orderTotal"],
        )
        .unwrap_or(Value::Null),
    );
    summary
}

/// Replace the list-carried counts with the detail's nested lines; a failed
/// detail fetch keeps the list's own count (the Node catch arm).
async fn hydrate_summary_counts(
    http: &dyn MpHttp,
    creds: &Creds,
    id: &str,
    summary: &mut Map<String, Value>,
) {
    let Ok(detail) = fetch_manapool_order(http, creds, id).await else {
        return; // keep the list's own count
    };
    if let Some(order) = unwrap_manapool_order(&detail.body) {
        let lines = order_lines(order, IncludeExtras::No);
        summary.insert("cardCount".into(), js_num_json(lines.card_copies));
        summary.insert("lineCount".into(), json!(lines.card_lines));
    }
}
