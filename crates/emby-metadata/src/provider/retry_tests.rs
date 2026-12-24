use std::time::Instant;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::*;
use crate::fanart::FanartProvider;
use crate::scraper::ProviderBundle;
use crate::tmdb::TmdbProvider;
use crate::tvdb::TvdbProvider;

// Status, optional Retry-After seconds, JSON body.
type Reply = (u16, Option<u64>, &'static str);
const BUSY: Reply = (429, None, "");
const RETRY_IN_FIVE: Reply = (429, Some(5), "");
const COLLECTION: Reply = (200, None, r#"{"id":1,"name":"Example"}"#);
const TIMEOUT: Duration = Duration::from_millis(500);

struct Request {
    at: Instant,
    raw: String,
}

async fn read_request(socket: &mut TcpStream) -> Request {
    let mut reader = BufReader::new(socket);
    let mut raw = String::new();
    let mut length = 0;
    loop {
        let offset = raw.len();
        assert_ne!(reader.read_line(&mut raw).await.unwrap(), 0);
        let line = &raw[offset..];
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
    reader.read_exact(&mut body).await.unwrap();
    raw.push_str(std::str::from_utf8(&body).unwrap());
    Request {
        at: Instant::now(),
        raw,
    }
}

struct MockServer {
    url: String,
    limiter: Arc<ProviderRateLimiter>,
    requests: JoinHandle<Vec<Request>>,
}

impl MockServer {
    async fn start<const N: usize>(replies: [Reply; N]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = tokio::spawn(async move {
            let mut received = Vec::new();
            for (status, retry_after, body) in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                received.push(read_request(&mut socket).await);
                let header = retry_after
                    .map(|seconds| format!("Retry-After: {seconds}\r\n"))
                    .unwrap_or_default();
                let response = format!(
                    "HTTP/1.1 {status} Status\r\n{header}Connection: close\r\n\
                     Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            received
        });
        Self {
            url,
            limiter: Arc::new(ProviderRateLimiter::new(1, Duration::from_millis(1))),
            requests,
        }
    }

    fn connect(&self, http: &mut ProviderHttp) {
        http.base_url.clone_from(&self.url);
        http.client = Client::builder()
            .no_proxy()
            .timeout(TIMEOUT)
            .build()
            .unwrap();
        http.rate_limiter = self.limiter.clone();
    }

    fn tmdb(&self) -> TmdbProvider {
        let mut provider = TmdbProvider::with_proxy("key".into(), 1, None);
        self.connect(&mut provider.http);
        provider
    }

    async fn finish(self) -> Vec<Request> {
        timeout(TIMEOUT, self.requests).await.unwrap().unwrap()
    }
}

#[tokio::test]
async fn tmdb_retries_after_header_and_preserves_query() {
    let server = MockServer::start([RETRY_IN_FIVE, COLLECTION]).await;
    let tmdb = server.tmdb();
    let result = tmdb.get_collection_metadata("1", Some("en")).await.unwrap();
    assert_eq!(result.title.as_deref(), Some("Example"));
    let requests = server.finish().await;
    assert!(requests[1].at - requests[0].at >= Duration::from_millis(50));
    for request in requests {
        assert!(request.raw.starts_with("GET /collection/1?"));
        assert!(request.raw.contains("api_key=key"));
        assert!(request.raw.contains("language=en"));
    }
}

#[tokio::test]
async fn fanart_retries_with_exponential_backoff_without_header() {
    let images = r#"{"movieposter":[{"url":"poster"}]}"#;
    let replies = [BUSY, BUSY, BUSY, (200, None, images)];
    let server = MockServer::start(replies).await;
    let mut provider = FanartProvider::with_proxy("key".into(), 1, None);
    server.connect(&mut provider.http);
    let result = provider.get_images("1", MediaType::Movie).await.unwrap();
    assert_eq!(result[0].url, "poster");
    let requests = server.finish().await;
    for (pair, millis) in requests.windows(2).zip([10, 20, 40]) {
        assert!(pair[1].at - pair[0].at >= Duration::from_millis(millis));
    }
}

#[tokio::test]
async fn four_429s_return_service_unavailable() {
    let server = MockServer::start([BUSY; 4]).await;
    let tmdb = server.tmdb();
    let error = tmdb.get_collection_metadata("1", None).await.unwrap_err();
    assert!(matches!(error, AppError::ServiceUnavailable(_)));
    let expected = "TMDB 请求触发限流（HTTP 429），请稍后重试";
    assert_eq!(error.to_string(), expected);
    assert_eq!(server.finish().await.len(), 4);
}

#[tokio::test]
async fn queued_sibling_observes_429_cooldown_before_retry() {
    let replies = [RETRY_IN_FIVE, COLLECTION, COLLECTION];
    let server = MockServer::start(replies).await;
    let first = server.tmdb();
    let sibling = server.tmdb();
    // The second client queues for the only permit while the first is in flight.
    let result = timeout(TIMEOUT, async {
        tokio::try_join!(
            biased;
            first.get_collection_metadata("1", None),
            sibling.get_collection_metadata("2", None)
        )
    })
    .await
    .unwrap();
    result.unwrap();
    let requests = server.finish().await;
    assert!(requests[0].raw.starts_with("GET /collection/1?"));
    assert!(requests[1].raw.starts_with("GET /collection/2?"));
    assert!(requests[1].at - requests[0].at >= Duration::from_millis(50));
    assert!(requests[2].raw.starts_with("GET /collection/1?"));
}

#[tokio::test]
async fn tvdb_retries_429_on_get_login_and_refreshed_get() {
    let server = MockServer::start([
        (200, None, r#"{"data":{"token":"old"}}"#),
        BUSY,
        (401, None, ""),
        BUSY,
        (200, None, r#"{"data":{"token":"fresh"}}"#),
        BUSY,
        (200, None, r#"{"data":[{"tvdb_id":"42","name":"Example"}]}"#),
    ])
    .await;
    let mut provider = TvdbProvider::with_proxy("key".into(), 1, None);
    server.connect(&mut provider.http);
    let query = MetadataSearchQuery {
        name: "Example".into(),
        ..Default::default()
    };
    let search = provider.search(&query);
    let result = timeout(TIMEOUT, search).await.unwrap().unwrap();
    assert_eq!(result[0].external_id, "42");
    let requests = server.finish().await;
    for i in [0, 3, 4] {
        assert!(requests[i].raw.starts_with("POST /login "));
        assert!(requests[i].raw.ends_with(r#"{"apikey":"key"}"#));
    }
    for (i, token) in [(1, "old"), (2, "old"), (5, "fresh"), (6, "fresh")] {
        let request = requests[i].raw.to_ascii_lowercase();
        assert!(request.starts_with("get /search?"));
        assert!(request.contains(&format!("authorization: bearer {token}")));
    }
}

#[tokio::test]
async fn tvdb_refreshes_only_once_on_repeated_401() {
    let login = (200, None, r#"{"data":{"token":"token"}}"#);
    let rejected = (401, None, "");
    let server = MockServer::start([login, rejected, login, rejected]).await;
    let mut provider = TvdbProvider::with_proxy("key".into(), 1, None);
    server.connect(&mut provider.http);
    let query = MetadataSearchQuery::default();
    let error = provider.search(&query).await.unwrap_err();
    assert!(matches!(error, AppError::ValidationError(_)));
    assert!(error.to_string().contains("401"));
    assert_eq!(server.finish().await.len(), 4);
}

#[tokio::test]
async fn non_429_errors_are_not_retried() {
    let statuses = [400, 401, 403, 404, 500, 503];
    let replies = statuses.map(|status| (status, None, ""));
    let server = MockServer::start(replies).await;
    let tmdb = server.tmdb();
    for status in statuses {
        let error = tmdb.get_collection_metadata("1", None).await.unwrap_err();
        assert!(error.to_string().contains(&format!("HTTP {status}")));
    }
    assert_eq!(server.finish().await.len(), statuses.len());
}

#[tokio::test]
async fn cancellation_aborts_429_wait_and_preserves_shared_cooldown() {
    let server = MockServer::start([(429, Some(30), "")]).await;
    let (tx, rx) = watch::channel(false);
    let bundle = ProviderBundle {
        tmdb: Some(Arc::new(server.tmdb())),
        ..Default::default()
    };
    let job = bundle.clone().with_cancellation(rx);
    let task = tokio::spawn(async move {
        let sources = job.scrape_sources();
        let provider = sources[0].provider.tmdb_collection_provider().unwrap();
        provider.get_collection_metadata("1", None).await
    });
    assert_eq!(server.finish().await.len(), 1);
    let sibling = bundle.tmdb.unwrap();
    assert!(sibling.http.cancel_rx.is_none());
    // Wait until the client records the shared 429 cooldown before cancelling.
    timeout(TIMEOUT, async {
        while sibling.http.rate_limiter.cooldown_remaining().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    tx.send(true).unwrap();
    let error = timeout(Duration::from_millis(100), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(matches!(error, AppError::ServiceUnavailable(_)));
    assert!(error.to_string().contains("取消"));
    assert!(sibling.http.rate_limiter.cooldown_remaining().is_some());
    let acquire = sibling.http.rate_limiter.acquire(None);
    assert!(timeout(Duration::from_millis(10), acquire).await.is_err());
}
