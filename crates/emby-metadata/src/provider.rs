//! MetadataProvider trait — the plugin interface for all metadata sources.
//!
//! Implement this trait to add a new metadata provider (TMDB, TVDB, Douban, etc.).
//! Providers are registered in AppState and called by the scraping engine.

use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use emby_core::error::{AppError, AppResult};
use reqwest::{Client, RequestBuilder, Response};
use serde::de::DeserializeOwned;
use tokio::sync::{Semaphore, SemaphorePermit};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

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

pub(crate) async fn acquire_provider_permit<'a>(
    provider: &str,
    semaphore: &'a Semaphore,
) -> AppResult<SemaphorePermit<'a>> {
    semaphore
        .acquire()
        .await
        .map_err(|_| AppError::ServiceUnavailable(format!("{provider} 并发限流队列暂不可用")))
}

/// Leave the status available for TVDB's single retry on an expired token.
pub(crate) async fn send_request(provider: &str, request: RequestBuilder) -> AppResult<Response> {
    request
        .send()
        .await
        .map_err(|error| classify_upstream_request_error(provider, error))
}

pub(crate) async fn decode_json<T: DeserializeOwned>(
    provider: &str,
    response: Response,
) -> AppResult<T> {
    if !response.status().is_success() {
        return Err(classify_upstream_http_status(provider, response.status()));
    }
    response
        .json()
        .await
        .map_err(|error| classify_upstream_parse_error(provider, error))
}

/// Build or reuse a 30s metadata HTTP client, falling back to a direct
/// connection if the configured proxy URL is invalid.
pub(crate) fn metadata_http_client(proxy_url: Option<&str>, provider_name: &str) -> Client {
    shared_http_client(proxy_url, Duration::from_secs(30)).unwrap_or_else(|error| {
        tracing::warn!(%error, "Invalid metadata proxy; {provider_name} will connect directly");
        shared_http_client(None, Duration::from_secs(30)).unwrap_or_else(|_| Client::new())
    })
}

pub(crate) fn provider_year(year: Option<&str>, date: Option<&str>) -> Option<i32> {
    year.and_then(|year| year.parse().ok())
        .or_else(|| date?.split('-').next()?.parse().ok())
}

pub(crate) fn normalized_search_key(value: &str) -> String {
    value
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

fn search_tokens(value: &str) -> Vec<&str> {
    value
        .split_whitespace()
        .filter(|token| token.len() > 1)
        .collect()
}

pub(crate) fn score_search_result(
    query: &MetadataSearchQuery,
    result: &MetadataSearchResult,
) -> i32 {
    let query_key = normalized_search_key(&query.name);
    let name_key = normalized_search_key(&result.name);
    let original_key = result
        .original_name
        .as_deref()
        .map(normalized_search_key)
        .unwrap_or_default();

    let mut score = 0;
    if name_key == query_key || original_key == query_key {
        score += 1_000;
    } else if name_key.contains(&query_key) || original_key.contains(&query_key) {
        score += 450;
    } else if query_key.contains(&name_key) && !name_key.is_empty() {
        score += 250;
    }

    let query_tokens = search_tokens(&query_key);
    let result_key = format!("{name_key} {original_key}");
    let result_tokens = search_tokens(&result_key);
    for token in &query_tokens {
        if result_tokens.iter().any(|candidate| candidate == token) {
            score += 50;
        }
    }

    if let (Some(query_year), Some(result_year)) = (query.year, result.year) {
        if query_year == result_year {
            score += 300;
        } else {
            score -= (query_year - result_year).abs().min(25) * 10;
        }
    }

    score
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
#[derive(Debug, Clone)]
pub struct MetadataSearchResult {
    pub provider_name: String,
    pub external_id: String,
    pub name: String,
    pub original_name: Option<String>,
    pub year: Option<i32>,
    pub premiere_date: Option<String>,
    pub overview: Option<String>,
    pub image_url: Option<String>,
    pub provider_ids: HashMap<String, String>,
}

/// Full metadata result from a provider.
#[derive(Debug, Clone, Default)]
pub struct MetadataResult {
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

    /// A provider-specific primary image URL. Used by canonical person
    /// materialization; title artwork continues to use `get_images`.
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
mod tests {
    use super::*;
    use reqwest::StatusCode;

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
