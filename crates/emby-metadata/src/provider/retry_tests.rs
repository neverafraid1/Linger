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
    cache: Arc<ProviderResponseCache>,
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
            cache: Arc::default(),
            limiter: Arc::new(ProviderRateLimiter::new(1, Duration::from_millis(1))),
            requests,
        }
    }

    fn connect(&self, http: &mut ProviderHttp) {
        http.base_url.clone_from(&self.url);
        http.cache = self.cache.clone();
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
        let error = tmdb
            .get_collection_metadata(&status.to_string(), None)
            .await
            .unwrap_err();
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

#[tokio::test]
async fn simultaneous_clients_share_one_successful_get() -> AppResult<()> {
    let server = MockServer::start([COLLECTION]).await;
    let a = server.tmdb();
    let b = server.tmdb();
    let (one, two, three) = tokio::try_join!(
        a.get_collection_metadata("1", Some("en")),
        b.get_collection_metadata("1", Some("en")),
        a.get_collection_metadata("1", Some("en")),
    )?;
    for result in [one, two, three] {
        assert_eq!(result.title.as_deref(), Some("Example"));
    }
    assert_eq!(server.finish().await.len(), 1);
    Ok(())
}

#[tokio::test]
async fn caches_missing_art_but_retries_invalid_json() -> AppResult<()> {
    let server = MockServer::start([(404, None, ""), (200, None, "{"), COLLECTION]).await;
    let tmdb = server.tmdb();
    for _ in 0..3 {
        let result = tmdb.get_images("1", MediaType::Movie).await;
        assert!(matches!(result, Err(AppError::NotFound(_))));
    }
    assert!(tmdb.get_collection_metadata("1", None).await.is_err());
    tmdb.get_collection_metadata("1", None).await?;
    assert_eq!(server.finish().await.len(), 3);
    Ok(())
}

#[tokio::test]
async fn cancelling_waiter_leaves_leader_and_its_cache_entry_intact() -> anyhow::Result<()> {
    let server = MockServer::start([COLLECTION]).await;
    let provider = server.tmdb();
    let mut other = server.tmdb();
    let (tx, rx) = watch::channel(false);
    other.http.cancel_rx = Some(rx);
    let permit = server.limiter.acquire(None).await;
    let leader = provider.get_collection_metadata("1", Some("en"));
    let waiter = other.get_collection_metadata("1", Some("en"));
    tokio::pin!(leader, waiter);
    assert!(futures_util::poll!(&mut leader).is_pending());
    assert!(futures_util::poll!(&mut waiter).is_pending());
    tx.send(true)?;
    assert!(matches!(
        timeout(TIMEOUT, waiter).await?,
        Err(AppError::ServiceUnavailable(_))
    ));
    drop(permit);
    assert_eq!(leader.await?.title.as_deref(), Some("Example"));
    provider.get_collection_metadata("1", Some("en")).await?;
    assert_eq!(server.finish().await.len(), 1);
    Ok(())
}

#[tokio::test]
async fn tmdb_three_episodes_share_full_season_details() -> AppResult<()> {
    let season = r#"{"season_number":1,"episodes":[
        {"id":11,"season_number":1,"episode_number":1,"name":"First","overview":"Intro",
         "air_date":"2023-06-07","runtime":45,"vote_average":8.5,"still_path":"/still.jpg",
         "guest_stars":[{"id":50,"name":"Guest","character":"Doctor"}],
         "crew":[{"id":51,"job":"Director","name":"Director"},{"id":52,"job":"Writer","name":"Writer"}]},
        {"id":12,"season_number":1,"episode_number":2,"name":"Second","overview":"Middle"},
        {"id":13,"season_number":1,"episode_number":3,"name":"Third","overview":"End"}
    ]}"#;
    let server = MockServer::start([(200, None, season)]).await;
    let tmdb = server.tmdb();
    let first = tmdb
        .get_metadata("42:1:1", MediaType::Episode, Some("en"))
        .await?;
    assert_eq!(first.title.as_deref(), Some("First"));
    assert_eq!(first.overview.as_deref(), Some("Intro"));
    assert_eq!(first.premiere_date.as_deref(), Some("2023-06-07"));
    assert_eq!(first.runtime_minutes, Some(45));
    assert_eq!(first.community_rating, Some(8.5));
    assert!(
        first
            .primary_image_url
            .as_deref()
            .is_some_and(|url| url.ends_with("/still.jpg"))
    );
    assert_eq!(first.actors[0].name, "Guest");
    assert_eq!(first.actors[0].role.as_deref(), Some("Doctor"));
    assert_eq!(first.directors[0].provider_ids["Tmdb"], "51");
    assert_eq!(first.writers[0].name, "Writer");
    assert_eq!(first.provider_ids["TmdbSeries"], "42");
    for (id, title) in [("42:1:2", "Second"), ("42:1:3", "Third")] {
        let detail = tmdb
            .get_metadata(id, MediaType::Episode, Some("en"))
            .await?;
        assert_eq!(detail.title.as_deref(), Some(title));
    }
    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
    assert!(requests[0].raw.starts_with("GET /tv/42/season/1?"));
    assert!(requests[0].raw.contains("language=en"));
    Ok(())
}

