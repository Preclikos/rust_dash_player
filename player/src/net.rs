//! HTTP transport + interceptor primitives consumed by `Player` and exported
//! to downstream clients (see PLAYER_INTEGRATION.md §3).
//!
//! Two layers:
//!   1. `HttpClient` — single owner of `reqwest::Client`, applied to every
//!      manifest / segment / license fetch. Wraps each request with the
//!      configured `RequestInterceptor` (default: `NoopInterceptor`) and
//!      `RetryPolicy` (default: 3 attempts, exponential backoff with jitter).
//!   2. Public traits / structs (`RequestInterceptor`, `LicenseResolver`,
//!      `PreparedRequest`, `RequestKind`, `RetryPolicy`, `BoxError`) that
//!      downstream consumers implement to inject auth headers, rewrite URLs,
//!      or resolve KIDs to keys without putting any provider‑specific code
//!      into the player crate.

use std::error::Error;
use std::sync::atomic::AtomicU64;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use bytes::Bytes;
use reqwest::{header::RANGE, Client, Method, StatusCode};

pub type BoxError = Box<dyn Error + Send + Sync>;

use crate::events::PlayerErrorKind;

/// A request that failed, with what failed it: the network
/// ([`Network`](PlayerErrorKind::Network)), the server
/// ([`Http`](PlayerErrorKind::Http)), the host's interceptor
/// ([`Interceptor`](PlayerErrorKind::Interceptor)), or a link the host could
/// not resolve ([`LinkUnavailable`](PlayerErrorKind::LinkUnavailable)).
/// Every error [`HttpClient`] returns is one; [`request_error_kind`] reads
/// the kind back, and [`with_context`] adds a prefix without losing it.
#[derive(Debug, Clone)]
pub struct RequestError {
    pub kind: PlayerErrorKind,
    pub detail: String,
}

impl RequestError {
    pub fn new(kind: PlayerErrorKind, detail: impl Into<String>) -> Self {
        Self { kind, detail: detail.into() }
    }
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl Error for RequestError {}

/// What a [`RequestInterceptor`] returns as its error when it cannot turn
/// the URL into one to fetch: a link service that is down or refuses, an
/// expired title. The request is not sent and not retried, and the host
/// sees [`PlayerErrorKind::LinkUnavailable`] with the reason, not a network
/// error about some placeholder URL.
#[derive(Debug, Clone)]
pub struct LinkUnavailable(pub String);

impl std::fmt::Display for LinkUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "link unavailable: {}", self.0)
    }
}

impl Error for LinkUnavailable {}

