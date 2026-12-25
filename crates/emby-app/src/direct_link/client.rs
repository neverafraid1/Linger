use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use emby_core::{concurrency::lock_unpoisoned, redaction::redact_log_text};
use emby_dto::admin::{DirectLinkConfigView, DirectLinkLogEntry, DirectLinkTestResult};
use reqwest::header::HeaderValue;
use reqwest::{Client, Response, StatusCode};
use serde::Deserialize;
use serde_json::json;

use super::cache::{Cache, clamped_ttl};
use super::config::{checked_headers, http_url};
use super::{
    CONFIG_UNAVAILABLE, DirectLinkConfig, DirectLinkContext, DirectLinkLoadFailure,
    DirectLinkRequestType, DirectLinkResolution, Redirect, ResolvedDirectLink, ResolverResult,
};

const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_URL_BYTES: usize = 8192;
const LOG_CAPACITY: usize = 200;
const FALLBACK_BLOCKED: &str = "Direct-link resolver fallback is disabled";

/// Swapping the entire snapshot also isolates in-flight lookups. An older
/// request can finish for its callers but cannot refill the new cache.
#[derive(Default)]
struct Snapshot {
    config: DirectLinkConfig,
    load_failure: Option<DirectLinkLoadFailure>,
    cache: Cache,
}

pub struct DirectLinkService {
    client: Option<Client>,
    active: Mutex<Arc<Snapshot>>,
    logs: Mutex<VecDeque<DirectLinkLogEntry>>,
}

impl Default for DirectLinkService {
    fn default() -> Self {
        Self::new()
    }
}

impl DirectLinkService {
    pub fn new() -> Self {
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .ok();
        Self {
            client,
            active: Mutex::default(),
            logs: Mutex::default(),
        }
    }

    fn snapshot(&self) -> Arc<Snapshot> {
        lock_unpoisoned(&self.active).clone()
    }

    pub fn config(&self) -> DirectLinkConfig {
        self.snapshot().config.clone()
    }

    pub fn apply_config(&self, config: DirectLinkConfig) {
        let next = Snapshot {
            config: config.sanitized(),
            ..Default::default()
        };
        *lock_unpoisoned(&self.active) = Arc::new(next);
    }

    pub fn mark_load_failed(&self, kind: DirectLinkLoadFailure) {
        *lock_unpoisoned(&self.active) = Arc::new(Snapshot {
            load_failure: Some(kind),
            ..Default::default()
        });
    }

    pub fn load_failure(&self) -> Option<DirectLinkLoadFailure> {
        lock_unpoisoned(&self.active).load_failure
    }

    /// Only an absent setting means the server should use the disabled defaults.
    pub fn apply_persisted(&self, raw: Option<&str>) -> Result<(), serde_json::Error> {
        let config = raw
            .map(DirectLinkConfig::parse_json_str)
            .transpose()
            .inspect_err(|_| self.mark_load_failed(DirectLinkLoadFailure::MalformedJson))?;
        self.apply_config(config.unwrap_or_default());
        Ok(())
    }

    pub fn config_view(&self) -> DirectLinkConfigView {
        let snapshot = self.snapshot();
        snapshot.config.to_view(snapshot.cache.entry_count())
    }

    pub fn clear_cache(&self) -> usize {
        let mut active = lock_unpoisoned(&self.active);
        let count = active.cache.entry_count();
        active.cache.clear();
        *active = Arc::new(Snapshot {
            config: active.config.clone(),
            load_failure: active.load_failure,
            cache: Cache::default(),
        });
        count
    }

    pub fn logs(&self) -> Vec<DirectLinkLogEntry> {
        lock_unpoisoned(&self.logs).iter().cloned().collect()
    }

    /// Preparation failures may only expose a locally defined diagnostic.
    pub fn record_error(
        &self,
        ctx: DirectLinkContext,
        allow_fallback: bool,
        message: &'static str,
    ) -> DirectLinkResolution {
        let outcome = if allow_fallback {
            "error"
        } else {
            "fallback_blocked"
        };
        self.record(
            ctx,
            DirectLinkTestResult {
                ok: false,
                outcome: outcome.into(),
                target_host: None,
                ttl_seconds: None,
                latency_ms: 0,
                error: Some(message.into()),
            },
        );
        if allow_fallback {
            DirectLinkResolution::Fallback
        } else {
            DirectLinkResolution::Rejected {
                status: 502,
                message: message.into(),
            }
        }
    }

