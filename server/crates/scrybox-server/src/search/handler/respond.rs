//! Emit a cached native search response (200 or 304) from a `SearchEntry`.

use std::sync::Arc;

use axum::{
    body::Body,
    http::{header, response::Builder, HeaderValue, StatusCode},
    response::Response,
};

use crate::collection::{etag_matches, wants_encoding};

use super::super::cache::{CatalogMeta, SearchEntry};

/// Expose list for the q leg (sidecar / local-fallback answers).
const EXPOSE_CATALOG_SOURCE: &str =
    "X-Total-Count, X-Catalog-Complete, X-Catalog-Upstream-Total, X-Catalog-Cache, X-Catalog-Snapshot, X-Source";
/// Expose list for the local answer legs (answerLocally / local Oracle Tags).
const EXPOSE_CATALOG: &str =
    "X-Total-Count, X-Catalog-Complete, X-Catalog-Upstream-Total, X-Catalog-Cache, X-Catalog-Snapshot";

/// Emit a cached native search response, honoring the entry's header
/// contract (plain `X-Source` for the field-filter legs; the full
/// `X-Catalog-*` surface for the q leg).
pub(in crate::search) fn respond_entry(
    entry: &Arc<SearchEntry>,
    inm: Option<&str>,
    ae: Option<&str>,
    dyn_: Option<(&'static str, &'static str)>,
) -> Response {
    let headers = EntryHeaders::new(entry, dyn_);
    if etag_matches(inm, &entry.etag) {
        let b = Response::builder().status(StatusCode::NOT_MODIFIED);
        // INFALLIBLE: every header above is inserted from validated/static values, so the builder chain is in Ok state when body() is called
        return headers
            .append(b)
            .body(Body::empty())
            .expect("response builder in Ok state");
    }

    let use_gzip = wants_encoding(ae, "gzip", entry.raw.len());
    let (body, encoding) = if use_gzip {
        (entry.gz.clone(), Some("gzip"))
    } else {
        (entry.raw.clone(), None)
    };

    let mut b = Response::builder().status(StatusCode::OK).header(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    if let Some(enc) = encoding {
        b = b
            .header(header::CONTENT_ENCODING, HeaderValue::from_static(enc))
            .header(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    // INFALLIBLE: every header above is inserted from validated/static values, so the builder chain is in Ok state when body() is called
    headers
        .append(b)
        .body(Body::from(body))
        .expect("response builder in Ok state")
}

/// The per-entry header tail shared by the 200 and 304 answers (Express
/// keeps `res.set()` headers on 304s), in emission order: `ETag`,
/// `X-Source`, `X-Total-Count`, the catalog set, the expose list.
struct EntryHeaders {
    etag: HeaderValue,
    source: Option<HeaderValue>,
    total: Option<HeaderValue>,
    catalog: Vec<(header::HeaderName, HeaderValue)>,
    expose: Option<&'static str>,
}

impl EntryHeaders {
    fn new(entry: &SearchEntry, dyn_: Option<(&'static str, &'static str)>) -> Self {
        // (X-Catalog-Cache, X-Source) for this request; Node recomputes both
        // per request from the match-list entry's age, so the q leg passes
        // them in rather than replaying baked bytes. Catalog-derived strings
        // bind via .ok(): an unencodable value skips the header instead of
        // panicking the search hot path (errors-maint L2).
        let (cat_status, src) = match dyn_ {
            Some((s, src)) => (s, Some(HeaderValue::from_static(src))),
            None => (
                entry.catalog.as_ref().map_or("cache", |c| c.status),
                HeaderValue::from_str(entry.source).ok(),
            ),
        };
        // INFALLIBLE: the etag comes from body_etag over built bytes — a fixed-width hex digest, always legal header bytes
        let etag = HeaderValue::from_str(&entry.etag).expect("hex etag header value");
        Self {
            etag,
            source: if entry.x_source { src } else { None },
            total: entry.total.map(HeaderValue::from),
            catalog: entry
                .catalog
                .as_ref()
                .map_or_else(Vec::new, |c| catalog_headers(c, cat_status)),
            expose: expose_list(entry),
        }
    }

    fn append(self, mut b: Builder) -> Builder {
        b = b.header(header::ETAG, self.etag);
        if let Some(h) = self.source {
            b = b.header("x-source", h);
        }
        if let Some(t) = self.total {
            b = b.header(header::HeaderName::from_static("x-total-count"), t);
        }
        for (k, v) in self.catalog {
            b = b.header(k, v);
        }
        if let Some(expose) = self.expose {
            b = b.header(
                "access-control-expose-headers",
                HeaderValue::from_static(expose),
            );
        }
        b
    }
}

/// The q-leg header set (route lines 142–165): X-Total-Count when
/// requested, complete/upstream/cache/snapshot.
fn catalog_headers(
    c: &CatalogMeta,
    cat_status: &'static str,
) -> Vec<(header::HeaderName, HeaderValue)> {
    let mut v: Vec<(header::HeaderName, HeaderValue)> = Vec::with_capacity(5);
    if let Some(h) = c
        .total
        .as_deref()
        .and_then(|t| HeaderValue::from_str(t).ok())
    {
        v.push((header::HeaderName::from_static("x-total-count"), h));
    }
    v.push((
        header::HeaderName::from_static("x-catalog-complete"),
        HeaderValue::from_static(if c.complete { "1" } else { "0" }),
    ));
    if let Some(h) = c
        .upstream_total
        .as_deref()
        .and_then(|u| HeaderValue::from_str(u).ok())
    {
        v.push((
            header::HeaderName::from_static("x-catalog-upstream-total"),
            h,
        ));
    }
    v.push((
        header::HeaderName::from_static("x-catalog-cache"),
        HeaderValue::from_static(cat_status),
    ));
    if let Ok(h) = HeaderValue::from_str(&c.snapshot) {
        v.push((header::HeaderName::from_static("x-catalog-snapshot"), h));
    }
    v
}

/// `Access-Control-Expose-Headers` for this entry. The local answer legs:
/// Node's route only appends ', X-Source' when source is
/// 'sidecar'/'local-fallback' — 'local' responses stay without it. The
/// collection field-filter leg sets neither header.
fn expose_list(entry: &SearchEntry) -> Option<&'static str> {
    match (entry.catalog.is_some(), entry.x_source) {
        (true, true) => Some(EXPOSE_CATALOG_SOURCE),
        (true, false) => Some(EXPOSE_CATALOG),
        (false, true) => Some("X-Total-Count, X-Source"),
        (false, false) => None,
    }
}