/// The kind of a failed request (`None` for an error that did not come from
/// [`HttpClient`]).
pub fn request_error_kind(e: &(dyn Error + 'static)) -> Option<PlayerErrorKind> {
    e.downcast_ref::<RequestError>().map(|r| r.kind)
}

/// `e` with `context` in front of its message. A [`RequestError`] keeps its
/// kind; anything else becomes a plain message.
pub fn with_context(context: impl std::fmt::Display, e: &(dyn Error + 'static)) -> BoxError {
    reworded(e, format!("{context}: {e}"))
}

/// An error that says `detail` instead of `e`'s message, of `e`'s kind when
/// `e` is a [`RequestError`].
pub fn reworded(e: &(dyn Error + 'static), detail: String) -> BoxError {
    match request_error_kind(e) {
        Some(kind) => Box::new(RequestError::new(kind, detail)),
        None => detail.into(),
    }
}

/// Tag attached to every outgoing request so interceptors can branch on
/// purpose (e.g. add bearer only to manifest, rewrite only to segments).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestKind {
    /// DASH MPD document.
    Manifest,
    /// MP4 init segment (moov + sidx, no media data).
    InitSegment,
    /// MP4 media segment (a few seconds of A/V).
    Segment,
    /// ClearKey / Widevine license POST.
    License,
}

/// What the interceptor wants `HttpClient` to actually send.
#[derive(Default, Debug, Clone)]
pub struct PreparedRequest {
    /// Final URL to fetch. Interceptor may rewrite this completely.
    pub url: String,
    /// Headers to ADD (existing client defaults are not removed).
    pub headers: Vec<(String, String)>,
    /// Optional method override (defaults: GET for everything except
    /// License = POST).
    pub method: Option<Method>,
    /// Optional body substitution (for License only).
    pub body: Option<Bytes>,
}

/// Implemented by downstream consumers to add auth headers, rewrite
/// pseudo‑URI segment URLs, transform license bodies, etc. The player
/// crate itself ships only `NoopInterceptor` so the `examples/desktop` app
/// keeps working without any consumer code.
#[async_trait]
pub trait RequestInterceptor: Send + Sync + 'static {
    /// Called once per outgoing request, BEFORE it is sent. Returning
    /// `Err` aborts the request without sending or retrying it: a
    /// [`LinkUnavailable`] error reaches the host as
    /// `Error { kind: LinkUnavailable, .. }`, any other error as
    /// `Error { kind: Interceptor, .. }`.
    async fn intercept(
        &self,
        url: String,
        kind: RequestKind,
    ) -> Result<PreparedRequest, BoxError>;
}

/// Pass URL through, no headers added. The crate-wide default.
pub struct NoopInterceptor;

#[async_trait]
impl RequestInterceptor for NoopInterceptor {
    async fn intercept(
        &self,
        url: String,
        _kind: RequestKind,
    ) -> Result<PreparedRequest, BoxError> {
        Ok(PreparedRequest {
            url,
            ..Default::default()
        })
    }
}

/// Async ClearKey lookup. The player caches every successful
/// `(kid → key)` for the rest of the session. If the key is permanently
/// unavailable, return `Err` — the player treats this as a fatal stream
/// error (`PlayerErrorKind::LicenseResolver`).
#[async_trait]
pub trait LicenseResolver: Send + Sync + 'static {
    async fn resolve(&self, kid: [u8; 16]) -> Result<[u8; 16], BoxError>;

    /// Platform-held key: the resolver made the key for `kid` available to
    /// the platform's crypto engine WITHOUT exposing its bytes (browser: a
    /// non-extractable WebCrypto key, see `crypto_web::install_key`) and
    /// returns `Ok(true)`. `Ok(false)` — the default — means "not handled
    /// this way", and [`resolve`](Self::resolve) is called for a raw key.
    /// Consulted first, once per KID.
    async fn resolve_platform_key(&self, _kid: [u8; 16]) -> Result<bool, BoxError> {
        Ok(false)
    }
}

/// Retry behaviour for transient network / 5xx failures. See
/// PLAYER_INTEGRATION.md §7.1.
#[derive(Clone, Copy, Debug)]
pub struct RetryPolicy {
    /// Total attempts including the first try.
    pub max_attempts: u32,
    pub initial_delay: Duration,
    pub max_delay: Duration,
    pub multiplier: f32,
    /// Relative jitter band: `0.2` = ±20% around the computed delay.
    pub jitter: f32,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            initial_delay: Duration::from_millis(250),
            max_delay: Duration::from_secs(4),
            multiplier: 2.0,
            jitter: 0.2,
        }
    }
}

/// HTTP status codes that we retry. Everything else (401, 403, 404, …)
/// is surfaced after the first failure.
fn is_retryable_status(s: StatusCode) -> bool {
    matches!(
        s.as_u16(),
        408 | 425 | 429 | 500 | 502 | 503 | 504
    )
}

/// Outcome bubbled from one HTTP attempt — distinguishes "retry me" from
/// "this is final, stop trying".
enum Attempt {
    Ok(Bytes),
    Retry(BoxError),
    Fatal(BoxError),
}

/// Centralised HTTP entry point. Single owner of `reqwest::Client` so
/// connection pools are shared across manifest / segment / license fetches.
pub struct HttpClient {
    client: Client,
    interceptor: ArcSwap<Box<dyn RequestInterceptor>>,
    retry: ArcSwap<RetryPolicy>,
    callback_timeout: ArcSwap<Duration>,
}

/// A connection idle (no bytes) longer than this is treated as a stalled
/// request: it fails so the RetryPolicy restarts it instead of hanging forever.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
const STALL_READ_TIMEOUT: Duration = Duration::from_secs(8);
/// Cap establishing a connection so a dead/blackholed host doesn't hang.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) const STALL_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Build the reqwest client. On native-tls targets (Win/Linux) this is the
/// default client (system Schannel/OpenSSL). On rustls targets
/// (macOS/iOS/Android) we hand reqwest a preconfigured rustls config backed by
/// bundled webpki roots, so TLS stays self-contained — see the rustls dep note
/// in Cargo.toml for why we don't use reqwest 0.13's platform-verifier default.
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
fn build_client() -> Client {
    client_builder(STALL_CONNECT_TIMEOUT)
        .build()
        .expect("reqwest client (rustls + webpki-roots)")
}

