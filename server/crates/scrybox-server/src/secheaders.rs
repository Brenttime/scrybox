//! Lane B unit 5a: byte-parity twin of the Node security-header stack from
//! backend/src/server.js — the COEP middleware (server.js:113-117 +
//! src/coep.js), helmet 8 with the exact directives from server.js:119-152,
//! and the cors@2.8.5 origin ladder + preflight from server.js:154-204 plus
//! the "Not allowed by CORS" arm of the error handler (server.js:634-637).
//!
//! Scope: responses the Rust front ANSWERS itself (native handlers, their
//! internal forwards, and this module's own CORS rejections/preflights).
//! Proxied responses pass Node's own headers through untouched — Node ran
//! the identical stack for them. Mounted in lib.rs as a layer over the
//! native-route Router BEFORE the fallback is attached, so the proxy path
//! never sees it.
//!
//! Node-order fidelity: every twin header (COEP, Vary, CSP-RO, COOP, CORP,
//! Origin-Agent-Cluster, Referrer-Policy, HSTS, X-Content-Type-Options,
//! X-DNS-Prefetch-Control, X-Download-Options, X-Frame-Options,
//! X-Permitted-Cross-Domain-Policies, X-XSS-Protection) is (re)emitted in
//! the exact order Node emits them, ahead of content-type/etag, so
//! `curl -D` output matches field-for-field and in order, not just as a set.

use axum::{
    body::Body,
    extract::Request,
    http::response::Parts,
    http::{header, HeaderMap, HeaderName, HeaderValue, Response, StatusCode},
    middleware::Next,
};

use crate::collection::body_etag;
use crate::static_assets::compressible_ct;

/// helmet 8 output for the server.js CSP config, captured verbatim from the
/// Node instance (Content-Security-Policy-Report-Only value). helmet-csp
/// joins directives with ';' (no space) and merges the user directives with
/// its own defaults (base-uri/form-action/frame-ancestors/script-src-attr);
/// upgradeInsecureRequests: null drops that directive entirely.
pub const CSP_REPORT_ONLY: &str = "default-src 'self';script-src 'self' 'wasm-unsafe-eval';connect-src 'self';img-src 'self' data: blob: https://cards.scryfall.io https://c1.scryfall.com https://img.scryfall.com;style-src 'self' 'unsafe-inline' https://fonts.googleapis.com;font-src 'self' data: https://fonts.gstatic.com;object-src 'none';base-uri 'self';form-action 'self';frame-ancestors 'self';script-src-attr 'none'";

/// Marker for replies whose body must NOT earn the compression Vary leg:
/// `piped/streamed` bodies (compression sees len===0 + chunkedish and
/// returns early). Inserted by `static_assets`' portal stream arm.
#[derive(Clone, Copy)]
pub struct NoCompressionVary;

/// Marker for the SPA catch-all's INTERNAL /api proxy leg (unit 5c): the
/// response is Node's own output from :3312 — Node already ran the identical
/// COEP/helmet/cors stack for it — so the guard passes it through COMPLETELY
/// untouched, exactly like the router-level fallback (which sits below the
/// guard layer). Without the marker the wildcard route would re-stamp the
/// twin headers onto Node's already-stamped response.
#[derive(Clone, Copy)]
pub struct NodeProxied;

/// The twin of `selfSignedTls()` in backend/src/utils/tls.js:103-105.
/// With the self-signed HTTPS listener active (and no operator-provided
/// cert / trusted proxy), Node turns HSTS off because a self-signed warning
/// plus HSTS would lock the user out of the HTTP port.
pub fn self_signed_tls() -> bool {
    let https_port = std::env::var("HTTPS_PORT").unwrap_or_default();
    !https_port.is_empty()
        && std::env::var("SSL_CERT_PATH")
            .unwrap_or_default()
            .is_empty()
        && std::env::var("TRUST_PROXY").unwrap_or_default().is_empty()
}

fn has_digit_or_dot_first(s: &str) -> bool {
    s.as_bytes()
        .first()
        .is_some_and(|c| c.is_ascii_digit() || *c == b'.')
}

/// Scan every "Version/" occurrence for the /Version\/[\d.]+.*Safari\// shape.
/// JS `.` does not match \n; header values cannot carry \n (forbidden
/// characters), so plain substring matching is faithful.
fn version_safari(ua: &str) -> bool {
    let mut from = 0;
    while let Some(i) = ua[from..].find("Version/") {
        let after = &ua[from + i + "Version/".len()..];
        if has_digit_or_dot_first(after) && after.contains("Safari/") {
            return true;
        }
        from = from + i + 1;
    }
    false
}

