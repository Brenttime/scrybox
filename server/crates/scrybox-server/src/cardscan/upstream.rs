//! Upstream (sidecar / in-process engine) call lane: the axios-instance twin
//! (timeout, 40MB caps, validateStatus-always), the `Up` outcome enum, the
//! 503/502 `upstreamError` mapping and the `compression()` middleware twin.

use std::sync::OnceLock;
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use http_body_util::BodyExt;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use serde_json::Value;

use super::respond::res_json;

/// `const BASE = (process.env.CARDSCAN_URL || 'http://cardscan:8321')
/// .replace(/\/+$/, '')` — module-load snapshot, same here.
fn base_url() -> &'static str {
    static BASE: OnceLock<String> = OnceLock::new();
    BASE.get_or_init(|| {
        let raw = std::env::var("CARDSCAN_URL")
            .ok()
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| "http://cardscan:8321".to_string());
        // Node: .replace(/\/+$/, '') — strip AT MOST one trailing slash.
        if let Some(s) = raw.strip_suffix('/') {
            s.to_string()
        } else {
            raw
        }
    })
    .as_str()
}

pub(super) const TIMEOUT: Duration = Duration::from_secs(20); // axios instance timeout

/// axios instance `maxContentLength`/`maxBodyLength` (40 mb) — the ceiling
/// `finish()` enforces on every sidecar reply.
const MAX_UPSTREAM_BODY: usize = 40 * 1024 * 1024;
/// `compression()`'s default `threshold`: bodies below this stay identity.
const COMPRESS_MIN_BYTES: usize = 1024;
/// Node's `req.body.length < 100` arm on the raw image legs.
pub(super) const MIN_IMAGE_BYTES: usize = 100;
/// `http.get('/api/health', { timeout: 2500 })` — health.js probe timeout.
pub(super) const SIDECAR_HEALTH_PROBE_TIMEOUT: Duration = Duration::from_millis(2500);

type JsonClient = Client<HttpConnector, String>;
type BytesClient = Client<HttpConnector, http_body_util::Full<axum::body::Bytes>>;

fn json_client() -> &'static JsonClient {
    static C: OnceLock<JsonClient> = OnceLock::new();
    C.get_or_init(|| Client::builder(hyper_util::rt::TokioExecutor::new()).build_http::<String>())
}

fn bytes_client() -> &'static BytesClient {
    static C: OnceLock<BytesClient> = OnceLock::new();
    C.get_or_init(|| {
        Client::builder(hyper_util::rt::TokioExecutor::new())
            .build_http::<http_body_util::Full<axum::body::Bytes>>()
    })
}

// ---------------------------------------------------------------------------
// axios twins
// ---------------------------------------------------------------------------

/// One upstream leg's request bundle: everything `call_inproc` needs as a
/// single unit (keeps the call core under the parameter budget).
pub(super) struct InprocCall<'a> {
    method: &'static str,
    path: &'a str,
    body: Vec<u8>,
    content_type: &'a str,
    extra: &'a [(&'static str, String)],
    timeout: Duration,
}

/// Outcome of an upstream call. `Down` = the `ECONNREFUSED`/`ENOTFOUND`/`EAI_AGAIN`
/// family (503 arm); `Failed` = every other axios rejection (502 arm);
/// `Resp` = a completed exchange, status carried through (`validateStatus`
/// always-true). JSON bodies are parsed the way axios auto-parses
/// application/json; a parse failure is an axios `SyntaxError` → `Failed`.
pub(super) enum Up {
    Resp { status: u16, json: Option<Value> },
    Down,
    Failed,
}

/// Node maps axios codes `ECONNREFUSED`/`ENOTFOUND`/`EAI_AGAIN` to the 503 'not
/// running' arm. hyper surfaces the same conditions as a connect error
/// whose IO source says 'Connection refused' or a DNS name-lookup failure.
/// Connect-error source strings hyper surfaces for the axios 'not running'
/// family (`ECONNREFUSED`/`ENOTFOUND`/`EAI_AGAIN` and their DNS phrasings).
const DOWN_ERROR_TEXTS: [&str; 8] = [
    "connection refused",
    "failed to lookup",
    "name or service not known",
    "temporary failure in name resolution",
    "no such host",
    "econnrefused",
    "enotfound",
    "eai_again",
];