/// The player's client settings with the given connect timeout: also what
/// the per-address clients of `net_balance` are made from.
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
pub(crate) fn client_builder(connect: Duration) -> reqwest::ClientBuilder {
    // Pin the rustls crypto provider explicitly: both aws-lc-rs and ring are in
    // the dependency tree, and ClientConfig::builder() PANICS at runtime if the
    // process-default provider is ambiguous. install_default returns Err if one
    // is already set — fine, we just need a deterministic default.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    // reqwest fills in ALPN only for TLS configs it builds itself; a
    // preconfigured one goes out without it, so HTTP/2 was never negotiated
    // and every concurrent request (sidx fan-out, init, segments) paid its
    // own TCP + TLS handshake. Offer h2, fall back to HTTP/1.1.
    tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Client::builder()
        .use_preconfigured_tls(tls)
        // A request whose connection goes idle mid-body must FAIL, not hang
        // forever — otherwise a stalled segment download never errors, the
        // RetryPolicy never fires, and the pipeline starves indefinitely (the
        // "video froze, audio crawled" stall). read_timeout fires only on
        // inactivity (no bytes for the duration), so a slow-but-progressing
        // download isn't killed; connect_timeout bounds a dead-server connect.
        .connect_timeout(connect)
        .read_timeout(STALL_READ_TIMEOUT)
}

/// Browser: reqwest rides on `fetch`. TLS, connection pooling and timeouts
/// belong to the browser; the builder exposes none of the native knobs, so
/// the stall guards above don't apply — a hung fetch surfaces through the
/// RetryPolicy on the caller side instead.
#[cfg(target_arch = "wasm32")]
fn build_client() -> Client {
    Client::builder().build().expect("reqwest client (fetch)")
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "android",
    target_arch = "wasm32"
)))]
fn build_client() -> Client {
    client_builder(STALL_CONNECT_TIMEOUT)
        .build()
        .expect("reqwest client (system TLS)")
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "android",
    target_arch = "wasm32"
)))]
pub(crate) fn client_builder(connect: Duration) -> reqwest::ClientBuilder {
    // Same stall guards as the rustls path — see the comment there.
    Client::builder()
        .connect_timeout(connect)
        .read_timeout(STALL_READ_TIMEOUT)
}

/// A `reqwest::Client` with the SAME TLS configuration the player uses
/// internally (webpki-roots + rustls on macOS/iOS/Android, system TLS
/// elsewhere). Exposed so downstream consumers — e.g. a `LicenseResolver`
/// making its own POST — don't fall back to `reqwest::Client::new()`, which on
/// Android + reqwest 0.13 uses rustls-platform-verifier and fails unless its
/// Java helper classes are bundled. Use this for any auxiliary HTTPS the player
/// itself doesn't route through `HttpClient`.
pub fn tls_client() -> Client {
    build_client()
}

impl HttpClient {
    pub fn new() -> Self {
        Self {
            client: build_client(),
            interceptor: ArcSwap::from_pointee(
                Box::new(NoopInterceptor) as Box<dyn RequestInterceptor>
            ),
            retry: ArcSwap::from_pointee(RetryPolicy::default()),
            callback_timeout: ArcSwap::from_pointee(Duration::from_secs(10)),
        }
    }

    /// Replace the active interceptor. Safe to call at any time; subsequent
    /// requests use the new one, in‑flight requests keep the old one.
    pub fn set_interceptor(&self, interceptor: Arc<dyn RequestInterceptor>) {
        // Re-box so we own the trait object behind ArcSwap.
        let boxed: Box<dyn RequestInterceptor> = Box::new(InterceptorHandle(interceptor));
        self.interceptor.store(Arc::new(boxed));
    }

    pub fn set_retry_policy(&self, policy: RetryPolicy) {
        self.retry.store(Arc::new(policy));
    }

    pub fn set_callback_timeout(&self, timeout: Duration) {
        self.callback_timeout.store(Arc::new(timeout));
    }