/// Twin of `isWebKitOnly()` in backend/src/coep.js (every iOS browser plus
/// desktop Safari; Blink-based UAs excluded). Hand-rolled twins of the JS
/// regexes `/AppleWebKit\//`, `/iPhone|iPad|iPod/`,
/// `/(Chrome|Chromium|Edg|OPR|Android)\//` and `/Version\/[\d.]+.*Safari\//`.
pub fn is_webkit_only(ua: &str) -> bool {
    if !ua.contains("AppleWebKit/") {
        return false;
    }
    if ua.contains("iPhone") || ua.contains("iPad") || ua.contains("iPod") {
        return true;
    }
    if ["Chrome/", "Chromium/", "Edg/", "OPR/", "Android/"]
        .iter()
        .any(|t| ua.contains(t))
    {
        return false;
    }
    version_safari(ua)
}

/// Twin of `coepFor()` in backend/src/coep.js, reading the env vars Node
/// reads at request time (`SCAN_ISOLATION` / `SCAN_ISOLATION_WEBKIT` === '0').
pub fn coep_for(ua: &str) -> Option<&'static str> {
    coep_for_env(
        ua,
        &std::env::var("SCAN_ISOLATION").unwrap_or_default(),
        &std::env::var("SCAN_ISOLATION_WEBKIT").unwrap_or_default(),
    )
}

pub fn coep_for_env(
    ua: &str,
    scan_isolation: &str,
    scan_isolation_webkit: &str,
) -> Option<&'static str> {
    if scan_isolation == "0" {
        return None;
    }
    if is_webkit_only(ua) {
        if scan_isolation_webkit == "0" {
            return None;
        }
        return Some("require-corp");
    }
    Some("credentialless")
}

/// Twin of the `PRIVATE_ORIGIN` regex (server.js:179, byte-faithful,
/// REVIEW-auth H3):
///
/// ```text
/// ^https?:\/\/(localhost|127\.\d+\.\d+\.\d+|10\.\d+\.\d+\.\d+
///   |172\.(1[6-9]|2\d|3[01])\.\d+\.\d+|192\.168\.\d+\.\d+
///   |\[::1\]|[a-z0-9-]+\.local)(:\d+)?$  with the /i flag.
/// ```
///
/// Verified against the JS engine (node -e, 2026-11-13): `127.<anything>`
/// and bare `10` / `192.168` / `172.16` are NOT matches (the earlier twin
/// ported a different regex — see git blame), `*.local` is single-label
/// `[a-z0-9-]+` only, `[::1]` and upper-case hosts ARE matches, and
/// `http://010.1.2.3` is not.
pub fn is_private_origin(origin: &str) -> bool {
    // /i over the whole pattern: fold once, then match case-sensitively.
    let o = origin.to_ascii_lowercase();
    let Some(rest) = o
        .strip_prefix("http://")
        .or_else(|| o.strip_prefix("https://"))
    else {
        return false;
    };
    if rest == "localhost" || rest == "[::1]" {
        return true;
    }
    // Single optional (:\d+)$ — when a colon is present there MUST be ≥1
    // digit after it (regex (:\d+)? is all-or-nothing, so "localhost:" and
    // "[::1]:abc" fail; a second colon can only appear inside [::1]).
    let host = match rest.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => rest,
    };
    if host == "localhost" || host == "[::1]" {
        return true;
    }
    let octets = |h: &str, n: usize| -> bool {
        let parts: Vec<&str> = h.split('.').collect();
        parts.len() == n
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    };
    // 127\.\d+\.\d+\.\d+ / 10\.\d+\.\d+\.\d+ / 192\.168\.\d+\.\d+
    if octets(host, 4) {
        if host.starts_with("127.") || host.starts_with("10.") || host.starts_with("192.168.") {
            return true;
        }
        // 172\.(1[6-9]|2\d|3[01])\.\d+\.\d+
        if let Some(tail) = host.strip_prefix("172.") {
            let second = tail.split('.').next().unwrap_or("");
            return matches!(
                second.as_bytes(),
                [b'1', b'6'..=b'9'] | [b'2', b'0'..=b'9'] | [b'3', b'0' | b'1']
            );
        }
    }
    // [a-z0-9-]+\.local — single label, non-empty, no underscore.
    if let Some(label) = host.strip_suffix(".local") {
        return !label.is_empty()
            && !label.contains('.')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    }
    false
}

/// Origin of a URL per WHATWG (`scheme://host[:port]`, default port dropped,
/// userinfo stripped), enough for the `PUBLIC_URL` CORS arm (server.js:171-176).
pub fn url_origin(raw: &str) -> Option<String> {
    let (scheme, rest) = raw.split_once("://")?;
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or("");
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p))
            if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && !h.contains(':') =>
        {
            (h, Some(p))
        }
        _ => (authority, None),
    };
    if host.is_empty() {
        return None;
    }
    let mut out = String::from(scheme);
    out.push_str("://");
    out.push_str(host);
    if let Some(p) = port {
        let default = (scheme == "http" && p == "80") || (scheme == "https" && p == "443");
        if !default {
            out.push(':');
            out.push_str(p);
        }
    }
    Some(out)
}