    pub async fn resolve(&self, ctx: DirectLinkContext) -> DirectLinkResolution {
        let snapshot = self.snapshot();
        if snapshot.load_failure.is_some() {
            return self.record_error(ctx, false, CONFIG_UNAVAILABLE);
        }
        let config = &snapshot.config;
        if !config.enabled {
            return DirectLinkResolution::Disabled;
        }
        let download = ctx.request_type == DirectLinkRequestType::Download;
        if !config.matches_scope(ctx.library_id, &ctx.path, ctx.is_lan, download) {
            return DirectLinkResolution::Skipped;
        }

        let started = Instant::now();
        let result = snapshot
            .cache
            .resolve_with_config((&ctx).into(), config, self.post(config, &ctx))
            .await;
        let report = summarize(&result, config.allow_fallback, started);
        self.record(ctx, report);
        match result {
            Ok(Some(redirect)) => DirectLinkResolution::Redirect(redirect.link.clone()),
            _ if config.allow_fallback => DirectLinkResolution::Fallback,
            _ => DirectLinkResolution::Rejected {
                status: 502,
                message: result.err().unwrap_or_else(|| FALLBACK_BLOCKED.into()),
            },
        }
    }

    /// Admin diagnostics always exercise the live resolver, independent of playback scope.
    pub async fn test_resolve(&self, ctx: DirectLinkContext) -> DirectLinkTestResult {
        let snapshot = self.snapshot();
        let started = Instant::now();
        let result = self.post(&snapshot.config, &ctx).await;
        summarize(&result, snapshot.config.allow_fallback, started)
    }

    async fn post(&self, config: &DirectLinkConfig, ctx: &DirectLinkContext) -> ResolverResult {
        let client = self.client.as_ref().ok_or("Resolver client unavailable")?;
        let response = client
            .post(http_url(&config.resolver_url)?)
            .headers(config.request_headers()?)
            .timeout(Duration::from_millis(config.timeout_ms))
            .json(&request_body(ctx))
            .send()
            .await
            .map_err(request_error)?;
        match response.status() {
            StatusCode::NO_CONTENT => Ok(None),
            StatusCode::OK => decode(config, &read_body(response).await?),
            status => Err(format!("Resolver returned HTTP {}", status.as_u16())),
        }
    }

    fn record(&self, ctx: DirectLinkContext, report: DirectLinkTestResult) {
        let entry = DirectLinkLogEntry {
            timestamp: Utc::now(),
            request_type: ctx.request_type.as_str().into(),
            item_id: ctx.item_id.map(|id| id.to_string()),
            item_name: ctx.item_name.as_deref().map(log_text),
            path: log_text(&ctx.path),
            username: log_text(&ctx.username),
            client_ip: ctx.client_ip.map(|ip| ip.to_string()),
            is_lan: ctx.is_lan,
            outcome: report.outcome,
            target_host: report.target_host,
            latency_ms: report.latency_ms,
            error: report.error,
        };
        let mut logs = lock_unpoisoned(&self.logs);
        if logs.len() == LOG_CAPACITY {
            logs.pop_back();
        }
        logs.push_front(entry);
    }
}

fn request_body(ctx: &DirectLinkContext) -> serde_json::Value {
    json!({
        "event": "resolve_direct_link",
        "request_type": ctx.request_type.as_str(),
        "item_id": ctx.item_id.map(|id| id.to_string()),
        "library_id": ctx.library_id.map(|id| id.to_string()),
        "user_id": ctx.user_id,
        "username": ctx.username,
        "path": ctx.path,
        "raw_path": ctx.raw_path,
        "size": ctx.size,
        "container": ctx.container,
        "etag": ctx.etag,
        "client_ip": ctx.client_ip,
        "is_lan": ctx.is_lan,
        "user_agent": ctx.user_agent,
        "device_id": ctx.device_id,
        "play_session_id": ctx.play_session_id,
        "range": ctx.range,
    })
}