    pub async fn get(&self, url: String, kind: RequestKind) -> Result<Bytes, BoxError> {
        self.dispatch(url, kind, None, None, None).await
    }

    /// HTTP byte range request, e.g. `bytes=START-END` for an MP4 sidx slice.
    pub async fn get_range(
        &self,
        url: String,
        kind: RequestKind,
        start: u64,
        end: u64,
    ) -> Result<Bytes, BoxError> {
        let range = format!("bytes={}-{}", start, end);
        self.dispatch(url, kind, None, Some(range), None).await
    }

    /// [`get_range`](Self::get_range) that keeps `received` at the number of
    /// body bytes in so far, for a caller that watches a slow download (the
    /// ABR engine; see `abr::inflight_rate_bps`). Reset to 0 on each retry.
    /// The browser build reads the body in one piece and leaves it at 0.
    pub async fn get_range_with_progress(
        &self,
        url: String,
        kind: RequestKind,
        start: u64,
        end: u64,
        received: &AtomicU64,
    ) -> Result<Bytes, BoxError> {
        let range = format!("bytes={}-{}", start, end);
        self.dispatch(url, kind, None, Some(range), Some(received)).await
    }

    pub async fn get_text(
        &self,
        url: String,
        kind: RequestKind,
    ) -> Result<String, BoxError> {
        let bytes = self.dispatch(url, kind, None, None, None).await?;
        String::from_utf8(bytes.to_vec())
            .map_err(|e| -> BoxError { Box::new(RequestError::new(PlayerErrorKind::Other, format!("response not utf-8: {e}"))) })
    }

    pub async fn post(
        &self,
        url: String,
        kind: RequestKind,
        body: Bytes,
        content_type: &str,
    ) -> Result<Bytes, BoxError> {
        self.dispatch(
            url,
            kind,
            Some((Method::POST, body, content_type.to_string())),
            None,
            None,
        )
        .await
    }

    /// Shared inner dispatch. Runs the interceptor (with timeout), then
    /// retries the actual HTTP call per the configured `RetryPolicy`.
    async fn dispatch(
        &self,
        url: String,
        kind: RequestKind,
        post_body: Option<(Method, Bytes, String)>,
        range: Option<String>,
        received: Option<&AtomicU64>,
    ) -> Result<Bytes, BoxError> {
        let interceptor = self.interceptor.load_full();
        let timeout = **self.callback_timeout.load();
        // One more try after a timeout: the host usually finishes the first call
        // in the background and answers the second from its cache.
        let mut tries = 2;
        let prep = loop {
            tries -= 1;
            match crate::rt::timeout(timeout, interceptor.intercept(url.clone(), kind)).await {
                Ok(Ok(p)) => break p,
                Ok(Err(e)) => return Err(Box::new(interceptor_error(e.as_ref()))),
                Err(_) if tries > 0 => {
                    log::warn!("[net] {kind:?}: interceptor timeout ({}ms), asking once more", timeout.as_millis());
                }
                Err(_) => {
                    return Err(Box::new(RequestError::new(
                        PlayerErrorKind::Interceptor,
                        format!("interceptor timeout ({}ms, twice)", timeout.as_millis()),
                    )))
                }
            }
        };

        let policy = **self.retry.load();
        let mut delay = policy.initial_delay;
        let mut last_err: Option<BoxError> = None;

        for attempt in 0..policy.max_attempts {
            let outcome = self
                .send_one(&prep, &post_body, range.as_deref(), kind, received)
                .await;
            match outcome {
                Attempt::Ok(b) => return Ok(b),
                Attempt::Fatal(e) => return Err(e),
                Attempt::Retry(e) => {
                    last_err = Some(e);
                    if attempt + 1 < policy.max_attempts {
                        let backoff = jittered(delay, policy.jitter);
                        crate::rt::sleep(backoff).await;
                        delay = scale_delay(delay, policy.multiplier, policy.max_delay);
                    }
                }
            }
        }

        Err(last_err.unwrap_or_else(|| Box::new(RequestError::new(PlayerErrorKind::Network, "exhausted retries"))))
    }