fn is_down_error_text(t: &str) -> bool {
    let l = t.to_ascii_lowercase();
    DOWN_ERROR_TEXTS.iter().any(|p| l.contains(p))
}

/// TOTORO mono scan2: without an explicit `CARDSCAN_URL` the sidecar's five
/// endpoints are served in-process (`scan_engine::handle`) on the blocking
/// pool; an engine that cannot load (no `SCRYBOX_CARDSCAN_DATA` / model) maps
/// to the same 503 'not running' arm a missing sidecar produced.
pub(super) async fn call_inproc(call: InprocCall<'_>) -> Up {
    let InprocCall {
        method,
        path,
        body,
        content_type,
        extra,
        timeout,
    } = call;
    let mut headers: Vec<(String, String)> =
        vec![("content-type".into(), content_type.to_string())];
    headers.extend(extra.iter().map(|(k, v)| (k.to_string(), v.clone())));
    let path = path.to_string();
    let outcome = run_cancellable(timeout, move |cancel| {
        crate::scan_engine::handle_cancellable(method, &path, &headers, &body, &cancel)
    })
    .await;
    match outcome {
        Some(Some((status, json))) => Up::Resp {
            status,
            json: Some(json),
        },
        Some(None) => Up::Down,
        None => Up::Failed,
    }
}