/// Twin of the cors origin callback (server.js:181-199) combined with the
/// explicit-origin list built at server.js:163-173. Env is read per call to
/// keep the twin testable; Node fixes the list at boot, which is equivalent
/// since the container env is immutable. REVIEW-auth H3: verbatim Node
/// semantics — explicit entries are compared RAW (no scheme added) and the
/// reverse-proxy allowance comes from `PUBLIC_BASE_URL`'s URL origin, not
/// `PUBLIC_URL`; the `iOS` `WebView` literal `capacitor://localhost` is allowed.
pub fn origin_allowed(origin: &str) -> bool {
    let explicit: Vec<String> = std::env::var("CORS_ORIGIN")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    let public_base = std::env::var("PUBLIC_BASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty());
    origin_allowed_with(origin, &explicit, public_base.as_deref())
}

/// `public_base_url` mirrors server.js's `new URL(process.env.PUBLIC_BASE_URL)
/// .origin` push: the entry joins the explicit list only when the URL parses
/// (malformed values are ignored, Node's `catch`).
pub fn origin_allowed_with(
    origin: &str,
    explicit: &[String],
    public_base_url: Option<&str>,
) -> bool {
    if is_private_origin(origin) {
        return true;
    }
    // The iOS app's WebView origin (server.js:187).
    if origin == "capacitor://localhost" {
        return true;
    }
    if explicit.iter().any(|o| o == origin) {
        return true;
    }
    match public_base_url.and_then(url_origin) {
        Some(o) => o == origin,
        None => false,
    }
}

fn coep_name() -> HeaderName {
    HeaderName::from_static("cross-origin-embedder-policy")
}

fn default_parts() -> Parts {
    Response::new(Body::empty()).into_parts().0
}

/// helmet 8's default header set for the server.js config, in emission
/// order, split around HSTS (Node emits it between Referrer-Policy and
/// X-Content-Type-Options; it is gated on `!selfSignedTls()`).
fn helmet_pre() -> Vec<(&'static str, &'static str)> {
    vec![
        ("content-security-policy-report-only", CSP_REPORT_ONLY),
        ("cross-origin-opener-policy", "same-origin"),
        ("cross-origin-resource-policy", "same-origin"),
        ("origin-agent-cluster", "?1"),
        ("referrer-policy", "no-referrer"),
    ]
}

fn helmet_post() -> Vec<(&'static str, &'static str)> {
    vec![
        ("x-content-type-options", "nosniff"),
        ("x-dns-prefetch-control", "off"),
        ("x-download-options", "noopen"),
        ("x-frame-options", "SAMEORIGIN"),
        ("x-permitted-cross-domain-policies", "none"),
        ("x-xss-protection", "0"),
    ]
}

/// Emission gate for the HSTS slot (SB011: enum over bool). Node's helmet
/// config emits `Strict-Transport-Security` exactly when `selfSignedTls()`
/// is false.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hsts {
    On,
    Off,
}

/// Whether the reply is the portal handler's PROXIED content arm, whose CSP /
/// CSP-RO / COEP the Node handler removed before answering (SB011: enum over
/// bool; its 301/405/502 arms return before the removes).
#[derive(Clone, Copy, PartialEq, Eq)]
enum PortalContent {
    /// The content arm ran: drop CSP/CSP-RO/COEP from the twin.
    Strip,
    /// Any other reply: emit the full helmet set.
    Keep,
}

/// Per-request knobs for [`compose_headers`], bundled into one value
/// (SB010: parameter struct instead of six positional arguments).
struct TwinOptions<'a> {
    /// Resolved COEP for this User-Agent, or None.
    coep: Option<&'a str>,
    /// Vary tokens in Node's emission order.
    vary: &'a [&'a str],
    hsts: Hsts,
    /// Access-Control-Allow-Origin echo (allowed origins only).
    acao: Option<&'a str>,
    portal_content: PortalContent,
}

/// Portal content arm (server.js removeHeader trio): drop any
/// existing CSP/CSP-RO/COEP — existing-wins must not resurrect them.
fn strip_portal_headers(existing: &mut HeaderMap) {
    for n in [
        HeaderName::from_static("content-security-policy"),
        HeaderName::from_static("content-security-policy-report-only"),
        coep_name(),
    ] {
        existing.remove(&n);
    }
}