    async fn send_one(
        &self,
        prep: &PreparedRequest,
        post_body: &Option<(Method, Bytes, String)>,
        range: Option<&str>,
        kind: RequestKind,
        received: Option<&AtomicU64>,
    ) -> Attempt {
        // Method precedence: interceptor override → caller-provided POST →
        // GET default.
        let method = prep
            .method
            .clone()
            .or_else(|| post_body.as_ref().map(|(m, _, _)| m.clone()))
            .unwrap_or(Method::GET);

        let mut req = self.client.request(method, &prep.url);

        for (k, v) in &prep.headers {
            req = req.header(k, v);
        }
        if let Some(r) = range {
            req = req.header(RANGE, r);
        }
        // Body precedence: interceptor body → caller POST body. License
        // interceptors typically REPLACE the caller body with a different
        // JSON envelope.
        if let Some(b) = prep.body.clone() {
            req = req.body(b);
        } else if let Some((_, b, ct)) = post_body {
            req = req.header(reqwest::header::CONTENT_TYPE, ct);
            req = req.body(b.clone());
        }

        match self.execute(req, kind, received).await {
            Ok((status, body)) => {
                if status.is_success() {
                    match body {
                        Ok(b) => match range.and_then(range_len) {
                            // A server or CDN that ignores Range answers 200
                            // with the WHOLE resource: taken as one segment
                            // that can be the entire SegmentBase file. 206,
                            // or a 200 whose body is exactly the range, is fine.
                            Some(want)
                                if status != reqwest::StatusCode::PARTIAL_CONTENT
                                    && b.len() as u64 != want =>
                            {
                                Attempt::Fatal(Box::new(RequestError::new(
                                    PlayerErrorKind::Other,
                                    format!(
                                        "http {} ignored Range: got {} bytes, asked for {}",
                                        status.as_u16(),
                                        b.len(),
                                        want
                                    ),
                                )))
                            }
                            _ => Attempt::Ok(b),
                        },
                        Err(e) => Attempt::Retry(network_error(format!("body read: {e}"))),
                    }
                } else {
                    // A licence or manifest endpoint says why it refused in
                    // the body ("only protocol v2", "1..N kids", a
                    // ProblemDetails): keep the start of it. Segment
                    // bodies are media, never worth reading.
                    let why = match (kind, &body) {
                        (RequestKind::License | RequestKind::Manifest, Ok(b)) if !b.is_empty() => {
                            let text = String::from_utf8_lossy(&b[..b.len().min(300)]).replace(['\n', '\r'], " ");
                            format!(": {}", text.trim())
                        }
                        _ => String::new(),
                    };
                    let refused = Box::new(RequestError::new(
                        PlayerErrorKind::Http { status: status.as_u16() },
                        format!("http {}{}", status.as_u16(), why),
                    ));
                    if is_retryable_status(status) {
                        Attempt::Retry(refused)
                    } else {
                        Attempt::Fatal(refused)
                    }
                }
            }
            Err(e) => {
                // reqwest::Error covers DNS, TCP, TLS, timeout — all
                // transient by definition.
                Attempt::Retry(network_error(e.to_string()))
            }
        }
    }

