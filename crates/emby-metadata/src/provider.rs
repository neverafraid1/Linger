//! MetadataProvider trait — the plugin interface for all metadata sources.
//!
//! Implement this trait to add a new metadata provider (TMDB, TVDB, Douban, etc.).
//! Providers are registered in AppState and called by the scraping engine.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, OnceLock, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use emby_core::concurrency::{ProviderRateLimiter, until_cancelled};
use emby_core::error::{AppError, AppResult};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, header::RETRY_AFTER};
use serde::de::DeserializeOwned;
use tokio::sync::{SemaphorePermit, watch};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

mod cache;
use cache::ProviderResponseCache;
pub(crate) use cache::get_artwork_response;

static RESPONSE_CACHE: LazyLock<Arc<ProviderResponseCache>> = LazyLock::new(Arc::default);

/// Validate that a provider external identifier is strictly ASCII digits so
/// untrusted input cannot inject path traversal (`..`, `/`) or query/fragment
/// characters into upstream metadata API URLs carrying server credentials.
pub(crate) fn validate_numeric_external_id<'a>(
    external_id: &'a str,
    provider_name: &str,
) -> AppResult<&'a str> {
    let trimmed = external_id.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(AppError::ValidationError(format!(
            "Invalid {provider_name} external id"
        )));
    }
    Ok(trimmed)
}

/// Reuse connection pools across scans and short-lived manual refresh
/// providers. Metadata-provider credentials remain on individual requests;
/// the cache stores only the proxy/timeout transport configuration.
pub(crate) fn shared_http_client(
    proxy_url: Option<&str>,
    timeout: Duration,
) -> Result<Client, reqwest::Error> {
    static CLIENTS: OnceLock<RwLock<HashMap<(String, u64), Client>>> = OnceLock::new();

    let proxy = proxy_url.map(str::trim).filter(|value| !value.is_empty());
    let key = (
        proxy.unwrap_or_default().to_string(),
        timeout.as_secs().max(1),
    );
    let clients = CLIENTS.get_or_init(|| RwLock::new(HashMap::new()));
    {
        let read_guard = clients
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(client) = read_guard.get(&key) {
            return Ok(client.clone());
        }
    }

    let mut builder = Client::builder().timeout(timeout);
    if let Some(proxy) = proxy {
        builder = builder.proxy(reqwest::Proxy::all(proxy)?);
    }
    let client = builder.build()?;
    let mut write_guard = clients
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = write_guard.get(&key) {
        return Ok(existing.clone());
    }
    if write_guard.len() >= 16 {
        write_guard.clear();
    }
    write_guard.insert(key, client.clone());
    Ok(client)
}

/// Map an upstream metadata provider HTTP error status to a non-500 API error.
/// Upstream 401/403 map to 400 ValidationError (never 401, which would clear
/// the caller's Linlang session).
pub(crate) fn classify_upstream_http_status(
    provider_name: &str,
    status: reqwest::StatusCode,
) -> AppError {
    if matches!(
        status,
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
    ) {
        return AppError::ValidationError(format!(
            "{provider_name} 认证失败（HTTP {}），请检查 API Key 配置",
            status.as_u16()
        ));
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return AppError::ServiceUnavailable(format!(
            "{provider_name} 请求触发限流（HTTP 429），请稍后重试"
        ));
    }
    AppError::BadGateway(format!("{provider_name} 返回异常状态（HTTP {status}）"))
}

/// Map an upstream metadata provider transport error without exposing URL query
/// secrets (such as TMDB/FanArt `api_key=...`).
pub(crate) fn classify_upstream_request_error(
    provider_name: &str,
    error: reqwest::Error,
) -> AppError {
    let is_timeout = error.is_timeout();
    tracing::warn!(
        provider = provider_name,
        error = %error.without_url(),
        "Metadata provider request failed"
    );
    if is_timeout {
        AppError::GatewayTimeout(format!("请求 {provider_name} 超时，请检查网络或代理设置"))
    } else {
        AppError::BadGateway(format!("无法连接 {provider_name}，请检查网络或代理设置"))
    }
}

pub(crate) fn classify_upstream_parse_error(
    provider_name: &str,
    error: reqwest::Error,
) -> AppError {
    tracing::warn!(
        provider = provider_name,
        error = %error.without_url(),
        "Metadata provider returned invalid JSON"
    );
    AppError::BadGateway(format!("{provider_name} 返回了无效的响应数据"))
}