/// Run `job` on the blocking pool with a [`CancelFlag`] that is raised when
/// this future is dropped (client disconnect: hyper drops the handler
/// future) or `timeout` expires (#178). `None` = timed out or the job
/// panicked. A job that finishes in time is never told to cancel.
///
/// [`CancelFlag`]: crate::scan_engine::cancel::CancelFlag
pub(super) async fn run_cancellable<T, F>(timeout: Duration, job: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce(crate::scan_engine::cancel::CancelFlag) -> T + Send + 'static,
{
    let cancel = crate::scan_engine::cancel::CancelFlag::new();
    let guard = cancel.on_drop();
    let task = tokio::task::spawn_blocking(move || job(cancel));
    match tokio::time::timeout(timeout, task).await {
        Ok(Ok(v)) => {
            guard.disarm();
            Some(v)
        }
        // Timeout or join error: `guard` drops here and cancels the job.
        _ => None,
    }
}

pub(super) async fn call_json(
    path: &str,
    body: String,
    content_type: &str,
    extra: &[(&'static str, String)],
    timeout: Duration,
) -> Up {
    if !crate::scan_engine::http_mode() {
        return call_inproc(InprocCall {
            method: "POST",
            path,
            body: body.into_bytes(),
            content_type,
            extra,
            timeout,
        })
        .await;
    }
    let mut builder = hyper::Request::post(format!("{}{}", base_url(), path))
        .header(header::CONTENT_TYPE, content_type);
    for (k, v) in extra {
        if let Ok(hv) = HeaderValue::from_str(v) {
            builder = builder.header(*k, hv);
        }
    }
    let Ok(req) = builder.body(body) else {
        return Up::Failed;
    };
    exchange(timeout, json_client().request(req)).await
}

pub(super) async fn call_bytes(
    path: &str,
    body: Vec<u8>,
    content_type: &str,
    extra: &[(&'static str, String)],
) -> Up {
    if !crate::scan_engine::http_mode() {
        return call_inproc(InprocCall {
            method: "POST",
            path,
            body,
            content_type,
            extra,
            timeout: TIMEOUT,
        })
        .await;
    }
    let mut builder = hyper::Request::post(format!("{}{}", base_url(), path))
        .header(header::CONTENT_TYPE, content_type);
    for (k, v) in extra {
        if let Ok(hv) = HeaderValue::from_str(v) {
            builder = builder.header(*k, hv);
        }
    }
    let Ok(req) = builder.body(http_body_util::Full::from(axum::body::Bytes::from(body))) else {
        return Up::Failed;
    };
    exchange(TIMEOUT, bytes_client().request(req)).await
}

pub(super) async fn call_get(path: &str, timeout: Duration) -> Up {
    if !crate::scan_engine::http_mode() {
        return call_inproc(InprocCall {
            method: "GET",
            path,
            body: vec![],
            content_type: "",
            extra: &[],
            timeout,
        })
        .await;
    }
    let Ok(req) = hyper::Request::get(format!("{}{}", base_url(), path)).body(String::new()) else {
        return Up::Failed;
    };
    exchange(timeout, json_client().request(req)).await
}

/// One deadline over the whole exchange: headers AND body (#218). axios's
/// `timeout` covers the full response, so a sidecar that sends headers and
/// then stalls mid-body must still fail at `timeout` (→ 502 arm).
async fn exchange<F>(timeout: Duration, request: F) -> Up
where
    F: std::future::Future<
        Output = Result<hyper::Response<hyper::body::Incoming>, hyper_util::client::legacy::Error>,
    >,
{
    let call = async {
        match request.await {
            Ok(res) => finish(res).await,
            Err(e) => map_err(&e),
        }
    };
    // Deadline hit (axios 'timeout of <n>ms exceeded') → the 502 arm.
    tokio::time::timeout(timeout, call)
        .await
        .unwrap_or(Up::Failed)
}

async fn finish<B>(res: hyper::Response<B>) -> Up
where
    B: hyper::body::Body,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let status = res.status().as_u16();
    // `Limited` errors as soon as the running total passes the cap, so an
    // oversize body is rejected while streaming, not after buffering it all
    // (axios maxContentLength, #218).
    let limited = http_body_util::Limited::new(res.into_body(), MAX_UPSTREAM_BODY);
    let Ok(raw) = BodyExt::collect(limited).await else {
        return Up::Failed;
    };
    let raw = raw.to_bytes();
    // axios tryParse() attempts JSON.parse on ANY stringy body (content-type
    // is not consulted); a parse throw surfaces as an axios error → 502 arm.
    match serde_json::from_slice::<Value>(&raw) {
        Ok(v) => Up::Resp {
            status,
            json: Some(v),
        },
        Err(_) => Up::Failed,
    }
}

fn map_err(e: &hyper_util::client::legacy::Error) -> Up {
    // Walk the source chain: legacy::Error displays as 'client error' and
    // nests the connect::Error -> hyper_util::Error -> io::Error.
    let mut chain = format!("{e}");
    let mut src = std::error::Error::source(e);
    while let Some(s0) = src {
        chain.push_str(": ");
        chain.push_str(&s0.to_string());
        src = s0.source();
    }
    if is_down_error_text(&chain) {
        Up::Down
    } else {
        Up::Failed
    }
}

/// `upstreamError(res, e)` twin.
pub(super) fn upstream_error(up: &Up) -> Response {
    match up {
        Up::Down => res_json(
            StatusCode::SERVICE_UNAVAILABLE,
            &serde_json::json!({"ok":false,"unavailable":true,"error":"Scanner service is not running"}),
        ),
        _ => res_json(
            StatusCode::BAD_GATEWAY,
            &serde_json::json!({"ok":false,"unavailable":false,"error":"Scanner service error"}),
        ),
    }
}

/// `res.status(r.status).json(r.data)` — res.json re-stringifies the value
/// axios parsed (see `res_json`); an unparsed body never reaches here
/// (`finish()` maps a `JSON.parse` throw to Failed → the 502 arm).
pub(super) fn passthrough_json(up: &Up) -> Response {
    match up {
        Up::Resp {
            status,
            json: Some(v),
            ..
        } => res_json(StatusCode::from_u16(*status).unwrap_or(StatusCode::OK), v),
        up => upstream_error(up),
    }
}

// ---------------------------------------------------------------------------
// compression() twin
// ---------------------------------------------------------------------------

/// app-level `compression()` (threshold 1kb, filter compressible('json')) as
/// a route-scoped layer. Node's compression runs OUTSIDE the route: it only
/// touches replies that reach it with a compressible Content-Type and an
/// uncompressed body ≥ threshold; on gzip it adds Content-Encoding +
/// Vary: Accept-Encoding and DELETES Content-Length (node http then chunks —
/// same strip-CL-via-data-stream trick as spa.rs, live-pinned on :3312).
/// `ETag` stays over the plain entity bytes (express set it before the
/// compressor ran) — verified against the gzipped cards reply on :3312.
pub(crate) async fn compress(req: Request, next: axum::middleware::Next) -> Response {
    let ae = req
        .headers()
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let resp = next.run(req).await;
    let (mut parts, body) = resp.into_parts();
    if parts.headers.contains_key(header::CONTENT_ENCODING) {
        return Response::from_parts(parts, body); // already encoded upstream
    }
    let compressible = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("application/json"));
    if !compressible
        || !ae
            .as_deref()
            .is_some_and(|a| a.to_ascii_lowercase().contains("gzip"))
    {
        return Response::from_parts(parts, body);
    }
    let Ok(raw) = BodyExt::collect(body).await else {
        return Response::from_parts(parts, Body::empty());
    };
    let raw = raw.to_bytes();
    if raw.len() < COMPRESS_MIN_BYTES {
        return Response::from_parts(parts, Body::from(raw)); // below threshold, identity
    }
    let gz = crate::collection::gzip_bytes(&raw);
    parts
        .headers
        .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    parts
        .headers
        .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    parts.headers.remove(header::CONTENT_LENGTH);
    let b = Body::from(gz);
    Response::from_parts(parts, Body::from_stream(b.into_data_stream()))
}

#[cfg(test)]
mod cancel_tests {
    //! #178: an abandoned in-process scan must stop its blocking OCR job and
    //! release the engine's scan lock; a scan that is not abandoned must run
    //! to completion untouched.
    use super::run_cancellable;
    use crate::scan_engine::cancel::{lock_until, CancelFlag, LockWait};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Debug, PartialEq, Eq)]
    enum Outcome {
        Completed(usize),
        Cancelled(usize),
    }

    /// Stand-in for `scan_engine::handle_cancellable`: holds the scan lock
    /// and runs `calls` OCR calls through the same `cancel.check()?` wrapper
    /// the engine's recognizers use.
    struct FakeScan {
        lock: Arc<Mutex<()>>,
        started: Arc<AtomicBool>,
        ocr_calls: Arc<AtomicUsize>,
        tx: mpsc::Sender<Outcome>,
        calls: usize,
    }

    impl FakeScan {
        /// One fake OCR call through the engine's `checkpoint()?` shape.
        fn ocr_call(&self, cancel: &CancelFlag) -> Result<(), String> {
            cancel.checkpoint()?;
            std::thread::sleep(Duration::from_millis(20));
            self.ocr_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        /// Hold the scan lock for up to `calls` OCR calls.
        fn work(&self, cancel: &CancelFlag) -> Outcome {
            let Ok(_guard) = lock_until(&self.lock, Duration::from_secs(3), cancel) else {
                return Outcome::Cancelled(0);
            };
            self.started.store(true, Ordering::SeqCst);
            let finished = (0..self.calls).all(|_| self.ocr_call(cancel).is_ok());
            let n = self.ocr_calls.load(Ordering::SeqCst);
            if finished {
                Outcome::Completed(n)
            } else {
                Outcome::Cancelled(n)
            }
        }

        /// The outcome is sent only after `work` dropped the lock guard, so
        /// a receiver may assert an immediate `try_lock`.
        fn run(self, cancel: &CancelFlag) -> &'static str {
            let outcome = self.work(cancel);
            let label = if matches!(outcome, Outcome::Completed(_)) {
                "done"
            } else {
                "cancelled"
            };
            self.tx.send(outcome).ok();
            label
        }
    }

    struct Rig {
        lock: Arc<Mutex<()>>,
        started: Arc<AtomicBool>,
        ocr_calls: Arc<AtomicUsize>,
        rx: mpsc::Receiver<Outcome>,
        tx: mpsc::Sender<Outcome>,
    }

    impl Rig {
        fn new() -> Self {
            let (tx, rx) = mpsc::channel();
            Rig {
                lock: Arc::new(Mutex::new(())),
                started: Arc::new(AtomicBool::new(false)),
                ocr_calls: Arc::new(AtomicUsize::new(0)),
                rx,
                tx,
            }
        }

        fn scan(&self, calls: usize) -> FakeScan {
            FakeScan {
                lock: Arc::clone(&self.lock),
                started: Arc::clone(&self.started),
                ocr_calls: Arc::clone(&self.ocr_calls),
                tx: self.tx.clone(),
                calls,
            }
        }

        /// Wait until the job holds the lock and finished `n` OCR calls
        /// (a work handshake, not a sleep).
        async fn wait_ocr_calls(&self, n: usize) {
            let t0 = Instant::now();
            while !self.started.load(Ordering::SeqCst) || self.ocr_calls.load(Ordering::SeqCst) < n
            {
                assert!(
                    t0.elapsed() < Duration::from_secs(5),
                    "job never reached OCR call {n}"
                );
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }

        /// The outcome is sent after the guard drops, so the lock must be
        /// free right now: a leaked guard would turn the next frame into the
        /// 429 "scanner busy" answer.
        fn assert_lock_free(&self) {
            assert!(self.lock.try_lock().is_ok(), "scan lock leaked");
        }
    }

    const LONG: usize = 500; // 500 x 20 ms = 10 s of "OCR" if never cancelled

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn finished_job_is_not_cancelled_and_returns_its_value() {
        let rig = Rig::new();
        let scan = rig.scan(5);
        let out = run_cancellable(Duration::from_secs(10), move |c| scan.run(&c)).await;
        assert_eq!(out, Some("done"));
        assert_eq!(
            rig.rx.recv_timeout(Duration::from_secs(1)),
            Ok(Outcome::Completed(5))
        );
        rig.assert_lock_free();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropped_request_future_cancels_running_ocr_and_frees_lock() {
        let rig = Rig::new();
        let scan = rig.scan(LONG);
        let fut = tokio::spawn(run_cancellable(Duration::from_secs(60), move |c| {
            scan.run(&c)
        }));
        rig.wait_ocr_calls(1).await;
        let t0 = Instant::now();
        fut.abort(); // what hyper does to the handler future on disconnect
        let got = rig.rx.recv_timeout(Duration::from_secs(3));
        assert!(
            matches!(got, Ok(Outcome::Cancelled(n)) if n < LONG),
            "{got:?}"
        );
        assert!(t0.elapsed() < Duration::from_secs(2));
        rig.assert_lock_free();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn timeout_cancels_running_ocr() {
        let rig = Rig::new();
        let scan = rig.scan(LONG);
        // Whether the timeout fires while the job is queued (Cancelled(0))
        // or mid-OCR, it must cancel well before the 10 s of fake OCR end;
        // no assumption about when the blocking worker starts.
        let t0 = Instant::now();
        let out = run_cancellable(Duration::from_millis(200), move |c| scan.run(&c)).await;
        assert_eq!(out, None, "timed out");
        let got = rig.rx.recv_timeout(Duration::from_secs(5));
        assert!(
            matches!(got, Ok(Outcome::Cancelled(n)) if n < LONG),
            "{got:?}"
        );
        assert!(t0.elapsed() < Duration::from_secs(5));
        rig.assert_lock_free();
    }

    #[test]
    fn queued_request_skips_when_cancelled_instead_of_waiting() {
        let lock = Mutex::new(());
        let _held = lock.lock().unwrap();
        let c = CancelFlag::new();
        c.cancel();
        let t0 = Instant::now();
        assert_eq!(
            lock_until(&lock, Duration::from_secs(3), &c).err(),
            Some(LockWait::Cancelled)
        );
        assert!(t0.elapsed() < Duration::from_millis(500));
    }

    /// Which HTTP/1 server shape serves the test route.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Listener {
        /// `axum::serve` (main.rs).
        Axum,
        /// hyper `http1::Builder::serve_connection` (tls.rs).
        Hyper,
    }

    /// Serve one route whose handler runs a `FakeScan` through
    /// `run_cancellable`, the way `/api/cardscan/frame` reaches the engine.
    async fn serve(rig: &Rig, calls: usize, listener: Listener) -> std::net::SocketAddr {
        let scan = Arc::new(Mutex::new(Some(rig.scan(calls))));
        let app = axum::Router::new().route(
            "/scan",
            axum::routing::post(move || {
                let scan = Arc::clone(&scan);
                async move {
                    let Some(job) = scan.lock().ok().and_then(|mut s| s.take()) else {
                        return "gone";
                    };
                    run_cancellable(Duration::from_secs(60), move |c| job.run(&c))
                        .await
                        .unwrap_or("failed")
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        if listener == Listener::Hyper {
            // The TLS listener's shape (tls.rs): hyper http1 per connection.
            tokio::spawn(async move {
                let (io, _) = l.accept().await.unwrap();
                let svc = hyper_util::service::TowerToHyperService::new(app);
                // The client closing mid-request ends the connection with an
                // error here; that is the case under test.
                let served = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(io), svc)
                    .await;
                drop(served);
            });
        } else {
            tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        }
        addr
    }

    const REQ: &[u8] = b"POST /scan HTTP/1.1\r\nhost: x\r\ncontent-length: 0\r\n\r\n";

    async fn disconnect_mid_ocr(listener: Listener) {
        let rig = Rig::new();
        let addr = serve(&rig, LONG, listener).await;
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(REQ).await.unwrap();
        rig.wait_ocr_calls(2).await; // mid-OCR: two calls done, more queued
        let t0 = Instant::now();
        drop(s); // the phone moved on / the tab closed
        let got = rig.rx.recv_timeout(Duration::from_secs(5));
        assert!(
            matches!(got, Ok(Outcome::Cancelled(n)) if n > 0 && n < LONG),
            "{got:?}"
        );
        assert!(
            t0.elapsed() < Duration::from_secs(3),
            "OCR ran on after disconnect"
        );
        rig.assert_lock_free();
    }

    async fn connected_client_gets_full_result(listener: Listener) {
        let rig = Rig::new();
        let addr = serve(&rig, 10, listener).await;
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(REQ).await.unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let t0 = Instant::now();
        while !String::from_utf8_lossy(&buf).ends_with("done") {
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "no answer: {:?}",
                String::from_utf8_lossy(&buf)
            );
            let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut chunk))
                .await
                .unwrap()
                .unwrap();
            assert!(n > 0, "closed early: {:?}", String::from_utf8_lossy(&buf));
            buf.extend_from_slice(&chunk[..n]);
        }
        assert!(String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 200"));
        assert_eq!(
            rig.rx.recv_timeout(Duration::from_secs(1)),
            Ok(Outcome::Completed(10))
        );
        rig.assert_lock_free();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn axum_serve_client_disconnect_mid_ocr_cancels() {
        disconnect_mid_ocr(Listener::Axum).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hyper_http1_client_disconnect_mid_ocr_cancels() {
        disconnect_mid_ocr(Listener::Hyper).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn axum_serve_connected_client_is_not_cancelled() {
        connected_client_gets_full_result(Listener::Axum).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hyper_http1_connected_client_is_not_cancelled() {
        connected_client_gets_full_result(Listener::Hyper).await;
    }
}

#[cfg(test)]
mod body_cap_tests {
    //! #218: the 40 MB cap must trip while streaming. The over-cap body is
    //! followed by a stream that never completes, so a collect-then-check
    //! `finish` hangs (the watchdog fails the test) instead of returning
    //! `Up::Failed`; the exact-cap body ends normally and must parse.
    use super::{finish, Up, MAX_UPSTREAM_BODY};
    use axum::body::Bytes;
    use futures_util::StreamExt;
    use http_body_util::StreamBody;
    use hyper::body::Frame;
    use std::convert::Infallible;
    use std::time::Duration;

    const CHUNK: usize = 1024 * 1024;

    fn response(
        chunks: Vec<Bytes>,
        then_pending: bool,
    ) -> hyper::Response<
        StreamBody<futures_util::stream::BoxStream<'static, Result<Frame<Bytes>, Infallible>>>,
    > {
        let head = futures_util::stream::iter(chunks).map(|c| Ok(Frame::data(c)));
        let stream = if then_pending {
            head.chain(futures_util::stream::pending()).boxed()
        } else {
            head.boxed()
        };
        hyper::Response::new(StreamBody::new(stream))
    }

    async fn run(chunks: Vec<Bytes>, then_pending: bool) -> Option<Up> {
        tokio::time::timeout(
            Duration::from_secs(10),
            finish(response(chunks, then_pending)),
        )
        .await
        .ok()
    }

    #[tokio::test]
    async fn body_past_the_cap_fails_without_waiting_for_the_end() {
        let chunks = vec![Bytes::from(vec![b' '; CHUNK]); MAX_UPSTREAM_BODY / CHUNK + 1];
        let up = run(chunks, true).await;
        assert!(
            matches!(up, Some(Up::Failed)),
            "an over-cap body must fail as soon as it crosses the cap"
        );
    }

    #[tokio::test]
    async fn body_of_exactly_the_cap_is_accepted() {
        let mut json = vec![b' '; MAX_UPSTREAM_BODY];
        json[0] = b'1';
        let chunks = json.chunks(CHUNK).map(Bytes::copy_from_slice).collect();
        let up = run(chunks, false).await;
        assert!(
            matches!(
                up,
                Some(Up::Resp {
                    status: 200,
                    json: Some(_),
                    ..
                })
            ),
            "a body of exactly MAX_UPSTREAM_BODY bytes is within the cap"
        );
    }
}