/// Existing-wins slot: replay the existing value of `name` if present,
/// otherwise the computed twin value (if any).
fn slot_header(
    out: &mut HeaderMap,
    existing: &mut HeaderMap,
    name: HeaderName,
    computed: Option<HeaderValue>,
) {
    if let Some(prev) = existing.remove(&name) {
        out.append(name, prev);
    } else if let Some(v) = computed {
        out.append(name, v);
    }
}

/// Compose a twin'd response header map. Emission order matches Node
/// exactly: COEP, Vary, helmet (…, HSTS when on), ACAO, then everything the
/// handler/compression added. Fidelity rule: where the handler response
/// already carries one of the twin headers — a Node-forwarded reply, or the
/// health cache replaying the headers captured from Node — the existing
/// value WINS (Node's own stack produced it; its /api/health cache proves
/// the replay overrides the per-request COEP middleware). The twin value is
/// only a fallback for pure-native replies. Vary is always merged: Node's
/// stack leads with User-Agent/Origin and compression appends downstream.
fn compose_headers(mut existing: HeaderMap, opts: &TwinOptions<'_>) -> HeaderMap {
    let mut out = HeaderMap::new();
    if opts.portal_content == PortalContent::Strip {
        strip_portal_headers(&mut existing);
    }
    // The caller merged every existing Vary token into `vary` already; drop
    // the raw header so the tail-append below cannot replay it as a second
    // Vary line (caught live: the health-cache replay emitted vary twice —
    // HeaderMap::index returns only the first value, so an equality assert
    // alone cannot see the duplicate).
    existing.remove(header::VARY);
    slot_header(
        &mut out,
        &mut existing,
        coep_name(),
        opts.coep.and_then(|c| HeaderValue::from_str(c).ok()),
    );
    if !opts.vary.is_empty() {
        // INFALLIBLE: tokens come from constants or existing HeaderValue::to_str() (visible ASCII)
        out.insert(
            header::VARY,
            HeaderValue::from_str(&opts.vary.join(", ")).expect("vary tokens are visible ASCII"),
        );
    }
    for (n, val) in helmet_pre() {
        if opts.portal_content == PortalContent::Strip && n == "content-security-policy-report-only"
        {
            continue;
        }
        // INFALLIBLE: helmet_pre/post are constant, valid header name/value tables
        slot_header(
            &mut out,
            &mut existing,
            HeaderName::from_bytes(n.as_bytes()).expect("static helmet header"),
            Some(HeaderValue::from_str(val).expect("static helmet header")),
        );
    }
    if opts.hsts == Hsts::On {
        slot_header(
            &mut out,
            &mut existing,
            HeaderName::from_static("strict-transport-security"),
            Some(HeaderValue::from_static(
                "max-age=31536000; includeSubDomains",
            )),
        );
    }
    for (n, val) in helmet_post() {
        // INFALLIBLE: helmet_pre/post are constant, valid header name/value tables
        slot_header(
            &mut out,
            &mut existing,
            HeaderName::from_bytes(n.as_bytes()).expect("static helmet header"),
            Some(HeaderValue::from_str(val).expect("static helmet header")),
        );
    }
    if let Some(o) = opts.acao {
        if let Ok(v) = HeaderValue::from_str(o) {
            slot_header(
                &mut out,
                &mut existing,
                header::ACCESS_CONTROL_ALLOW_ORIGIN,
                Some(v),
            );
        }
    }
    for (name, value) in existing {
        if let Some(name) = name {
            out.append(name, value);
        }
    }
    out
}

// express res.json twin helper is inlined at the reject arm above.