// Transport errors and malformed responses can contain secrets even when their
// query parameter names are unknown. Only report locally generated diagnostics.
fn request_error(error: reqwest::Error) -> String {
    if error.is_timeout() {
        "Resolver request timed out".into()
    } else {
        "Resolver request failed".into()
    }
}

async fn read_body(mut response: Response) -> Result<Vec<u8>, String> {
    const TOO_LARGE: &str = "Resolver response exceeds 64 KiB";
    if response
        .content_length()
        .is_some_and(|n| n > MAX_BODY_BYTES as u64)
    {
        return Err(TOO_LARGE.into());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(request_error)? {
        if chunk.len() > MAX_BODY_BYTES - body.len() {
            return Err(TOO_LARGE.into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[derive(Deserialize)]
struct ResolverResponse {
    url: Option<String>,
    ttl_seconds: Option<u64>,
    #[serde(default)]
    fallback: bool,
    headers: Option<HashMap<String, String>>,
}

fn decode(config: &DirectLinkConfig, body: &[u8]) -> ResolverResult {
    // Serde's struct deserializer can also accept a positional array.
    if !body.trim_ascii_start().starts_with(b"{") {
        return Err("Expected a resolver JSON object".into());
    }
    let response: ResolverResponse =
        serde_json::from_slice(body).map_err(|_| "Invalid resolver JSON")?;
    let url = response.url.unwrap_or_default();
    if response.fallback {
        return Ok(None);
    }
    if url.len() > MAX_URL_BYTES {
        return Err("Redirect URL exceeds 8192 bytes".into());
    }
    if url.trim_matches(' ').is_empty() {
        return Ok(None);
    }
    let parsed = http_url(&url).map_err(|_| "Invalid redirect URL")?;
    let url = if url.is_ascii() && HeaderValue::from_str(&url).is_ok() {
        url
    } else {
        // Non-ASCII URLs (e.g. unescaped CJK filenames) break HTTP Location
        // header interoperability; keep ASCII URLs verbatim and percent-encode
        // only when needed to produce a valid ASCII Location header.
        let encoded = parsed.as_str().to_owned();
        if encoded.len() > MAX_URL_BYTES {
            return Err("Redirect URL exceeds 8192 bytes".into());
        }
        if !encoded.is_ascii() || HeaderValue::from_str(&encoded).is_err() {
            return Err("Invalid redirect URL".into());
        }
        encoded
    };
    let headers = response.headers.unwrap_or_default();
    checked_headers(&headers, true)?;
    Ok(Some(Arc::new(Redirect {
        link: ResolvedDirectLink {
            url,
            headers: headers.into_iter().collect(),
        },
        target_host: parsed.origin().ascii_serialization(),
        ttl_seconds: clamped_ttl(config, response.ttl_seconds),
    })))
}

fn log_text(raw: &str) -> String {
    let visible = if raw.contains("://") {
        raw.split(['?', '#']).next().unwrap_or_default()
    } else {
        raw
    };
    redact_log_text(visible).into_owned()
}

fn summarize(
    result: &ResolverResult,
    allow_fallback: bool,
    started: Instant,
) -> DirectLinkTestResult {
    let (outcome, error) = match result {
        Ok(Some(_)) => ("redirected", None),
        Ok(None) if allow_fallback => ("fallback", None),
        Ok(None) => ("fallback_blocked", Some(FALLBACK_BLOCKED.into())),
        Err(message) => {
            tracing::warn!(error = %message, "Direct-link resolution failed");
            ("error", Some(message.clone()))
        }
    };
    let redirect = result.as_ref().ok().and_then(Option::as_deref);
    DirectLinkTestResult {
        ok: redirect.is_some(),
        outcome: outcome.into(),
        target_host: redirect.map(|link| link.target_host.clone()),
        ttl_seconds: redirect.map(|link| link.ttl_seconds),
        latency_ms: started.elapsed().as_millis() as u64,
        error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::mpsc;
    use tokio::task::JoinHandle;

    const SIGNED_URL: &str = "https://cdn.example.com/private/video?opaque=signed-secret";

    fn context() -> DirectLinkContext {
        DirectLinkContext {
            request_type: DirectLinkRequestType::Stream,
            item_id: Some(12345),
            item_name: Some("Example".into()),
            library_id: Some(1),
            user_id: uuid::Uuid::nil(),
            username: "wangzhen".into(),
            path: "/media/Example.mkv".into(),
            raw_path: Some("/media/Example.strm".into()),
            size: Some(10_737_418_240),
            container: Some("mkv".into()),
            etag: Some("abc123".into()),
            client_ip: Some([203, 0, 113, 10].into()),
            is_lan: false,
            user_agent: Some("Infuse/8.0".into()),
            device_id: "device-1".into(),
            play_session_id: Some("ps-1".into()),
            range: Some("bytes=0-".into()),
        }
    }

    struct MockResolver {
        url: String,
        requests: mpsc::UnboundedReceiver<String>,
        task: JoinHandle<()>,
    }

    impl Drop for MockResolver {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn read_request(socket: &mut TcpStream) -> std::io::Result<String> {
        let mut reader = BufReader::new(socket);
        let mut request = String::new();
        let mut length = 0;
        loop {
            let offset = request.len();
            if reader.read_line(&mut request).await? == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            let line = &request[offset..];
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await?;
        request.push_str(std::str::from_utf8(&body).unwrap());
        Ok(request)
    }

    impl MockResolver {
        async fn start(status: u16, body: &str, delay_ms: u64) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (tx, requests) = mpsc::unbounded_channel();
            // Chunked responses exercise the size limit without a Content-Length hint.
            let response = match status {
                0 => String::new(), // Close the socket without returning an HTTP response.
                200 => format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n\
                     {:x}\r\n{body}\r\n0\r\n\r\n",
                    body.len()
                ),
                302 => "HTTP/1.1 302 Found\r\nLocation: /other\r\nConnection: close\r\n\r\n".into(),
                _ => format!("HTTP/1.1 {status} Status\r\nConnection: close\r\n\r\n"),
            };
            let task = tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let response = response.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let request = read_request(&mut socket).await.unwrap();
                        let _ = tx.send(request);
                        if delay_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        }
                        let _ = socket.write_all(response.as_bytes()).await;
                    });
                }
            });
            Self {
                url: format!("http://{addr}/resolve?opaque=resolver-secret"),
                requests,
                task,
            }
        }

        fn config(&self) -> DirectLinkConfig {
            DirectLinkConfig {
                enabled: true,
                resolver_url: self.url.clone(),
                auth_token: "bearer-secret".into(),
                custom_headers: HashMap::from([("X-Extra".into(), "extra-secret".into())]),
                ..Default::default()
            }
        }
    }

    #[tokio::test]
    async fn posts_verified_context_and_logs_transparent_redacted_redirects() {
        let body = json!({"url": SIGNED_URL, "ttl_seconds": 600, "headers": {"X-Test": "ok"}});
        let mut mock = MockResolver::start(200, &body.to_string(), 0).await;
        let service = DirectLinkService::new();
        service.apply_config(mock.config());
        let expected = DirectLinkResolution::Redirect(ResolvedDirectLink {
            url: SIGNED_URL.into(),
            headers: vec![("X-Test".into(), "ok".into())],
        });
        assert_eq!(service.resolve(context()).await, expected);
        let seek = DirectLinkContext {
            range: Some("bytes=100-".into()),
            ..context()
        };
        assert_eq!(service.resolve(seek).await, expected);
        assert_eq!(service.config_view().cache_entry_count, 1);
        assert_eq!(mock.requests.len(), 1);
        let request = mock.requests.try_recv().unwrap();
        let (headers, payload) = request.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("POST /resolve?opaque=resolver-secret HTTP/1.1"));
        let headers = headers.to_ascii_lowercase();
        assert!(headers.contains("content-type: application/json"));
        assert!(headers.contains("accept: application/json"));
        assert!(headers.contains("authorization: bearer bearer-secret"));
        assert!(headers.contains("x-extra: extra-secret"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(payload).unwrap(),
            json!({
                "event": "resolve_direct_link", "request_type": "stream",
                "item_id": "12345", "library_id": "1",
                "user_id": "00000000-0000-0000-0000-000000000000", "username": "wangzhen",
                "path": "/media/Example.mkv", "raw_path": "/media/Example.strm",
                "size": 10_737_418_240_i64, "container": "mkv", "etag": "abc123",
                "client_ip": "203.0.113.10", "is_lan": false, "user_agent": "Infuse/8.0",
                "device_id": "device-1", "play_session_id": "ps-1", "range": "bytes=0-"
            })
        );
        let logs = service.logs();
        assert_eq!(logs.len(), 2);
        for log in &logs {
            assert_eq!(log.outcome, "redirected");
            assert_eq!(log.target_host.as_deref(), Some("https://cdn.example.com"));
            assert_eq!(log.item_id.as_deref(), Some("12345"));
        }
        assert!(!format!("{logs:?}{expected:?}").contains("secret"));
    }

    #[tokio::test]
    async fn load_failures_survive_cache_clears_and_recover_on_read_or_save() {
        let service = DirectLinkService::new();
        service.mark_load_failed(DirectLinkLoadFailure::DatabaseUnavailable);
        service.clear_cache();
        assert_eq!(
            service.load_failure(),
            Some(DirectLinkLoadFailure::DatabaseUnavailable)
        );
        let blocked = DirectLinkResolution::Rejected {
            status: 502,
            message: CONFIG_UNAVAILABLE.into(),
        };
        assert_eq!(service.resolve(context()).await, blocked);
        let strict = r#"{"Enabled":true,"AllowFallback":false,"TimeoutMs":1}"#;
        service.apply_persisted(Some(strict)).unwrap();
        assert_eq!(service.load_failure(), None);
        assert!(service.config().enabled && !service.config().allow_fallback);
        assert_eq!(service.config().timeout_ms, 500);

        assert!(service.apply_persisted(Some("{")).is_err());
        assert_eq!(
            service.load_failure(),
            Some(DirectLinkLoadFailure::MalformedJson)
        );
        assert_eq!(service.resolve(context()).await, blocked);
        service.apply_config(DirectLinkConfig::default());
        assert_eq!(service.load_failure(), None);
        service.mark_load_failed(DirectLinkLoadFailure::DatabaseUnavailable);
        service.apply_persisted(None).unwrap();
        assert_eq!(service.load_failure(), None);
        assert!(!service.config().enabled);
    }

    #[tokio::test]
    async fn ranges_share_cache_and_in_flight_requests_only_within_one_account() {
        let body = json!({"url": SIGNED_URL, "ttl_seconds": 600});
        let mock = MockResolver::start(200, &body.to_string(), 80).await;
        let service = DirectLinkService::new();
        service.apply_config(mock.config());
        let range = |user_id, start| DirectLinkContext {
            user_id,
            range: Some(format!("bytes={start}-")),
            ..context()
        };
        let a = uuid::Uuid::from_u128(1);
        let b = uuid::Uuid::from_u128(2);
        let (first, seek, other) = tokio::join!(
            service.resolve(range(a, 0)),
            service.resolve(range(a, 100)),
            service.resolve(range(b, 0)),
        );
        assert!(matches!(first, DirectLinkResolution::Redirect(_)));
        assert_eq!(seek, first);
        assert_eq!(other, first);
        assert_eq!(mock.requests.len(), 2);
        assert_eq!(service.config_view().cache_entry_count, 2);
        assert_eq!(service.resolve(range(a, 200)).await, first);
        assert_eq!(service.resolve(range(b, 200)).await, other);
        assert_eq!(mock.requests.len(), 2);
    }

    #[tokio::test]
    async fn four_simultaneous_ranges_share_one_uncached_post() {
        let body = json!({"url": SIGNED_URL, "ttl_seconds": 0});
        let mock = MockResolver::start(200, &body.to_string(), 80).await;
        let service = DirectLinkService::new();
        service.apply_config(mock.config());
        let requests = (0..4).map(|start| {
            service.resolve(DirectLinkContext {
                range: Some(format!("bytes={start}-")),
                ..context()
            })
        });
        let results = tokio::time::timeout(
            Duration::from_secs(5),
            futures_util::future::join_all(requests),
        )
        .await
        .unwrap();
        for result in results {
            assert!(
                matches!(result, DirectLinkResolution::Redirect(link) if link.url == SIGNED_URL)
            );
        }
        assert_eq!(mock.requests.len(), 1);
        assert_eq!(service.logs().len(), 4);
        assert_eq!(service.config_view().cache_entry_count, 0);
    }

    #[tokio::test]
    async fn concurrent_failures_coalesce_and_hit_short_negative_cache_until_cleared() {
        let mock = MockResolver::start(500, "", 80).await;
        let service = DirectLinkService::new();
        service.apply_config(mock.config());
        let (first, second) = tokio::join!(service.resolve(context()), service.resolve(context()));
        assert_eq!(first, DirectLinkResolution::Fallback);
        assert_eq!(second, first);
        assert_eq!(mock.requests.len(), 1);
        // Immediate follow-up Range request hits the 5s transient negative cache.
        assert_eq!(
            service.resolve(context()).await,
            DirectLinkResolution::Fallback
        );
        assert_eq!(mock.requests.len(), 1);
        // Explicit cache clear immediately forces a fresh upstream resolution.
        service.clear_cache();
        assert_eq!(
            service.resolve(context()).await,
            DirectLinkResolution::Fallback
        );
        assert_eq!(mock.requests.len(), 2);
        assert!(service.logs().iter().all(|log| log.outcome == "error"));
    }

    async fn check_policies(status: u16, body: &str, delay_ms: u64, explicit_fallback: bool) {
        let mock = MockResolver::start(status, body, delay_ms).await;
        let service = DirectLinkService::new();
        for allow_fallback in [true, false] {
            service.apply_config(DirectLinkConfig {
                allow_fallback,
                timeout_ms: 500,
                ..mock.config()
            });
            for _ in 0..2 {
                let resolution = service.resolve(context()).await;
                if allow_fallback {
                    assert_eq!(resolution, DirectLinkResolution::Fallback);
                } else {
                    assert!(matches!(
                        &resolution,
                        DirectLinkResolution::Rejected { status: 502, message }
                            if !message.is_empty() && !message.contains("secret")
                    ));
                }
                let log = &service.logs()[0];
                let expected = match (explicit_fallback, allow_fallback) {
                    (true, true) => "fallback",
                    (true, false) => "fallback_blocked",
                    (false, _) => "error",
                };
                assert_eq!(log.outcome, expected);
                assert_eq!(log.error.is_none(), explicit_fallback && allow_fallback);
                assert!(log.target_host.is_none());
                assert!(!format!("{log:?}").contains("secret"));
                assert_eq!(service.config_view().cache_entry_count, 0);
            }
        }
        // `allow_fallback == true` caches the negative outcome across sequential
        // Range requests (1 POST), while `allow_fallback == false` never caches
        // blocked/error rejections (2 POSTs).
        assert_eq!(mock.requests.len(), 3);
    }

    #[tokio::test]
    async fn explicit_fallback_caches_negatively_for_fallback_ranges_and_respects_policy() {
        check_policies(204, "", 0, true).await;
        for body in [
            r#"{"fallback":true,"url":"https://ignored"}"#,
            r#"{"url":""}"#,
            "{}",
        ] {
            check_policies(200, body, 0, true).await;
        }
    }

    #[tokio::test]
    async fn unsafe_targets_or_response_headers_are_errors_under_both_policies() {
        for url in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "https:///empty-host",
            "https://example.com/secret\r\nLocation: injected",
            "https://example.com/secret\u{7f}",
            &format!("https://example.com/{}", "x".repeat(8192)),
        ] {
            check_policies(200, &json!({"url": url}).to_string(), 0, false).await;
        }
        for header in [
            "sEt-Cookie",
            "Location",
            "Cache-Control",
            "Host",
            "Content-Length",
            "Transfer-Encoding",
            "Connection",
            "Referrer-Policy",
            "X-Bad\r\n",
        ] {
            let body = json!({"url": SIGNED_URL, "headers": {(header): "secret"}});
            check_policies(200, &body.to_string(), 0, false).await;
        }
        let body = json!({"url": SIGNED_URL, "headers": {"X-Test": "secret\r\nBad: value"}});
        check_policies(200, &body.to_string(), 0, false).await;
    }

    #[tokio::test]
    async fn invalid_bodies_status_redirects_and_timeouts_short_cache_only_on_fallback() {
        check_policies(200, "{malformed secret", 0, false).await;
        check_policies(200, r#"["https://example.com",600,false,{}]"#, 0, false).await;
        check_policies(200, &format!("{{}}{}", " ".repeat(65_535)), 0, false).await;
        check_policies(0, "", 0, false).await;
        check_policies(500, "", 0, false).await;
        check_policies(302, "", 0, false).await;
        check_policies(200, "{}", 1000, false).await;
    }

    #[tokio::test]
    async fn accepts_exact_body_and_url_limits_and_clamps_the_test_ttl() {
        let mut url = "https://cdn.example.com/movie?opaque=".to_owned();
        url.push_str(&"x".repeat(8192 - url.len()));
        let mut body = json!({"url": url, "ttl_seconds": u64::MAX}).to_string();
        body.push_str(&" ".repeat(65_536 - body.len()));
        let mock = MockResolver::start(200, &body, 0).await;
        let service = DirectLinkService::new();
        service.apply_config(mock.config());
        let result = service.test_resolve(context()).await;
        assert!(result.ok);
        assert_eq!(result.ttl_seconds, Some(3600));
        assert_eq!(
            result.target_host.as_deref(),
            Some("https://cdn.example.com")
        );
    }

    #[tokio::test]
    async fn disabled_and_skipped_requests_never_call_the_resolver_or_log() {
        let mock = MockResolver::start(500, "", 0).await;
        let service = DirectLinkService::new();
        for allow_fallback in [true, false] {
            let cfg = DirectLinkConfig {
                allow_fallback,
                library_ids: vec![1],
                path_prefixes: vec!["/media".into()],
                enable_for_download: false,
                ..mock.config()
            };
            service.apply_config(DirectLinkConfig {
                enabled: false,
                ..cfg.clone()
            });
            assert_eq!(
                service.resolve(context()).await,
                DirectLinkResolution::Disabled
            );
            service.apply_config(cfg);
            for ctx in [
                DirectLinkContext {
                    is_lan: true,
                    ..context()
                },
                DirectLinkContext {
                    library_id: Some(2),
                    ..context()
                },
                DirectLinkContext {
                    path: "/media2/video".into(),
                    ..context()
                },
                DirectLinkContext {
                    request_type: DirectLinkRequestType::Download,
                    ..context()
                },
            ] {
                assert_eq!(service.resolve(ctx).await, DirectLinkResolution::Skipped);
            }
        }
        assert!(mock.requests.is_empty());
        assert!(service.logs().is_empty());
    }

    #[tokio::test]
    async fn live_test_bypasses_cache_and_redacts_results_even_on_error() {
        let body = json!({
            "url": "https://cdn.example.com:8443/secret?x=secret",
            "ttl_seconds": 600
        });
        let mut mock = MockResolver::start(200, &body.to_string(), 0).await;
        let service = DirectLinkService::new();
        let mut config = mock.config();
        config
            .custom_headers
            .insert("authorization".into(), "Override".into());
        service.apply_config(config);
        service.resolve(context()).await;
        let result = service.test_resolve(context()).await;
        assert!(result.ok);
        assert_eq!(result.outcome, "redirected");
        assert_eq!(
            result.target_host.as_deref(),
            Some("https://cdn.example.com:8443")
        );
        assert_eq!(result.ttl_seconds, Some(600));
        assert!(!format!("{result:?}").contains("secret"));
        assert_eq!(mock.requests.len(), 2);
        let request = mock.requests.try_recv().unwrap().to_ascii_lowercase();
        assert!(request.contains("authorization: override"));
        assert!(!request.contains("bearer-secret"));
        assert_eq!(service.clear_cache(), 1);
        service.test_resolve(context()).await;
        assert_eq!(service.clear_cache(), 0);

        let invalid = MockResolver::start(200, r#"{"url":"file:///secret"}"#, 0).await;
        service.apply_config(invalid.config());
        let result = service.test_resolve(context()).await;
        assert!(!result.ok);
        assert_eq!(result.outcome, "error");
        assert!(result.error.is_some());
        assert!(!format!("{result:?}").contains("secret"));
    }

    #[tokio::test]
    async fn config_change_and_clear_invalidate_even_pending_lookups() {
        let body = json!({"url": SIGNED_URL});
        let mock = MockResolver::start(200, &body.to_string(), 30).await;
        let service = DirectLinkService::new();
        service.apply_config(mock.config());
        for update in [false, true] {
            let mut pending = Box::pin(service.resolve(context()));
            assert!(futures_util::poll!(&mut pending).is_pending());
            if update {
                service.apply_config(mock.config());
            } else {
                assert_eq!(service.clear_cache(), 0);
            }
            assert!(matches!(pending.await, DirectLinkResolution::Redirect(_)));
            assert_eq!(service.config_view().cache_entry_count, 0);
            service.resolve(context()).await;
            assert_eq!(service.config_view().cache_entry_count, 1);
            if update {
                service.apply_config(mock.config());
            } else {
                assert_eq!(service.clear_cache(), 1);
            }
            assert_eq!(service.config_view().cache_entry_count, 0);
        }
        assert_eq!(mock.requests.len(), 4);
    }

    #[tokio::test]
    async fn log_keeps_only_200_newest_entries_and_strips_source_queries() {
        let body = json!({"url": SIGNED_URL});
        let mock = MockResolver::start(200, &body.to_string(), 0).await;
        let service = DirectLinkService::new();
        service.apply_config(mock.config());
        for index in 0..201 {
            service
                .resolve(DirectLinkContext {
                    path: "https://media.example.com/movie?opaque=source-secret".into(),
                    username: index.to_string(),
                    ..context()
                })
                .await;
        }
        let logs = service.logs();
        assert_eq!(logs.len(), 200);
        assert_eq!(logs[0].username, "200");
        assert_eq!(logs[199].username, "1");
        assert!(!format!("{logs:?}").contains("secret"));
        assert_eq!(mock.requests.len(), 1);
    }

    #[tokio::test]
    async fn non_ascii_redirect_urls_are_percent_encoded_and_bounded() {
        let raw_cjk =
            "https://cdn.example.com/电影/流浪地球2.mkv?filename=流浪地球2.mkv&sign=secret";
        let body = json!({"url": raw_cjk, "ttl_seconds": 60});
        let mock = MockResolver::start(200, &body.to_string(), 0).await;
        let service = DirectLinkService::new();
        service.apply_config(mock.config());
        let resolution = service.resolve(context()).await;
        let DirectLinkResolution::Redirect(link) = resolution else {
            panic!("expected redirect, got {resolution:?}");
        };
        assert!(link.url.is_ascii() && HeaderValue::from_str(&link.url).is_ok());
        assert!(
            link.url
                .starts_with("https://cdn.example.com/%E7%94%B5%E5%BD%B1/")
        );
        assert!(
            link.url
                .contains("filename=%E6%B5%81%E6%B5%AA%E5%9C%B0%E7%90%832.mkv")
        );
        assert!(link.url.contains("sign=secret"));
        assert!(!format!("{:?}", service.logs()).contains("secret"));

        // Already-valid ASCII presigned URLs stay byte-for-byte verbatim.
        let ascii_signed = "https://cdn.example.com/a%2fb?sig=A+B%3d&z=1";
        let ascii_mock =
            MockResolver::start(200, &json!({"url": ascii_signed}).to_string(), 0).await;
        service.apply_config(ascii_mock.config());
        let DirectLinkResolution::Redirect(ascii_link) = service.resolve(context()).await else {
            panic!("expected ASCII redirect");
        };
        assert_eq!(ascii_link.url, ascii_signed);

        // Non-ASCII URLs that expand past MAX_URL_BYTES after percent-encoding fail cleanly.
        let oversized_cjk = format!("https://cdn.example.com/{}", "中".repeat(1000));
        assert!(oversized_cjk.len() <= MAX_URL_BYTES);
        check_policies(200, &json!({"url": oversized_cjk}).to_string(), 0, false).await;
    }
}