const MAX_RETRIES: u32 = 3;
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

fn parse_retry_after(value: &str, now: DateTime<Utc>) -> Option<Duration> {
    let value = value.trim();
    let delay = if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        // An all-digit value too large for u64 also exceeds our cap.
        Duration::from_secs(value.parse().unwrap_or(u64::MAX))
    } else {
        let date = DateTime::parse_from_rfc2822(value).ok()?;
        let remaining = date.with_timezone(&Utc) - now;
        remaining.to_std().unwrap_or_default()
    };
    Some(delay.min(MAX_RETRY_AFTER))
}

fn retry_backoff(attempt: u32) -> Duration {
    // Keep the final 429's shared cooldown bounded by the last retry interval.
    let base = Duration::from_secs(1 << attempt.min(MAX_RETRIES - 1));
    let jitter_ms = (uuid::Uuid::new_v4().as_u128() % 250) as u64;
    base + Duration::from_millis(jitter_ms)
}

/// The limiter is shared across jobs. The cancellation signal belongs to this job.
#[derive(Clone)]
pub(crate) struct ProviderHttp {
    name: &'static str,
    base_url: String,
    client: Client,
    cache: Arc<ProviderResponseCache>,
    pub(crate) rate_limiter: Arc<ProviderRateLimiter>,
    pub(crate) cancel_rx: Option<watch::Receiver<bool>>,
    pub(crate) bypass_cache: bool,
}

impl ProviderHttp {
    pub(crate) fn new(
        name: &'static str,
        base_url: &str,
        proxy_url: Option<&str>,
        max_concurrent: usize,
        min_interval: Duration,
    ) -> Self {
        Self {
            cache: RESPONSE_CACHE.clone(),
            name,
            base_url: base_url.to_owned(),
            client: metadata_http_client(proxy_url, name),
            rate_limiter: Arc::new(ProviderRateLimiter::new(max_concurrent, min_interval)),
            cancel_rx: None,
            bypass_cache: false,
        }
    }

    fn cancelled(&self) -> AppError {
        AppError::ServiceUnavailable(format!("{} 请求已取消", self.name))
    }

    pub(crate) async fn cancellable<T>(&self, work: impl Future<Output = T>) -> AppResult<T> {
        until_cancelled(self.cancel_rx.as_ref(), work)
            .await
            .ok_or_else(|| self.cancelled())
    }

    /// Rebuild credentials, query parameters and any JSON body on every attempt.
    /// Other statuses remain available for TVDB's single token refresh.
    pub(crate) async fn send_with_rate_limit_retry(
        &self,
        method: Method,
        path: &str,
        mut configure: impl FnMut(RequestBuilder) -> RequestBuilder,
    ) -> AppResult<ProviderResponse<'_>> {
        let url = format!("{}{path}", self.base_url);
        let mut attempt = 0;
        loop {
            let permit = self
                .rate_limiter
                .acquire(self.cancel_rx.as_ref())
                .await
                .ok_or_else(|| self.cancelled())?;
            let request = configure(self.client.request(method.clone(), &url));
            let response = self
                .cancellable(request.send())
                .await?
                .map_err(|error| classify_upstream_request_error(self.name, error))?;
            if response.status() != StatusCode::TOO_MANY_REQUESTS {
                return Ok(ProviderResponse {
                    http: self,
                    response,
                    _permit: permit,
                });
            }

            let delay = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| parse_retry_after(value.to_str().ok()?, Utc::now()))
                .unwrap_or_else(|| retry_backoff(attempt));
            // Exercise the same retry schedule on a millisecond scale in HTTP tests.
            #[cfg(test)]
            let delay = delay / 100;
            // Publish the shared cooldown before releasing capacity so a queued
            // worker cannot acquire the permit and recheck before seeing it.
            self.rate_limiter.record_rate_limit(delay);
            drop(permit);
            tracing::warn!(
                provider = self.name,
                attempt = attempt + 1,
                delay_ms = delay.as_millis() as u64,
                "Metadata provider returned HTTP 429"
            );
            if attempt == MAX_RETRIES {
                return Err(classify_upstream_http_status(self.name, response.status()));
            }
            attempt += 1;
            // Reacquiring sleeps until the shared deadline, including any
            // extension by a sibling. No permit is held during that wait.
        }
    }
}