#[tokio::test]
async fn tmdb_language_fallback_is_cached_per_season_and_fills_only_blanks() -> AppResult<()> {
    let localized = r#"{"episodes":[
        {"id":11,"episode_number":1,"name":"Uno","overview":""},
        {"id":12,"episode_number":2,"name":"","overview":"Texto"}]}"#;
    let fallback = r#"{"episodes":[
        {"id":11,"episode_number":1,"name":"First","overview":"Intro"},
        {"id":12,"episode_number":2,"name":"Second","overview":"Middle"}]}"#;
    let server = MockServer::start([(200, None, localized), (200, None, fallback)]).await;
    let tmdb = server.tmdb();
    for (id, title, text) in [("42:1:1", "Uno", "Intro"), ("42:1:2", "Second", "Texto")] {
        let detail = tmdb
            .get_metadata(id, MediaType::Episode, Some("es"))
            .await?;
        assert_eq!(detail.title.as_deref(), Some(title));
        assert_eq!(detail.overview.as_deref(), Some(text));
    }
    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
    assert!(requests[0].raw.contains("language=es"));
    assert!(requests[1].raw.contains("language=en-US"));
    Ok(())
}

#[tokio::test]
async fn cancelled_leader_hands_request_to_waiter() -> anyhow::Result<()> {
    let server = MockServer::start([COLLECTION]).await;
    let mut first = server.tmdb();
    let second = server.tmdb();
    let (tx, rx) = watch::channel(false);
    first.http.cancel_rx = Some(rx);
    let permit = server.limiter.acquire(None).await;
    let leader = first.get_collection_metadata("1", None);
    let waiter = second.get_collection_metadata("1", None);
    tokio::pin!(leader, waiter);
    assert!(futures_util::poll!(&mut leader).is_pending());
    assert!(futures_util::poll!(&mut waiter).is_pending());
    tx.send(true)?;
    assert!(matches!(
        timeout(TIMEOUT, leader).await?,
        Err(AppError::ServiceUnavailable(_))
    ));
    drop(permit);
    let result = timeout(TIMEOUT, waiter).await??;
    assert_eq!(result.title.as_deref(), Some("Example"));
    assert_eq!(server.finish().await.len(), 1);
    Ok(())
}