/// The layer, mounted over the native-route Router (lib.rs). Mirrors the
/// Node middleware order: COEP+vary → helmet → cors → handler/error-handler.
pub async fn guard(req: Request, next: Next) -> Response<Body> {
    let ua = req
        .headers()
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let preflight = req.method() == axum::http::Method::OPTIONS
        && req.headers().contains_key("access-control-request-method");
    let coep = coep_for(&ua);
    // Node's helmet config turns HSTS OFF exactly when selfSignedTls() is
    // true (a self-signed HTTPS listener would make the HTTP port
    // unreachable behind a pinned HSTS).
    let hsts = if self_signed_tls() {
        Hsts::Off
    } else {
        Hsts::On
    };

    if let Some(o) = &origin {
        if !origin_allowed(o) {
            return cors_reject_response(coep, hsts);
        }
    }
    if preflight {
        return cors_preflight_response(coep, hsts, origin.as_deref());
    }

    // Normal path: run the native handler, then stack the twin ahead of the
    // handler's own headers. Idempotent for Node-forwarded replies: their
    // identical twin headers are dropped and re-emitted in Node's order.
    let path = req.uri().path().to_string();
    let resp = next.run(req).await;
    // Internal /api proxy leg of the SPA catch-all (unit 5c): Node already
    // ran the identical COEP/helmet/cors stack for this body — the
    // router-level fallback passes such replies through untouched, so this
    // leg must too, even though the wildcard route sits under the layer.
    if resp.extensions().get::<NodeProxied>().is_some() {
        return resp;
    }
    // server.js portal handler strips CSP + CSP-RO + COEP for proxied
    // content only (its 301/405/502 arms return before the removes). The
    // portal handler marks the content replies; honour that here.
    let portal_content = if (path == "/scryfall-portal" || path.starts_with("/scryfall-portal/"))
        && resp
            .extensions()
            .get::<crate::static_assets::ProxiedContent>()
            .is_some()
    {
        PortalContent::Strip
    } else {
        PortalContent::Keep
    };
    let coep = if portal_content == PortalContent::Strip {
        None
    } else {
        coep
    };
    let (mut parts, body) = resp.into_parts();
    let vary = twin_vary(&parts);
    let vary_refs: Vec<&str> = vary.iter().map(String::as_str).collect();
    parts.headers = compose_headers(
        std::mem::take(&mut parts.headers),
        &TwinOptions {
            coep,
            vary: &vary_refs,
            hsts,
            acao: origin.as_deref().filter(|o| origin_allowed(o)),
            portal_content,
        },
    );
    Response::from_parts(parts, body)
}

/// The cors reject arm (server.js:196 callback(new Error('Not allowed by
/// CORS'))) surfacing through the error handler's 403 twin. COEP +
/// Vary:User-Agent and the full helmet set are already on the reply
/// (they run before cors); NO vary:Origin — the throw happens before
/// cors adds it (verified against the Node instance).
fn cors_reject_response(coep: Option<&str>, hsts: Hsts) -> Response<Body> {
    let (mut parts, body) = {
        let mut p = default_parts();
        p.status = StatusCode::FORBIDDEN;
        p.headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        let body = "{\"error\":\"Origin not allowed\"}".to_string();
        if let Ok(v) = HeaderValue::from_str(&body_etag(body.as_bytes())) {
            p.headers.insert(header::ETAG, v);
        }
        (p, Body::from(body))
    };
    parts.headers = compose_headers(
        std::mem::take(&mut parts.headers),
        &TwinOptions {
            coep,
            vary: &["User-Agent"],
            hsts,
            acao: None,
            portal_content: PortalContent::Keep,
        },
    );
    Response::from_parts(parts, body)
}

/// The cors preflight arm: 204 with ACAO echo + ACA-Methods (cors@2.8.5
/// defaults: GET,HEAD,PUT,PATCH,POST,DELETE), full stack,
/// Vary: User-Agent, Origin, Access-Control-Request-Headers. A preflight
/// with NO Origin header still gets 204 but no ACAO (cors never calls the
/// origin callback — verified: 204 on the Node instance).
fn cors_preflight_response(coep: Option<&str>, hsts: Hsts, origin: Option<&str>) -> Response<Body> {
    let mut parts = default_parts();
    parts.status = StatusCode::NO_CONTENT;
    parts.headers = compose_headers(
        HeaderMap::new(),
        &TwinOptions {
            coep,
            vary: &["User-Agent", "Origin", "Access-Control-Request-Headers"],
            hsts,
            acao: origin.filter(|o| origin_allowed(o)),
            portal_content: PortalContent::Keep,
        },
    );
    // cors@2.8.5 preflight only answers when the callback allowed the
    // origin; ACA-Methods is the package default method list.
    if origin.is_some_and(origin_allowed) {
        parts.headers.insert(
            HeaderName::from_static("access-control-allow-methods"),
            HeaderValue::from_static("GET,HEAD,PUT,PATCH,POST,DELETE"),
        );
    }
    Response::from_parts(parts, Body::empty())
}