/// Keep the request in flight through body consumption. Dropping a rejected
/// response frees capacity before TVDB logs in again.
pub(crate) struct ProviderResponse<'a> {
    http: &'a ProviderHttp,
    response: Response,
    _permit: SemaphorePermit<'a>,
}

impl ProviderResponse<'_> {
    pub(crate) fn status(&self) -> StatusCode {
        self.response.status()
    }

    pub(crate) async fn decode_json<T: DeserializeOwned>(self) -> AppResult<T> {
        if !self.status().is_success() {
            return Err(classify_upstream_http_status(self.http.name, self.status()));
        }
        self.http
            .cancellable(self.response.json())
            .await?
            .map_err(|error| classify_upstream_parse_error(self.http.name, error))
    }
}

/// Build or reuse a 30s metadata HTTP client, falling back to a direct
/// connection if the configured proxy URL is invalid.
fn metadata_http_client(proxy_url: Option<&str>, provider_name: &str) -> Client {
    shared_http_client(proxy_url, Duration::from_secs(30)).unwrap_or_else(|error| {
        tracing::warn!(
            error = %error.without_url(),
            "Invalid metadata proxy for {provider_name}, connecting directly"
        );
        shared_http_client(None, Duration::from_secs(30)).unwrap_or_else(|_| Client::new())
    })
}

pub(crate) fn provider_year(year: Option<&str>, date: Option<&str>) -> Option<i32> {
    year.and_then(|year| year.parse().ok())
        .or_else(|| date?.split('-').next()?.parse().ok())
}

pub(crate) fn normalized_search_key(value: &str) -> String {
    emby_core::chinese::normalize_simplified(value)
        .replace('：', ":")
        .nfd()
        .filter(|ch| !is_combining_mark(*ch))
        .map(|ch| {
            if ch.is_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Degrade the query in order, keeping the most specific version first.
pub fn title_search_candidates(cleaned_title: &str) -> Vec<String> {
    static SUFFIX: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)(?:(?:[\s._-]+(?:season|part|s)\s*|[\s_-]+)[0-9]{1,3}|[\s._-]*第[0-9零〇一二三四五六七八九十百两兩]+[季部篇])$",
        ).ok()
    });
    static WORDS: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?P<cjk>[\p{Han}\p{Hiragana}\p{Katakana}\p{Hangul}]+)|(?P<latin>\p{Latin}+)|[0-9]+",
        )
        .ok()
    });

    let title = cleaned_title.trim();
    let base = SUFFIX
        .as_ref()
        .and_then(|re| re.find(title))
        .map_or(title, |suffix| title[..suffix.start()].trim());
    let mut candidates = Vec::new();
    let mut add = |value: &str| {
        if !value.is_empty() && !candidates.iter().any(|v: &String| v == value) {
            candidates.push(value.to_owned());
        }
    };
    add(title);
    add(base);
    if let Some(words) = WORDS.as_ref() {
        let (cjk, latin) = split_bilingual_title(base, words);
        if !cjk.is_empty() && !latin.is_empty() {
            add(&cjk);
            add(&latin);
        }
    }
    candidates
}

fn split_bilingual_title(title: &str, words: &regex::Regex) -> (String, String) {
    let mut cjk = String::new();
    let mut latin = Vec::new();
    let mut has_cjk = false;
    for word in words.captures_iter(title) {
        if let Some(value) = word.name("latin") {
            latin.push(value.as_str());
        } else {
            has_cjk |= word.name("cjk").is_some();
            cjk.push_str(&word[0]);
        }
    }
    if !has_cjk {
        cjk.clear();
    }
    (cjk, latin.join(" "))
}

pub(crate) const MIN_AUTO_MATCH_SCORE: i32 = 600;

fn title_score(query: &str, name: &str) -> i32 {
    if query.is_empty() || name.is_empty() {
        return 0;
    }
    if query == name {
        return 1000;
    }
    let (short, long) = if query.len() <= name.len() {
        (query, name)
    } else {
        (name, query)
    };
    let length = short.chars().count();
    if let Some(tail) = long.strip_prefix(short)
        && ((length >= 3 && tail.starts_with(' ') && !matches!(short, "the" | "and"))
            || (length >= 2 && emby_core::chinese::contains_hanzi(short)))
    {
        return 700;
    }
    // Bound the quadratic fuzzy comparison for user-supplied titles.
    if length >= 4 && long.len() <= 512 {
        let similarity = strsim::normalized_levenshtein(query, name);
        if similarity >= 0.8 {
            return (similarity * 900.0) as i32;
        }
    }
    0
}

