//! Integration test for the `RequestInterceptor` injection path
//! (PLAYER_INTEGRATION.md §9 acceptance criterion 3).
//!
//! Verifies that:
//!   1. An interceptor installed on `HttpClient` runs before every request.
//!   2. The interceptor can rewrite the URL completely.
//!   3. Custom headers attached via `PreparedRequest` reach the server.
//!   4. Interceptor errors surface as request errors (no panic, no hang).
//!
//! We don't spin up a winit window or hardware decoder — those depend on
//! a desktop GPU and would make the test unrunnable in CI. Instead we
//! exercise `HttpClient` directly, which is the seam every player
//! component goes through.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use player::{
    BoxError, HttpClient, PreparedRequest, RequestInterceptor, RequestKind,
};

/// Records every interception so the test can assert on the call list.
struct RecordingInterceptor {
    seen: Arc<std::sync::Mutex<Vec<(String, RequestKind)>>>,
    /// Optional URL rewrite — None = passthrough.
    rewrite_to: Option<String>,
    /// Headers attached to every PreparedRequest.
    add_headers: Vec<(String, String)>,
    /// If > 0, the Nth call (1-indexed) returns Err.
    fail_on_call: Option<usize>,
    call_count: AtomicUsize,
}

#[async_trait]
impl RequestInterceptor for RecordingInterceptor {
    async fn intercept(
        &self,
        url: String,
        kind: RequestKind,
    ) -> Result<PreparedRequest, BoxError> {
        let n = self.call_count.fetch_add(1, Ordering::SeqCst) + 1;
        self.seen.lock().unwrap().push((url.clone(), kind));
        if let Some(fail_at) = self.fail_on_call {
            if n == fail_at {
                return Err("synthetic interceptor failure".into());
            }
        }
        Ok(PreparedRequest {
            url: self.rewrite_to.clone().unwrap_or(url),
            headers: self.add_headers.clone(),
            ..Default::default()
        })
    }
}

/// One-shot HTTP server on 127.0.0.1: answers the first request with
/// `200 ok` and hands back the raw request it received.
fn one_shot_server() -> (String, std::thread::JoinHandle<String>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut req = Vec::new();
        let mut buf = [0u8; 1024];
        while !req.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = sock.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            req.extend_from_slice(&buf[..n]);
        }
        sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok").unwrap();
        String::from_utf8_lossy(&req).into_owned()
    });
    (format!("http://{addr}"), handle)
}

#[tokio::test]
async fn interceptor_rewrites_the_url_and_adds_headers() {
    let (base, server) = one_shot_server();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let interceptor = Arc::new(RecordingInterceptor {
        seen: Arc::clone(&seen),
        rewrite_to: Some(format!("{base}/rewritten/manifest.mpd")),
        add_headers: vec![("X-Test".into(), "yes".into())],
        fail_on_call: None,
        call_count: AtomicUsize::new(0),
    });

    let http = HttpClient::new();
    http.set_interceptor(interceptor);
    let body = http
        .get_text("https://example.invalid/manifest.mpd".to_string(), RequestKind::Manifest)
        .await
        .expect("the rewritten request reaches the local server");
    assert_eq!(body, "ok");

    let calls = seen.lock().unwrap().clone();
    assert_eq!(calls.len(), 1, "interceptor should fire exactly once");
    assert_eq!(calls[0].0, "https://example.invalid/manifest.mpd");
    assert_eq!(calls[0].1, RequestKind::Manifest);

    let request = server.join().unwrap();
    assert!(request.starts_with("GET /rewritten/manifest.mpd "), "{request}");
    assert!(request.to_ascii_lowercase().contains("x-test: yes"), "{request}");
}

#[tokio::test]
async fn interceptor_error_propagates_without_panic() {
    let interceptor = Arc::new(RecordingInterceptor {
        seen: Arc::new(std::sync::Mutex::new(Vec::new())),
        rewrite_to: None,
        add_headers: vec![],
        fail_on_call: Some(1),
        call_count: AtomicUsize::new(0),
    });

    let http = HttpClient::new();
    http.set_interceptor(interceptor);

    let result = http
        .get_text(
            "https://example.invalid/manifest.mpd".to_string(),
            RequestKind::Manifest,
        )
        .await;
    assert!(result.is_err(), "interceptor Err must propagate");
    let msg = format!("{}", result.unwrap_err());
    assert!(
        msg.contains("interceptor"),
        "error message should identify the interceptor as the source, got: {}",
        msg
    );
}

#[tokio::test]
async fn callback_timeout_fires_when_interceptor_hangs() {
    /// Interceptor that never completes — used to verify the timeout
    /// wrapper kicks in.
    struct Hangs;

    #[async_trait]
    impl RequestInterceptor for Hangs {
        async fn intercept(
            &self,
            _url: String,
            _kind: RequestKind,
        ) -> Result<PreparedRequest, BoxError> {
            // 5 minutes; the player should give up long before.
            tokio::time::sleep(std::time::Duration::from_secs(300)).await;
            unreachable!()
        }
    }

    let http = HttpClient::new();
    http.set_interceptor(Arc::new(Hangs));
    http.set_callback_timeout(std::time::Duration::from_millis(50));

    let start = std::time::Instant::now();
    let result = http
        .get_text(
            "https://example.invalid/manifest.mpd".to_string(),
            RequestKind::Manifest,
        )
        .await;
    let elapsed = start.elapsed();

    assert!(result.is_err(), "timeout should surface as Err");
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "timeout should fire well under 2s, took {:?}",
        elapsed
    );
    let msg = format!("{}", result.unwrap_err());
    assert!(
        msg.contains("timeout"),
        "error message should mention timeout, got: {}",
        msg
    );
}

#[tokio::test]
async fn failed_requests_say_what_failed_them() {
    use player::{request_error_kind, LinkUnavailable, PlayerErrorKind};

    struct Fails(fn() -> BoxError);
    #[async_trait]
    impl RequestInterceptor for Fails {
        async fn intercept(&self, _url: String, _kind: RequestKind) -> Result<PreparedRequest, BoxError> {
            Err((self.0)())
        }
    }
    async fn kind_with(interceptor: Arc<dyn RequestInterceptor>) -> Option<PlayerErrorKind> {
        let http = HttpClient::new();
        http.set_interceptor(interceptor);
        let e = http
            .get("https://example.invalid/a.mp4".to_string(), RequestKind::Segment)
            .await
            .expect_err("the interceptor fails it");
        request_error_kind(e.as_ref())
    }

    assert_eq!(
        kind_with(Arc::new(Fails(|| Box::new(LinkUnavailable("expired".into()))))).await,
        Some(PlayerErrorKind::LinkUnavailable)
    );
    assert_eq!(kind_with(Arc::new(Fails(|| "token refresh failed".into()))).await, Some(PlayerErrorKind::Interceptor));

    // Nothing listens on a port that was just freed: a network error.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let http = HttpClient::new();
    http.set_retry_policy(player::RetryPolicy { max_attempts: 1, ..Default::default() });
    let e = http
        .get(format!("http://127.0.0.1:{port}/a.mp4"), RequestKind::Segment)
        .await
        .expect_err("nothing listens there");
    assert_eq!(request_error_kind(e.as_ref()), Some(PlayerErrorKind::Network));
}