/// The twin `Vary` list for a native reply. Node's order is User-Agent
/// (COEP mw), Origin (cors, unconditional for non-rejected requests), then
/// anything else the response already carried (e.g. Accept-Encoding).
///
/// `compression()` runs downstream of cors on Node and appends its own
/// Vary: Accept-Encoding — but compression@1.8.1's res.end override only
/// does it when the reply actually reaches the compressor: an explicit
/// zero-length body, a 204/304, a non-compressible Content-Type (the
/// compressible package; missing CT counts as compressible) and piped
/// bodies (`NoCompressionVary` marker: no Content-Length is set, Node saw
/// len===0 && chunkedish) all skip it. Live-pinned on :3312: static 405
/// (CL 0) and 304 answer with plain "User-Agent, Origin", portal streamed
/// json likewise, while native 401 JSON keeps the Accept-Encoding leg.
fn twin_vary(parts: &Parts) -> Vec<String> {
    let mut vary: Vec<String> = vec!["User-Agent".to_string(), "Origin".to_string()];
    for existing in parts
        .headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
    {
        for tok in existing.split(',') {
            let tok = tok.trim();
            if !tok.is_empty()
                && !tok.eq_ignore_ascii_case("user-agent")
                && !tok.eq_ignore_ascii_case("origin")
                && !vary.iter().any(|v| v.eq_ignore_ascii_case(tok))
            {
                vary.push(tok.to_string());
            }
        }
    }
    let st_code = parts.status.as_u16();
    let no_vary_ae = parts.extensions.get::<NoCompressionVary>().is_some()
        || st_code == 204
        || st_code == 304
        || parts
            .headers
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v == "0")
        || !compressible_ct(
            parts
                .headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
        );
    if !no_vary_ae
        && !vary
            .iter()
            .any(|v| v.eq_ignore_ascii_case("accept-encoding"))
    {
        vary.push("Accept-Encoding".to_string());
    }
    vary
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webkit_matrix() {
        // UAs cross-checked against backend/src/coep.js under Node.
        let w = |u: &str| is_webkit_only(u);
        assert!(!w(""));
        assert!(!w("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0 Safari/537.36"));
        assert!(w("Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Mobile/15E148 Safari/604.1"));
        assert!(w("Mozilla/5.0 (iPad; CPU OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) CriOS/120.0 Mobile/15E148 Safari/604.1"));
        assert!(!w("Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0 Mobile Safari/537.36"));
        assert!(w("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.4 Safari/605.1.15"));
        // Version/ with no digit must NOT match.
        assert!(!w("Mozilla/5.0 (Macintosh) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/Safari/605.1.15"));
        // Edg/ (Edge) excludes; Edge's UA also carries Chrome/ — either wins.
        assert!(!w("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36 Edg/120.0.0.0"));
        // FxiOS is WebKit but the iOS-device arm catches it via iPhone/iPad;
        // a hypothetical Version/-only WebKit without Blink tokens matches.
        assert!(w("Mozilla/5.0 (iPhone) AppleWebKit/605.1.15 (KHTML, like Gecko) FxiOS/120.0 Mobile/15E148 Safari/605.1.15"));
        // No AppleWebKit token at all (curl).
        assert!(!w("curl/8.5.0"));
    }

    #[test]
    fn coep_env_arms() {
        let ios = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Mobile/15E148 Safari/604.1";
        let desk = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0 Safari/537.36";
        assert_eq!(coep_for_env(desk, "", ""), Some("credentialless"));
        assert_eq!(coep_for_env(ios, "", ""), Some("require-corp"));
        assert_eq!(coep_for_env(ios, "", "0"), None);
        assert_eq!(coep_for_env(desk, "0", "0"), None);
        assert_eq!(coep_for_env(ios, "0", ""), None);
        // Only the exact string '0' disables.
        assert_eq!(coep_for_env(desk, "false", ""), Some("credentialless"));
    }

    // Every pin below was cross-checked against the JS engine running
    // the literal PRIVATE_ORIGIN regex (node -e, 2026-11-13) —
    // REVIEW-auth H3: the previous ladder encoded a DIFFERENT regex.
    #[test]
    fn private_origin_ladder_accepts_private_forms() {
        let ok = |o: &str| is_private_origin(o);
        assert!(ok("http://localhost:3000"));
        assert!(ok("https://localhost"));
        assert!(ok("http://127.0.0.1:5173"));
        assert!(ok("http://scrybox.local:3001"));
        assert!(ok("http://10.1.2.3:80"));
        assert!(ok("http://192.168.4.37:3002"));
        assert!(ok("https://172.16.0.1"));
        assert!(ok("https://172.31.255.255:443"));
        assert!(ok("http://172.20.0.1"));
        // /i: upper-case scheme + host are matches for Node.
        assert!(ok("HTTP://LOCALHOST:8080"));
        assert!(ok("https://SPARKY.LOCAL"));
        // [::1] with and without a digit port.
        assert!(ok("http://[::1]"));
        assert!(ok("http://[::1]:5173"));
        // \d+ has no range bound and no leading-zero restriction.
        assert!(ok("http://127.0.0.01"));
        assert!(ok("http://127.0.0.1234"));
    }

    #[test]
    fn private_origin_ladder_rejects_lookalikes() {
        let ok = |o: &str| is_private_origin(o);
        // H3 look-alike hosts Node REJECTS (pre-fix Rust allowed all four).
        assert!(!ok("http://10.attacker.com"));
        assert!(!ok("http://127.evil.example"));
        assert!(!ok("https://a.b.local")); // [a-z0-9-]+ is single-label
        assert!(!ok("http://a_b.local")); // underscore not in the class
                                          // Bare / truncated private prefixes are NOT matches either.
        assert!(!ok("http://192.168"));
        assert!(!ok("https://172.16"));
        assert!(!ok("http://10"));
        assert!(!ok("http://010.1.2.3")); // alternation needs a literal "10."
        assert!(!ok("http://172.1.2.3"));
        assert!(!ok("http://192.167.1.1"));
        assert!(!ok("https://172.15.0.1"));
        assert!(!ok("https://172.32.0.1"));
        assert!(!ok("https://172.160.1.1"));
        assert!(!ok("https://172.16.")); // the \d+ arms need digits
    }

    #[test]
    fn private_origin_ladder_rejects_malformed_and_foreign() {
        let ok = |o: &str| is_private_origin(o);
        assert!(!ok("https://evil.example.com"));
        assert!(!ok("http://localhost.evil.com"));
        assert!(!ok("ftp://localhost"));
        assert!(!ok("http://localhost:abc"));
        assert!(!ok("http://localhost:")); // (:\d+)? is all-or-nothing
        assert!(!ok("http://[::1]:abc"));
        assert!(!ok("localhost:3000"));
        assert!(!ok("http://.local")); // [a-z0-9-]+ needs >=1 char
        assert!(!ok("http://.localhost")); // no .localhost arm in Node's regex
        assert!(!ok("http://box.localhost"));
        assert!(!ok("http://127.")); // 127\.\d+\.\d+\.\d+ needs 4 octets
        assert!(!ok("http://192.168."));
        assert!(!ok("http://192.168.4.37:3002:4000")); // only one port group
    }

    #[test]
    fn explicit_capacitor_and_public_base_url_origins() {
        let explicit = vec![
            "https://scry.example.com".to_string(),
            "https://other.example.com".to_string(),
        ];
        assert!(origin_allowed_with(
            "https://scry.example.com",
            &explicit,
            None
        ));
        assert!(!origin_allowed_with(
            "https://nope.example.com",
            &explicit,
            None
        ));
        // H3: Node compares the RAW CORS_ORIGIN entries — a bare host is
        // NOT implicitly https (pre-fix Rust silently rewrote it).
        let bare = vec!["scry.example.com".to_string()];
        assert!(!origin_allowed_with(
            "https://scry.example.com",
            &bare,
            None
        ));
        assert!(origin_allowed_with("scry.example.com", &bare, None));
        // H3: the iOS WebView origin is allowed by Node's literal arm.
        assert!(origin_allowed_with("capacitor://localhost", &[], None));
        assert!(!origin_allowed_with("capacitor://evil", &[], None));
        // PUBLIC_BASE_URL joins the list only via URL().origin (port/path
        // stripped; malformed values ignored — Node's try/catch).
        assert!(!origin_allowed_with(
            "https://proxy.example.com",
            &[],
            Some("https://proxy.example.com:8443/base/decks?x=1")
        ));
        assert!(origin_allowed_with(
            "https://proxy.example.com:8443",
            &[],
            Some("https://proxy.example.com:8443/base/decks?x=1")
        ));
        assert!(!origin_allowed_with(
            "https://proxy.example.com:8443",
            &[],
            Some("not a url")
        ));
        // url_origin only ever yields scheme://host[:port] — no path.
        assert_eq!(
            url_origin("https://app.example.com:8443/index.html#/decks"),
            Some("https://app.example.com:8443".into())
        );
        assert_eq!(
            url_origin("https://app.example.com:443"),
            Some("https://app.example.com".into())
        );
        assert_eq!(
            url_origin("http://app.example.com:80/x"),
            Some("http://app.example.com".into())
        );
        assert_eq!(
            url_origin("https://user:pass@auth.example.com"),
            Some("https://auth.example.com".into())
        );
        assert_eq!(url_origin("not-a-url"), None);
        assert_eq!(url_origin("ftp://x.com"), None);
    }

    #[test]
    fn helmet_string_exact() {
        // Byte-exact vs the Node instance (curl -D /api/health, captured
        // 2026-11-11): ';' join, no spaces between directives, helmet
        // defaults merged after the user directives.
        assert!(
            CSP_REPORT_ONLY.starts_with("default-src 'self';script-src 'self' 'wasm-unsafe-eval';")
        );
        assert!(CSP_REPORT_ONLY.ends_with(";frame-ancestors 'self';script-src-attr 'none'"));
        assert!(!CSP_REPORT_ONLY.contains("upgrade-insecure-requests"));
        assert!(!CSP_REPORT_ONLY.contains("; "));
    }

    /// The router shared by the three legs of the guard response-order pin:
    /// one native handler under the security `guard` layer.
    fn decorated_app() -> axum::Router {
        use axum::routing::get;
        use axum::Router;
        Router::new()
            .route(
                "/api/thing",
                get(|| async { (StatusCode::OK, "{\"a\":1}") }),
            )
            .layer(axum::middleware::from_fn(guard))
    }

    #[tokio::test]
    async fn guard_native_leg_inserts_twin_headers_in_node_order() {
        use tower::ServiceExt;
        let res = decorated_app()
            .oneshot(
                Request::builder()
                    .uri("/api/thing")
                    .header("user-agent", "curl/8.5.0")
                    .header("origin", "https://192.168.4.37:3002")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let names: Vec<String> = res
            .headers()
            .keys()
            .map(|k| k.as_str().to_string())
            .collect();
        // Twin headers strictly ahead of the handler's content-type, in
        // Node's order.
        let pos = |n: &str| names.iter().position(|k| k == n).unwrap();
        assert_eq!(pos("cross-origin-embedder-policy"), 0);
        assert_eq!(pos("vary"), 1);
        assert_eq!(pos("content-security-policy-report-only"), 2);
        assert!(pos("x-xss-protection") < pos("content-type"));
        assert_eq!(res.headers()["vary"], "User-Agent, Origin, Accept-Encoding");
        assert_eq!(
            res.headers()["access-control-allow-origin"],
            "https://192.168.4.37:3002"
        );
        assert_eq!(res.headers()["x-xss-protection"], "0");
        assert_eq!(res.headers()["x-permitted-cross-domain-policies"], "none");
        assert_eq!(
            res.headers()["strict-transport-security"],
            "max-age=31536000; includeSubDomains"
        );
    }

    #[tokio::test]
    async fn guard_rejected_origin_leg_is_403_twin_without_vary_origin() {
        use tower::ServiceExt;
        let res = decorated_app()
            .oneshot(
                Request::builder()
                    .uri("/api/thing")
                    .header("user-agent", "curl/8.5.0")
                    .header("origin", "https://evil.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert_eq!(res.headers()["vary"], "User-Agent");
        assert!(res.headers().get("access-control-allow-origin").is_none());
        assert_eq!(
            res.headers()["content-security-policy-report-only"],
            CSP_REPORT_ONLY
        );
    }

    #[tokio::test]
    async fn guard_preflight_leg_is_204_with_methods_and_vary_triple() {
        use tower::ServiceExt;
        let res = decorated_app()
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::OPTIONS)
                    .uri("/api/thing")
                    .header("user-agent", "curl/8.5.0")
                    .header("origin", "http://localhost:5173")
                    .header("access-control-request-method", "POST")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            res.headers()["vary"],
            "User-Agent, Origin, Access-Control-Request-Headers"
        );
        assert_eq!(
            res.headers()["access-control-allow-origin"],
            "http://localhost:5173"
        );
        assert_eq!(
            res.headers()["access-control-allow-methods"],
            "GET,HEAD,PUT,PATCH,POST,DELETE"
        );
    }

    #[tokio::test]
    async fn guard_dedups_forwarded_node_headers_and_preserves_vary() {
        use axum::routing::get;
        use axum::Router;
        use tower::ServiceExt;

        // Simulate a Node-forwarded reply: twin headers already present
        // (including vary with Accept-Encoding) plus content-type/etag.
        let app = Router::new()
            .route(
                "/api/fwd",
                get(|| async {
                    (
                        StatusCode::OK,
                        [
                            ("cross-origin-embedder-policy", "credentialless"),
                            ("vary", "User-Agent, Origin, Accept-Encoding"),
                            ("content-security-policy-report-only", CSP_REPORT_ONLY),
                            ("x-xss-protection", "0"),
                            ("content-type", "application/json; charset=utf-8"),
                            ("etag", "W/\"7-abcdef\""),
                        ],
                    )
                }),
            )
            .layer(axum::middleware::from_fn(guard));
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/fwd")
                    .header("user-agent", "curl/8.5.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let coep_count = res
            .headers()
            .get_all("cross-origin-embedder-policy")
            .iter()
            .count();
        assert_eq!(coep_count, 1, "forwarded twin headers must not double");
        let vary_count = res.headers().get_all(header::VARY).iter().count();
        assert_eq!(
            vary_count, 1,
            "vary must merge into ONE line, not replay the forwarded one"
        );
        assert_eq!(res.headers()["vary"], "User-Agent, Origin, Accept-Encoding");
        let names: Vec<String> = res
            .headers()
            .keys()
            .map(|k| k.as_str().to_string())
            .collect();
        let pos = |n: &str| names.iter().position(|k| k == n).unwrap();
        assert!(pos("content-security-policy-report-only") < pos("content-type"));
        assert!(pos("x-xss-protection") < pos("content-type"));
    }
}