pub(crate) fn score_search_result(
    query: &MetadataSearchQuery,
    result: &MetadataSearchResult,
) -> i32 {
    let key = normalized_search_key(&query.name);
    let title = [
        result.name.as_str(),
        result.original_name.as_deref().unwrap_or_default(),
    ]
    .into_iter()
    .chain(result.alternate_names.iter().map(String::as_str))
    .map(|name| title_score(&key, &normalized_search_key(name)))
    .max()
    .unwrap_or_default();
    let year = result
        .year
        .or_else(|| provider_year(None, result.premiere_date.as_deref()));
    match query.year.zip(year).map(|(a, b)| a.abs_diff(b)) {
        Some(0) if title > 0 => title + 150,
        Some(1) if title > 0 => title + 75,
        Some(2..) => title - 500,
        _ => title,
    }
}

pub(crate) fn sort_search_results(
    query: &MetadataSearchQuery,
    results: &mut Vec<MetadataSearchResult>,
) {
    let mut scored: Vec<_> = results
        .drain(..)
        .map(|hit| (score_search_result(query, &hit), hit))
        .collect();
    scored.sort_by(|(a, left), (b, right)| b.cmp(a).then_with(|| left.name.cmp(&right.name)));
    results.extend(scored.into_iter().map(|(_, hit)| hit));
}

/// The type of media being scraped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaType {
    Movie,
    Series,
    Season,
    Episode,
    Person,
}

/// Query parameters for searching metadata.
#[derive(Debug, Clone, Default)]
pub struct MetadataSearchQuery {
    pub name: String,
    pub year: Option<i32>,
    pub media_type: Option<MediaType>,
    /// External IDs to match (e.g. {"Imdb": "tt0468569"})
    pub provider_ids: HashMap<String, String>,

    pub language: Option<String>,
    /// Whether to include adult content when searching (EnableAdultMetadata).
    pub include_adult: bool,
}

/// A search result from a metadata provider.
#[derive(Debug, Clone, Default)]
pub struct MetadataSearchResult {
    pub provider_name: String,
    pub external_id: String,
    pub name: String,
    pub original_name: Option<String>,
    pub alternate_names: Vec<String>,
    pub year: Option<i32>,
    pub premiere_date: Option<String>,
    pub overview: Option<String>,
    pub image_url: Option<String>,
    pub provider_ids: HashMap<String, String>,
}

/// Full metadata result from a provider.
#[derive(Debug, Clone, Default)]
pub struct MetadataResult {
    /// Imported sidecar locks apply to lower-priority providers and future refreshes.
    pub lock_data: bool,
    pub locked_fields: Vec<String>,

    // Core fields
    pub title: Option<String>,
    pub original_title: Option<String>,
    pub sort_title: Option<String>,
    pub overview: Option<String>,
    pub tagline: Option<String>,
    pub year: Option<i32>,
    pub premiere_date: Option<String>,
    pub end_date: Option<String>,
    pub status: Option<String>,
    pub runtime_minutes: Option<i32>,

    // Ratings
    pub community_rating: Option<f32>,
    pub official_rating: Option<String>,

    // Classification
    pub genres: Vec<String>,
    pub tags: Vec<String>,
    pub studios: Vec<String>,
    pub production_locations: Vec<String>,

    // People
    pub directors: Vec<PersonInfo>,
    pub writers: Vec<PersonInfo>,
    pub actors: Vec<PersonInfo>,

    // External IDs
    pub provider_ids: HashMap<String, String>,

    // Collection membership (TMDB belongs_to_collection for movies)
    pub collection_id: Option<String>,
    pub collection_name: Option<String>,

    /// A person portrait or an episode still supplied with the metadata.
    pub primary_image_url: Option<String>,

    // Season-specific
    pub season_number: Option<i32>,

    // Episode-specific
    pub episode_number: Option<i32>,
}

/// A remote episode discovered while loading a complete series catalogue.
///
/// This is deliberately separate from [`MetadataResult`]: a library scan
/// persists only media files, while Emby's Missing and Upcoming endpoints also
/// need episodes which have no local file yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EpisodeCatalogEntry {
    pub season_number: i32,
    pub episode_number: i32,
    pub name: Option<String>,
    pub overview: Option<String>,
    /// Provider date in `YYYY-MM-DD` form.
    pub premiere_date: Option<String>,
    pub production_year: Option<i32>,
}