    /// Sends one request: status, and the body when the status is a
    /// success. Manifest and licence calls (small, to the host's own API)
    /// go over every address DNS names for their host (`net_balance`, R12);
    /// init and media segments (the bulk, from storage/CDN) take the shared
    /// client exactly as before.
    async fn execute(
        &self,
        req: reqwest::RequestBuilder,
        kind: RequestKind,
        received: Option<&AtomicU64>,
    ) -> reqwest::Result<(StatusCode, reqwest::Result<Bytes>)> {
        #[cfg(not(target_arch = "wasm32"))]
        if matches!(kind, RequestKind::Manifest | RequestKind::License) {
            let f = crate::net_balance::global().send_full(req.build()?).await?;
            return Ok((f.status, Ok(f.body)));
        }
        let resp = req.send().await?;
        let status = resp.status();
        if !status.is_success() {
            // Licence / manifest refusals explain themselves in the body
            // (see send_one); a refused segment's body is not read.
            if matches!(kind, RequestKind::Manifest | RequestKind::License) {
                return Ok((status, resp.bytes().await));
            }
            return Ok((status, Ok(Bytes::new())));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(received) = received {
            return Ok((status, read_counting(resp, received).await));
        }
        #[cfg(target_arch = "wasm32")]
        let _ = received;
        Ok((status, resp.bytes().await))
    }
}

/// The body chunk by chunk, keeping `received` at the bytes in so far.
#[cfg(not(target_arch = "wasm32"))]
async fn read_counting(mut resp: reqwest::Response, received: &AtomicU64) -> reqwest::Result<Bytes> {
    received.store(0, Ordering::Relaxed);
    let mut body = bytes::BytesMut::with_capacity(resp.content_length().unwrap_or(0) as usize);
    while let Some(chunk) = resp.chunk().await? {
        body.extend_from_slice(&chunk);
        received.store(body.len() as u64, Ordering::Relaxed);
    }
    Ok(body.freeze())
}

fn network_error(detail: String) -> BoxError {
    Box::new(RequestError::new(PlayerErrorKind::Network, detail))
}

/// The interceptor's error `e` as the request's: [`LinkUnavailable`] says
/// the link could not be resolved, anything else is the interceptor failing.
fn interceptor_error(e: &(dyn Error + Send + Sync + 'static)) -> RequestError {
    match e.downcast_ref::<LinkUnavailable>() {
        Some(l) => RequestError::new(PlayerErrorKind::LinkUnavailable, l.to_string()),
        None => RequestError::new(PlayerErrorKind::Interceptor, format!("interceptor: {e}")),
    }
}

/// Byte count of a closed `bytes=a-b` Range header (`None` for open or
/// unparsable ranges, which are not checked).
fn range_len(range: &str) -> Option<u64> {
    let (a, b) = range.strip_prefix("bytes=")?.split_once('-')?;
    let (a, b) = (a.trim().parse::<u64>().ok()?, b.trim().parse::<u64>().ok()?);
    b.checked_sub(a).map(|d| d + 1)
}

impl Default for HttpClient {
    fn default() -> Self {
        Self::new()
    }
}

/// `Arc<dyn>` storage adapter: `ArcSwap<Box<T>>` wants `Box`, not `Arc`,
/// so wrap the consumer's `Arc<dyn>` in a forwarder.
struct InterceptorHandle(Arc<dyn RequestInterceptor>);

#[async_trait]
impl RequestInterceptor for InterceptorHandle {
    async fn intercept(
        &self,
        url: String,
        kind: RequestKind,
    ) -> Result<PreparedRequest, BoxError> {
        self.0.intercept(url, kind).await
    }
}

fn jittered(base: Duration, jitter: f32) -> Duration {
    if jitter <= 0.0 {
        return base;
    }
    let j = jitter.clamp(0.0, 1.0) as f64;
    let factor = 1.0 + (rand::random::<f64>() * 2.0 - 1.0) * j;
    let ns = (base.as_nanos() as f64 * factor).max(0.0) as u128;
    Duration::from_nanos(ns.min(u64::MAX as u128) as u64)
}

fn scale_delay(current: Duration, multiplier: f32, cap: Duration) -> Duration {
    let next = (current.as_secs_f32() * multiplier).clamp(0.0, cap.as_secs_f32());
    Duration::from_secs_f32(next)
}

#[cfg(test)]
mod range_tests {
    use super::range_len;

    #[test]
    fn closed_ranges_are_measured_open_ones_are_not() {
        assert_eq!(range_len("bytes=0-99"), Some(100));
        assert_eq!(range_len("bytes=1000-1000"), Some(1));
        assert_eq!(range_len("bytes=500-"), None);
        assert_eq!(range_len("bytes=9-3"), None);
        assert_eq!(range_len("items=0-1"), None);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Hangs on the first call, answers the second (with an error, so that
    /// no request is sent).
    struct SlowOnce(AtomicU32);

    #[async_trait::async_trait]
    impl RequestInterceptor for SlowOnce {
        async fn intercept(&self, _url: String, _kind: RequestKind) -> Result<PreparedRequest, BoxError> {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                std::future::pending::<()>().await;
            }
            Err("answered".into())
        }
    }

    #[tokio::test]
    async fn a_timed_out_interceptor_is_asked_once_more() {
        let http = HttpClient::new();
        http.set_callback_timeout(Duration::from_millis(50));
        let hook = Arc::new(SlowOnce(AtomicU32::new(0)));
        http.set_interceptor(hook.clone());
        let err = http.get("http://x/a".into(), RequestKind::InitSegment).await.unwrap_err();
        assert!(err.to_string().contains("answered"), "{err}");
        assert_eq!(hook.0.load(Ordering::SeqCst), 2);
    }
}