#[tokio::test]
async fn cached_tvdb_search_skips_reauthentication_and_separates_years() -> AppResult<()> {
    let login = (200, None, r#"{"data":{"token":"session"}}"#);
    let hits = (200, None, r#"{"data":[{"tvdb_id":"42","name":"Example"}]}"#);
    let server = MockServer::start([login, hits, login, hits]).await;
    let mut query = MetadataSearchQuery {
        name: "Example".into(),
        year: Some(2020),
        ..Default::default()
    };
    for year in [2020, 2020, 2021] {
        query.year = Some(year);
        let mut provider = TvdbProvider::with_proxy("key".into(), 1, None);
        server.connect(&mut provider.http);
        let results = provider.search(&query).await?;
        assert_eq!(results[0].external_id, "42");
    }
    let requests = server.finish().await;
    assert_eq!(requests.len(), 4);
    assert!(requests[1].raw.contains("year=2020"));
    assert!(requests[3].raw.contains("year=2021"));
    Ok(())
}

#[tokio::test]
async fn without_response_cache_bypasses_reads_and_refreshes_shared_cache() -> AppResult<()> {
    let first_reply = (200, None, r#"{"id":1,"name":"Stale"}"#);
    let fresh_reply = (200, None, r#"{"id":1,"name":"Fresh"}"#);
    let server = MockServer::start([first_reply, fresh_reply]).await;
    let bundle = ProviderBundle {
        tmdb: Some(Arc::new(server.tmdb())),
        ..Default::default()
    };
    let cached = bundle.tmdb.as_ref().unwrap();
    assert_eq!(
        cached
            .get_collection_metadata("1", Some("en"))
            .await?
            .title
            .as_deref(),
        Some("Stale")
    );
    let bypassed = bundle.clone().without_response_cache();
    assert_eq!(
        bypassed
            .tmdb
            .as_ref()
            .unwrap()
            .get_collection_metadata("1", Some("en"))
            .await?
            .title
            .as_deref(),
        Some("Fresh")
    );
    // Subsequent normal readers observe the refreshed value without another hit.
    assert_eq!(
        cached
            .get_collection_metadata("1", Some("en"))
            .await?
            .title
            .as_deref(),
        Some("Fresh")
    );
    assert_eq!(server.finish().await.len(), 2);
    Ok(())
}

#[tokio::test]
async fn tmdb_cross_language_and_alias_searches_clear_auto_match_threshold() -> AppResult<()> {
    let zh_spirited = (
        200,
        None,
        r#"{"results":[{"id":129,"title":"千与千寻","original_title":"千と千尋の神隠し","release_date":"2001-07-20"}]}"#,
    );
    let en_spirited = (
        200,
        None,
        r#"{"results":[{"id":129,"title":"Spirited Away","original_title":"千と千尋の神隠し","release_date":"2001-07-20"}]}"#,
    );
    let zh_inception = (
        200,
        None,
        r#"{"results":[{"id":27205,"title":"盗梦空间","original_title":"Inception","release_date":"2010-07-15"}]}"#,
    );
    let tw_inception = (
        200,
        None,
        r#"{"results":[{"id":27205,"title":"全面啟動","original_title":"Inception","release_date":"2010-07-15"}]}"#,
    );
    let alt_inception = (
        200,
        None,
        r#"{"id":27205,"titles":[{"iso_3166_1":"HK","title":"潛行凶間"}]}"#,
    );
    let unrelated = (
        200,
        None,
        r#"{"results":[{"id":999,"title":"Completely Different","original_title":"Completely Different","release_date":"2020-01-01"}]}"#,
    );
    let empty_alt = (200, None, r#"{"id":999,"titles":[]}"#);

    let server = MockServer::start([
        zh_spirited,
        en_spirited,
        zh_inception,
        tw_inception,
        zh_inception,
        tw_inception,
        alt_inception,
        unrelated,
        unrelated,
        empty_alt,
    ])
    .await;
    let tmdb = server.tmdb();

    // 1. English filename on zh-CN library -> matched via en-US search
    let q_en = MetadataSearchQuery {
        name: "Spirited Away".into(),
        year: Some(2001),
        media_type: Some(MediaType::Movie),
        language: Some("zh-CN".into()),
        ..Default::default()
    };
    let hits_en = tmdb.search(&q_en).await?;
    assert_eq!(hits_en[0].external_id, "129");
    assert_eq!(hits_en[0].name, "千与千寻");
    assert!(score_search_result(&q_en, &hits_en[0]) >= MIN_AUTO_MATCH_SCORE);

    // 2. Taiwan title in Simplified Chinese -> matched via zh-TW + fast2s
    let q_tw = MetadataSearchQuery {
        name: "全面启动".into(),
        year: Some(2010),
        media_type: Some(MediaType::Movie),
        language: Some("zh-CN".into()),
        ..Default::default()
    };
    let hits_tw = tmdb.search(&q_tw).await?;
    assert_eq!(hits_tw[0].external_id, "27205");
    assert!(score_search_result(&q_tw, &hits_tw[0]) >= MIN_AUTO_MATCH_SCORE);

    // 3. Hong Kong alias -> matched via /alternative_titles
    let q_hk = MetadataSearchQuery {
        name: "潜行凶间".into(),
        year: Some(2010),
        media_type: Some(MediaType::Movie),
        language: Some("zh-CN".into()),
        ..Default::default()
    };
    let hits_hk = tmdb.search(&q_hk).await?;
    assert_eq!(hits_hk[0].external_id, "27205");
    assert!(score_search_result(&q_hk, &hits_hk[0]) >= MIN_AUTO_MATCH_SCORE);

    // 4. Truly unrelated search hit stays below threshold even after alias checks
    let q_miss = MetadataSearchQuery {
        name: "Missing Title".into(),
        year: Some(2020),
        media_type: Some(MediaType::Movie),
        language: Some("zh-CN".into()),
        ..Default::default()
    };
    let hits_miss = tmdb.search(&q_miss).await?;
    assert!(score_search_result(&q_miss, &hits_miss[0]) < MIN_AUTO_MATCH_SCORE);

    let requests = server.finish().await;
    assert_eq!(requests.len(), 10);
    assert!(requests[1].raw.contains("language=en-US"));
    assert!(requests[3].raw.contains("language=zh-TW"));
    assert!(
        requests[6]
            .raw
            .starts_with("GET /movie/27205/alternative_titles?")
    );
    Ok(())
}

#[tokio::test]
async fn tvdb_search_matches_chinese_translations_aliases_and_preserves_remote_ids() -> AppResult<()>
{
    let login = (200, None, r#"{"data":{"token":"session"}}"#);
    let hits = (
        200,
        None,
        r#"{"data":[{
            "tvdb_id":"267440",
            "name":"Attack on Titan",
            "name_translated":"進擊的巨人",
            "translations":{"zho":"进击的巨人","jpn":"進撃の巨人"},
            "aliases":["Shingeki no Kyojin"],
            "remote_ids":[{"sourceName":"TheMovieDB.com","id":"1429"},{"sourceName":"IMDB","id":"tt2560140"}],
            "year":"2013"
        }]}"#,
    );
    let server = MockServer::start([login, hits]).await;
    let mut tvdb = TvdbProvider::with_proxy("key".into(), 1, None);
    server.connect(&mut tvdb.http);

    let query = MetadataSearchQuery {
        name: "进击的巨人".into(),
        year: Some(2013),
        media_type: Some(MediaType::Series),
        ..Default::default()
    };
    let results = tvdb.search(&query).await?;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].external_id, "267440");
    assert_eq!(
        results[0].provider_ids.get("Tmdb").map(String::as_str),
        Some("1429")
    );
    assert_eq!(
        results[0].provider_ids.get("Imdb").map(String::as_str),
        Some("tt2560140")
    );
    assert!(score_search_result(&query, &results[0]) >= MIN_AUTO_MATCH_SCORE);
    assert_eq!(server.finish().await.len(), 2);
    Ok(())
}