/// A person (actor, director, etc.) from metadata.
#[derive(Debug, Clone, Default)]
pub struct PersonInfo {
    pub name: String,
    pub role: Option<String>,
    pub order: Option<i32>,
    pub image_url: Option<String>,
    pub provider_ids: HashMap<String, String>,
}

/// Remote image information from a provider.
#[derive(Debug, Clone)]
pub struct RemoteImageResult {
    pub url: String,
    pub thumbnail_url: Option<String>,
    pub image_type: String, // "Primary", "Backdrop", "Logo", etc.
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub language: Option<String>,
    pub provider_name: String,
    pub rating: Option<f64>,
    pub vote_count: Option<u32>,
}

/// The core trait that all metadata providers must implement.
#[async_trait]
pub trait MetadataProvider: Send + Sync {
    /// Provider display name (e.g. "TheMovieDb")
    fn name(&self) -> &str;

    /// Provider priority — lower number = higher priority in merge chain.
    /// NFO = 0, manual edit = 1, TMDB = 2, TVDB = 3, Douban = 10
    fn priority(&self) -> u32;

    /// Whether this provider supports the given media type.
    fn supports(&self, media_type: MediaType) -> bool;

    fn posterizarr(&self) -> Option<&crate::posterizarr::PosterizarrImageFetcher> {
        None
    }

    /// Reuse the originating client for TMDB's separate collection endpoints.
    fn tmdb_collection_provider(&self) -> Option<&crate::tmdb::TmdbProvider> {
        None
    }

    /// Search for matching items by name/year.
    async fn search(&self, query: &MetadataSearchQuery) -> AppResult<Vec<MetadataSearchResult>>;

    /// Fetch full metadata for a specific external ID.
    async fn get_metadata(
        &self,
        external_id: &str,
        media_type: MediaType,
        language: Option<&str>,
    ) -> AppResult<MetadataResult>;

    /// Fetch available images for a specific external ID.
    async fn get_images(
        &self,
        external_id: &str,
        media_type: MediaType,
    ) -> AppResult<Vec<RemoteImageResult>>;

    /// Load a full remote episode catalogue for a series.
    ///
    /// Most providers do not expose episode catalogues, so the default keeps
    /// those providers out of the Missing/Upcoming persistence path. Series
    /// providers that do support it return all numbered episodes, including
    /// specials when their remote service provides them.
    async fn get_episode_catalog(
        &self,
        _external_id: &str,
        _language: Option<&str>,
    ) -> AppResult<Vec<EpisodeCatalogEntry>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod retry_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_queries_are_ordered_and_deduplicated() {
        for suffix in [" 2", " 第二季", "第二部", " Season 2", " S2", " Part 2"] {
            let title = format!("进击的巨人{suffix}");
            assert_eq!(
                title_search_candidates(&title),
                [title.as_str(), "进击的巨人"]
            );
        }
        assert_eq!(
            title_search_candidates("沙丘 Dune"),
            ["沙丘 Dune", "沙丘", "Dune"]
        );
        assert_eq!(
            title_search_candidates("沙丘2 Dune Part Two S2"),
            [
                "沙丘2 Dune Part Two S2",
                "沙丘2 Dune Part Two",
                "沙丘2",
                "Dune Part Two"
            ]
        );
        for title in [
            "Blade Runner 2049",
            "99.9",
            "0.5的男人",
            "2001 A Space Odyssey",
        ] {
            assert_eq!(title_search_candidates(title), [title]);
        }
        assert!(title_search_candidates("  ").is_empty());
    }

    #[test]
    fn confidence_requires_a_similar_title_and_compatible_release_year() {
        let query = MetadataSearchQuery {
            name: "Inception".into(),
            year: Some(2010),
            ..Default::default()
        };
        let score = |name: &str, year| {
            score_search_result(
                &query,
                &MetadataSearchResult {
                    name: name.into(),
                    year,
                    original_name: None,
                    alternate_names: Vec::new(),
                    provider_name: "test".into(),
                    external_id: "1".into(),
                    premiere_date: None,
                    overview: None,
                    image_url: None,
                    provider_ids: HashMap::new(),
                },
            )
        };
        for title in ["Inception", "Inception: Extended", "Incepton"] {
            for year in [None, Some(2009), Some(2010), Some(2011)] {
                assert!(score(title, year) >= MIN_AUTO_MATCH_SCORE);
            }
        }
        for title in ["", "Other Film", "The Inception Files"] {
            assert!(score(title, Some(2010)) < MIN_AUTO_MATCH_SCORE);
        }
        assert!(score("Inception", Some(1980)) < MIN_AUTO_MATCH_SCORE);
    }

    #[test]
    fn search_scoring_normalizes_traditional_chinese_and_alternate_names() {
        assert_eq!(normalized_search_key("進擊的巨人"), "进击的巨人");
        assert_eq!(normalized_search_key("全面啟動"), "全面启动");
        let query = MetadataSearchQuery {
            name: "全面启动".into(),
            year: Some(2010),
            ..Default::default()
        };
        let result = MetadataSearchResult {
            provider_name: "TheMovieDb".into(),
            external_id: "27205".into(),
            name: "盗梦空间".into(),
            original_name: Some("Inception".into()),
            alternate_names: vec!["全面啟動".into()],
            year: Some(2010),
            ..Default::default()
        };
        assert!(score_search_result(&query, &result) >= MIN_AUTO_MATCH_SCORE);
    }

    #[test]
    fn parse_retry_after_seconds_and_invalid_values() {
        let now = Utc::now();
        for (value, seconds) in [
            ("5", 5),
            ("0", 0),
            (" 30 ", 30),
            ("86400", 30),
            ("999999999999999999999999", 30),
        ] {
            let expected = Duration::from_secs(seconds);
            assert_eq!(parse_retry_after(value, now), Some(expected));
        }
        for value in ["", "-1", "+1", "0.5", "later", "5 seconds"] {
            assert_eq!(parse_retry_after(value, now), None);
        }
    }

    #[test]
    fn parse_retry_after_clamps_future_and_past_http_dates() {
        let now = DateTime::parse_from_rfc3339("1994-11-06T08:49:30Z")
            .unwrap()
            .with_timezone(&Utc);
        for (value, seconds) in [
            ("Sun, 06 Nov 1994 08:49:37 GMT", 7),
            ("Sun, 06 Nov 1994 08:49:29 GMT", 0),
            ("Sun, 06 Nov 1994 09:49:30 GMT", 30),
        ] {
            let expected = Duration::from_secs(seconds);
            assert_eq!(parse_retry_after(value, now), Some(expected));
        }
    }

    #[test]
    fn retry_backoff_bounds_exponential_delay_and_jitter() {
        for (attempt, seconds) in [(0, 1), (1, 2), (2, 4), (3, 4)] {
            let base = Duration::from_secs(seconds);
            let range = base..base + Duration::from_millis(250);
            assert!(range.contains(&retry_backoff(attempt)));
        }
    }

    #[test]
    fn provider_year_prefers_parseable_years_and_accepts_partial_dates() {
        assert_eq!(provider_year(Some("2022"), Some("2021-01-01")), Some(2022));
        assert_eq!(provider_year(Some("bad"), Some("2021-01")), Some(2021));
        assert_eq!(provider_year(None, Some("42")), Some(42));
        assert_eq!(provider_year(Some(" 2022"), Some("unknown")), None);
    }

    #[test]
    fn upstream_http_status_classification_avoids_500_and_401_logout() {
        let unauth = classify_upstream_http_status("TMDB", StatusCode::UNAUTHORIZED);
        assert!(matches!(unauth, AppError::ValidationError(_)));
        assert!(unauth.to_string().contains("401"));

        let forbidden = classify_upstream_http_status("TVDB", StatusCode::FORBIDDEN);
        assert!(matches!(forbidden, AppError::ValidationError(_)));

        let rate_limited = classify_upstream_http_status("TMDB", StatusCode::TOO_MANY_REQUESTS);
        assert!(matches!(rate_limited, AppError::ServiceUnavailable(_)));

        let bad_gw = classify_upstream_http_status("FanArt", StatusCode::INTERNAL_SERVER_ERROR);
        assert!(matches!(bad_gw, AppError::BadGateway(_)));

        let not_found = classify_upstream_http_status("TMDB", StatusCode::NOT_FOUND);
        assert!(matches!(not_found, AppError::BadGateway(_)));
    }
}
