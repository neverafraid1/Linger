//! TMDB (The Movie Database) metadata provider.
//!
//! API docs: https://developer.themoviedb.org/docs
//! Rate limit: ~40 requests/10 seconds per API key

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use emby_core::error::{AppError, AppResult};
use futures_util::{StreamExt, TryStreamExt, stream};
use reqwest::Client;
use serde::Deserialize;
use tokio::sync::Semaphore;
use tracing::debug;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

use crate::provider::{
    EpisodeCatalogEntry, MediaType, MetadataProvider, MetadataResult, MetadataSearchQuery,
    MetadataSearchResult, PersonInfo, RemoteImageResult, shared_http_client,
    validate_numeric_external_id,
};

const TMDB_BASE: &str = "https://api.themoviedb.org/3";
const TMDB_IMAGE_BASE: &str = "https://image.tmdb.org/t/p";

pub struct TmdbProvider {
    client: Client,
    api_key: String,
    /// true = JWT Bearer token (v4 Read Access Token)
    /// false = v3 API key (short string, use ?api_key= param)
    use_bearer: bool,
    rate_limiter: Arc<Semaphore>,
    language: String,
    country_code: String,
}

impl TmdbProvider {
    pub fn new(api_key: String, max_concurrent: usize) -> Self {
        Self::with_proxy(api_key, max_concurrent, None)
    }

    pub fn with_proxy(api_key: String, max_concurrent: usize, proxy_url: Option<&str>) -> Self {
        let client =
            shared_http_client(proxy_url, Duration::from_secs(30)).unwrap_or_else(|error| {
                tracing::warn!(%error, "Invalid metadata proxy; TMDB will connect directly");
                shared_http_client(None, Duration::from_secs(30)).unwrap_or_else(|_| Client::new())
            });

        // JWT tokens start with "eyJ" (base64 of `{"`)
        let use_bearer = api_key.starts_with("eyJ");

        Self {
            client,
            api_key,
            use_bearer,
            rate_limiter: Arc::new(Semaphore::new(max_concurrent.max(1))),
            language: "zh-CN".into(),
            country_code: "US".into(),
        }
    }

    /// Reuse an application-wide provider gate when callers may construct
    /// short-lived clients for different request paths.
    pub fn with_shared_rate_limiter(mut self, rate_limiter: Arc<Semaphore>) -> Self {
        self.rate_limiter = rate_limiter;
        self
    }

    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        let lang = language.into();
        if !lang.trim().is_empty() {
            self.language = lang;
        }
        self
    }

    pub fn with_country(mut self, country_code: impl Into<String>) -> Self {
        let country = country_code.into();
        let trimmed = country.trim();
        if !trimmed.is_empty() {
            self.country_code = trimmed.to_ascii_uppercase();
        }
        self
    }

    async fn get<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        params: &[(&str, &str)],
    ) -> AppResult<T> {
        let _permit = self
            .rate_limiter
            .acquire()
            .await
            .map_err(|_| AppError::InternalError("TMDB rate limiter closed".into()))?;

        let url = format!("{TMDB_BASE}{path}");
        debug!("TMDB GET {url}");

        let req = if self.use_bearer {
            // v4 Read Access Token — Bearer header，不需要 api_key 参数
            self.client
                .get(&url)
                .header("Authorization", format!("Bearer {}", self.api_key))
                .query(params)
        } else {
            // v3 API key — ?api_key= 参数
            let mut query = vec![("api_key", self.api_key.as_str())];
            query.extend_from_slice(params);
            self.client.get(&url).query(&query)
        };

        let resp = req
            .send()
            .await
            .map_err(|e| AppError::InternalError(format!("TMDB request failed: {e}")))?;

        if !resp.status().is_success() {
            return Err(AppError::InternalError(format!(
                "TMDB returned HTTP {}",
                resp.status()
            )));
        }

        resp.json::<T>()
            .await
            .map_err(|e| AppError::InternalError(format!("TMDB JSON parse error: {e}")))
    }

    fn image_url(path: &str, size: &str) -> String {
        format!("{TMDB_IMAGE_BASE}/{size}{path}")
    }

    /// TMDB exposes movie collections through a separate API family. They are
    /// Emby BoxSet items, not ordinary movies, so keep this explicit rather
    /// than pretending a collection is a film during metadata application.
    pub async fn search_collection(
        &self,
        query: &MetadataSearchQuery,
    ) -> AppResult<Vec<MetadataSearchResult>> {
        #[derive(Deserialize)]
        struct SearchResponse {
            results: Vec<TmdbCollectionSearchItem>,
        }
        #[derive(Deserialize)]
        struct TmdbCollectionSearchItem {
            id: i64,
            name: Option<String>,
            overview: Option<String>,
            poster_path: Option<String>,
        }

        let normalized_query = query.name.replace('：', ":");
        let params = [
            ("query", normalized_query.as_str()),
            ("language", self.language.as_str()),
        ];
        let response: SearchResponse = self.get("/search/collection", &params).await?;

        Ok(response
            .results
            .into_iter()
            .map(|item| {
                let mut provider_ids = HashMap::new();
                provider_ids.insert("Tmdb".into(), item.id.to_string());
                MetadataSearchResult {
                    provider_name: self.name().into(),
                    external_id: item.id.to_string(),
                    name: item.name.unwrap_or_default(),
                    original_name: None,
                    year: None,
                    premiere_date: None,
                    overview: item.overview,
                    image_url: item
                        .poster_path
                        .as_deref()
                        .map(|path| Self::image_url(path, "original")),
                    provider_ids,
                }
            })
            .collect())
    }

    pub async fn get_collection_metadata(
        &self,
        external_id: &str,
        language: Option<&str>,
    ) -> AppResult<MetadataResult> {
        let external_id = validate_numeric_external_id(external_id, "TMDB collection")?;
        #[derive(Deserialize)]
        struct TmdbCollectionDetail {
            id: i64,
            name: Option<String>,
            overview: Option<String>,
        }

        let language = language.unwrap_or(&self.language);
        let endpoint = format!("/collection/{external_id}");
        let detail: TmdbCollectionDetail = self.get(&endpoint, &[("language", language)]).await?;
        let mut provider_ids = HashMap::new();
        provider_ids.insert("Tmdb".into(), detail.id.to_string());

        Ok(MetadataResult {
            provider_name: self.name().into(),
            priority: self.priority(),
            title: detail.name,
            overview: detail.overview,
            provider_ids,
            ..Default::default()
        })
    }

    pub async fn get_collection_images(
        &self,
        external_id: &str,
    ) -> AppResult<Vec<RemoteImageResult>> {
        let external_id = validate_numeric_external_id(external_id, "TMDB collection")?;
        #[derive(Deserialize)]
        struct ImagesResponse {
            #[serde(default)]
            posters: Vec<TmdbImage>,
            #[serde(default)]
            backdrops: Vec<TmdbImage>,
        }
        #[derive(Deserialize)]
        struct TmdbImage {
            file_path: String,
            width: Option<u32>,
            height: Option<u32>,
            iso_639_1: Option<String>,
            vote_average: Option<f64>,
            vote_count: Option<u32>,
        }

        let endpoint = format!("/collection/{external_id}/images");
        let response: ImagesResponse = self.get(&endpoint, &[]).await?;
        let mut images = Vec::with_capacity(response.posters.len() + response.backdrops.len());
        for image in response.posters {
            images.push(RemoteImageResult {
                url: Self::image_url(&image.file_path, "original"),
                thumbnail_url: Some(Self::image_url(&image.file_path, "w500")),
                image_type: "Primary".into(),
                width: image.width,
                height: image.height,
                language: image.iso_639_1,
                provider_name: self.name().into(),
                rating: image.vote_average,
                vote_count: image.vote_count,
            });
        }
        for image in response.backdrops {
            images.push(RemoteImageResult {
                url: Self::image_url(&image.file_path, "original"),
                thumbnail_url: Some(Self::image_url(&image.file_path, "w1280")),
                image_type: "Backdrop".into(),
                width: image.width,
                height: image.height,
                language: image.iso_639_1,
                provider_name: self.name().into(),
                rating: image.vote_average,
                vote_count: image.vote_count,
            });
        }
        Ok(images)
    }

    fn parse_season_external_id(external_id: &str) -> AppResult<(&str, &str)> {
        let parts: Vec<&str> = external_id
            .split([':', '/', '|'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if parts.len() != 2 {
            return Err(AppError::ValidationError(
                "TMDB season id must be series_id:season_number".into(),
            ));
        }
        Ok((
            validate_numeric_external_id(parts[0], "TMDB series")?,
            validate_numeric_external_id(parts[1], "TMDB season")?,
        ))
    }

    fn parse_episode_external_id(external_id: &str) -> AppResult<(&str, &str, &str)> {
        let parts: Vec<&str> = external_id
            .split([':', '/', '|'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if parts.len() != 3 {
            return Err(AppError::ValidationError(
                "TMDB episode id must be series_id:season_number:episode_number".into(),
            ));
        }
        Ok((
            validate_numeric_external_id(parts[0], "TMDB series")?,
            validate_numeric_external_id(parts[1], "TMDB season")?,
            validate_numeric_external_id(parts[2], "TMDB episode")?,
        ))
    }

    async fn get_season_metadata(
        &self,
        external_id: &str,
        language: &str,
    ) -> AppResult<MetadataResult> {
        let (series_id, season_number) = Self::parse_season_external_id(external_id)?;
        let endpoint = format!("/tv/{series_id}/season/{season_number}");
        let params = [
            ("language", language),
            ("append_to_response", "external_ids"),
        ];

        #[derive(Deserialize, Default)]
        struct TmdbSeasonDetail {
            id: i64,
            name: Option<String>,
            overview: Option<String>,
            air_date: Option<String>,
            season_number: Option<i32>,
            external_ids: Option<TmdbExternalIds>,
        }
        #[derive(Deserialize, Default)]
        struct TmdbExternalIds {
            tvdb_id: Option<i64>,
        }

        let mut detail: TmdbSeasonDetail = self.get(&endpoint, &params).await?;
        for fallback_lang in fallback_languages(language) {
            let needs_title = detail.name.as_deref().is_none_or(|v| v.trim().is_empty());
            let needs_overview = detail
                .overview
                .as_deref()
                .is_none_or(|v| v.trim().is_empty());
            if !needs_title && !needs_overview {
                break;
            }
            if let Ok(fallback) = self
                .get::<TmdbSeasonDetail>(&endpoint, &[("language", fallback_lang)])
                .await
            {
                if needs_title
                    && fallback
                        .name
                        .as_deref()
                        .is_some_and(|v| !v.trim().is_empty())
                {
                    detail.name = fallback.name;
                }
                if needs_overview
                    && fallback
                        .overview
                        .as_deref()
                        .is_some_and(|v| !v.trim().is_empty())
                {
                    detail.overview = fallback.overview;
                }
            }
        }
        let mut provider_ids = HashMap::new();
        provider_ids.insert("Tmdb".into(), detail.id.to_string());
        provider_ids.insert("TmdbSeries".into(), series_id.to_string());
        if let Some(ext) = detail.external_ids {
            if let Some(tvdb) = ext.tvdb_id {
                provider_ids.insert("Tvdb".into(), tvdb.to_string());
            }
        }

        Ok(MetadataResult {
            provider_name: self.name().into(),
            priority: self.priority(),
            title: detail.name,
            overview: detail.overview,
            premiere_date: detail.air_date,
            season_number: detail.season_number,
            provider_ids,
            ..Default::default()
        })
    }

    async fn get_episode_metadata(
        &self,
        external_id: &str,
        language: &str,
    ) -> AppResult<MetadataResult> {
        let (series_id, season_number, episode_number) =
            Self::parse_episode_external_id(external_id)?;
        let endpoint = format!("/tv/{series_id}/season/{season_number}/episode/{episode_number}");
        let params = [
            ("language", language),
            ("append_to_response", "credits,external_ids"),
        ];

        #[derive(Deserialize, Default)]
        struct TmdbEpisodeDetail {
            id: i64,
            name: Option<String>,
            overview: Option<String>,
            air_date: Option<String>,
            runtime: Option<i32>,
            vote_average: Option<f32>,
            season_number: Option<i32>,
            episode_number: Option<i32>,
            credits: Option<TmdbEpisodeCredits>,
            external_ids: Option<TmdbEpisodeExternalIds>,
        }
        #[derive(Deserialize, Default)]
        struct TmdbEpisodeCredits {
            #[serde(default)]
            guest_stars: Vec<TmdbGuestStar>,
            #[serde(default)]
            crew: Vec<TmdbCrewMember>,
        }
        #[derive(Deserialize)]
        struct TmdbGuestStar {
            name: String,
            character: Option<String>,
            order: Option<i32>,
            profile_path: Option<String>,
            id: i64,
        }
        #[derive(Deserialize)]
        struct TmdbCrewMember {
            name: String,
            job: Option<String>,
            profile_path: Option<String>,
            id: i64,
        }
        #[derive(Deserialize, Default)]
        struct TmdbEpisodeExternalIds {
            imdb_id: Option<String>,
            tvdb_id: Option<i64>,
        }

        let mut detail: TmdbEpisodeDetail = self.get(&endpoint, &params).await?;
        for fallback_lang in fallback_languages(language) {
            let needs_title = detail.name.as_deref().is_none_or(|v| v.trim().is_empty());
            let needs_overview = detail
                .overview
                .as_deref()
                .is_none_or(|v| v.trim().is_empty());
            if !needs_title && !needs_overview {
                break;
            }
            #[derive(Deserialize, Default)]
            struct FallbackEpisodeText {
                name: Option<String>,
                overview: Option<String>,
            }
            if let Ok(fallback) = self
                .get::<FallbackEpisodeText>(&endpoint, &[("language", fallback_lang)])
                .await
            {
                if needs_title
                    && fallback
                        .name
                        .as_deref()
                        .is_some_and(|v| !v.trim().is_empty())
                {
                    detail.name = fallback.name;
                }
                if needs_overview
                    && fallback
                        .overview
                        .as_deref()
                        .is_some_and(|v| !v.trim().is_empty())
                {
                    detail.overview = fallback.overview;
                }
            }
        }
        let mut provider_ids = HashMap::new();
        provider_ids.insert("Tmdb".into(), detail.id.to_string());
        provider_ids.insert("TmdbSeries".into(), series_id.to_string());
        if let Some(ext) = detail.external_ids {
            if let Some(imdb) = ext.imdb_id {
                provider_ids.insert("Imdb".into(), imdb);
            }
            if let Some(tvdb) = ext.tvdb_id {
                provider_ids.insert("Tvdb".into(), tvdb.to_string());
            }
        }

        let credits = detail.credits.unwrap_or_default();
        let actors = credits
            .guest_stars
            .into_iter()
            .take(20)
            .map(|c| PersonInfo {
                name: c.name,
                role: c.character,
                order: c.order,
                image_url: c
                    .profile_path
                    .as_deref()
                    .map(|p| Self::image_url(p, "w185")),
                provider_ids: {
                    let mut m = HashMap::new();
                    m.insert("Tmdb".into(), c.id.to_string());
                    m
                },
            })
            .collect();
        let directors = credits
            .crew
            .iter()
            .filter(|c| c.job.as_deref() == Some("Director"))
            .map(|c| PersonInfo {
                name: c.name.clone(),
                role: Some("Director".into()),
                order: None,
                image_url: c
                    .profile_path
                    .as_deref()
                    .map(|p| Self::image_url(p, "w185")),
                provider_ids: {
                    let mut m = HashMap::new();
                    m.insert("Tmdb".into(), c.id.to_string());
                    m
                },
            })
            .collect();
        let writers = credits
            .crew
            .iter()
            .filter(|c| {
                matches!(
                    c.job.as_deref(),
                    Some("Writer") | Some("Screenplay") | Some("Story")
                )
            })
            .map(|c| PersonInfo {
                name: c.name.clone(),
                role: c.job.clone(),
                order: None,
                image_url: c
                    .profile_path
                    .as_deref()
                    .map(|p| Self::image_url(p, "w185")),
                provider_ids: {
                    let mut m = HashMap::new();
                    m.insert("Tmdb".into(), c.id.to_string());
                    m
                },
            })
            .collect();

        Ok(MetadataResult {
            provider_name: self.name().into(),
            priority: self.priority(),
            title: detail.name,
            overview: detail.overview,
            premiere_date: detail.air_date,
            runtime_minutes: detail.runtime,
            community_rating: detail.vote_average,
            season_number: detail.season_number,
            episode_number: detail.episode_number,
            actors,
            directors,
            writers,
            provider_ids,
            ..Default::default()
        })
    }

    fn search_score(query: &MetadataSearchQuery, result: &MetadataSearchResult) -> i32 {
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
}

fn normalized_search_key(value: &str) -> String {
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

fn localize_tmdb_genre(id: i64, fallback: &str, language: &str) -> String {
    if !language
        .split(['-', '_'])
        .next()
        .is_some_and(|lang| lang.eq_ignore_ascii_case("zh"))
    {
        return fallback.to_string();
    }

    match id {
        28 => "动作",
        12 => "冒险",
        16 => "动画",
        35 => "喜剧",
        80 => "犯罪",
        99 => "纪录",
        18 => "剧情",
        10751 => "家庭",
        14 => "奇幻",
        36 => "历史",
        27 => "恐怖",
        10402 => "音乐",
        9648 => "悬疑",
        10749 => "爱情",
        878 => "科幻",
        10770 => "电视电影",
        53 => "惊悚",
        10752 => "战争",
        37 => "西部",
        10759 => "动作冒险",
        10762 => "儿童",
        10763 => "新闻",
        10764 => "真人秀",
        10765 => "科幻奇幻",
        10766 => "肥皂剧",
        10767 => "脱口秀",
        10768 => "战争政治",
        _ => fallback,
    }
    .to_string()
}

#[async_trait]
impl MetadataProvider for TmdbProvider {
    fn name(&self) -> &str {
        "TheMovieDb"
    }
    fn priority(&self) -> u32 {
        2
    }

    fn supports(&self, media_type: MediaType) -> bool {
        matches!(
            media_type,
            MediaType::Movie
                | MediaType::Series
                | MediaType::Season
                | MediaType::Episode
                | MediaType::Person
        )
    }

    async fn search(&self, query: &MetadataSearchQuery) -> AppResult<Vec<MetadataSearchResult>> {
        let media_type = query.media_type.unwrap_or(MediaType::Movie);
        let search_language = query.language.as_deref().unwrap_or(&self.language);

        // Support direct manual identification by ProviderIds (Tmdb / Imdb),
        // even when Name is left blank in Emby / WebUI Identify dialogs.
        if let Some(tmdb_id) = query
            .provider_ids
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("tmdb"))
            .map(|(_, v)| v.trim())
            .filter(|v| !v.is_empty())
        {
            match self
                .get_metadata(tmdb_id, media_type, Some(search_language))
                .await
            {
                Ok(meta) => {
                    let external_id = meta
                        .provider_ids
                        .get("Tmdb")
                        .cloned()
                        .unwrap_or_else(|| tmdb_id.to_string());
                    return Ok(vec![MetadataSearchResult {
                        provider_name: self.name().into(),
                        external_id,
                        name: meta.title.unwrap_or_default(),
                        original_name: meta.original_title,
                        year: meta.year,
                        premiere_date: meta.premiere_date,
                        overview: meta.overview,
                        image_url: meta.primary_image_url,
                        provider_ids: meta.provider_ids,
                    }]);
                }
                Err(error) if query.name.trim().is_empty() => return Err(error),
                Err(_) => {}
            }
        }
        if let Some(imdb_id) = query
            .provider_ids
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("imdb"))
            .map(|(_, v)| v.trim())
            .filter(|v| !v.is_empty())
        {
            #[derive(Deserialize)]
            struct FindResponse {
                #[serde(default)]
                movie_results: Vec<TmdbFindItem>,
                #[serde(default)]
                tv_results: Vec<TmdbFindItem>,
                #[serde(default)]
                person_results: Vec<TmdbFindItem>,
            }
            #[derive(Deserialize)]
            struct TmdbFindItem {
                id: i64,
                title: Option<String>,
                name: Option<String>,
                original_title: Option<String>,
                original_name: Option<String>,
                overview: Option<String>,
                release_date: Option<String>,
                first_air_date: Option<String>,
                poster_path: Option<String>,
                profile_path: Option<String>,
            }
            let path = format!("/find/{}", urlencoding::encode(imdb_id));
            match self
                .get::<FindResponse>(
                    &path,
                    &[
                        ("external_source", "imdb_id"),
                        ("language", search_language),
                    ],
                )
                .await
            {
                Ok(found) => {
                    let list = match media_type {
                        MediaType::Movie => found.movie_results,
                        MediaType::Series => found.tv_results,
                        MediaType::Person => found.person_results,
                        MediaType::Season | MediaType::Episode => found.tv_results,
                    };
                    if !list.is_empty() || query.name.trim().is_empty() {
                        return Ok(list
                            .into_iter()
                            .map(|item| {
                                let name = item.title.or(item.name).unwrap_or_default();
                                let original_name = item.original_title.or(item.original_name);
                                let premiere_date = item.release_date.or(item.first_air_date);
                                let year = premiere_date
                                    .as_deref()
                                    .and_then(|d| d.split('-').next())
                                    .and_then(|y| y.parse().ok());
                                let image_url = item
                                    .poster_path
                                    .as_deref()
                                    .or(item.profile_path.as_deref())
                                    .map(|p| Self::image_url(p, "original"));
                                let mut provider_ids = HashMap::new();
                                provider_ids.insert("Tmdb".into(), item.id.to_string());
                                provider_ids.insert("Imdb".into(), imdb_id.to_string());
                                MetadataSearchResult {
                                    provider_name: self.name().into(),
                                    external_id: item.id.to_string(),
                                    name,
                                    original_name,
                                    year,
                                    premiere_date,
                                    overview: item.overview,
                                    image_url,
                                    provider_ids,
                                }
                            })
                            .collect());
                    }
                }
                Err(error) if query.name.trim().is_empty() => return Err(error),
                Err(_) => {}
            }
        }
        if query.name.trim().is_empty() {
            return Ok(Vec::new());
        }

        let endpoint = match media_type {
            MediaType::Movie => "/search/movie",
            MediaType::Series => "/search/tv",
            MediaType::Person => "/search/person",
            MediaType::Season | MediaType::Episode => "/search/multi",
        };

        let normalized_query = query.name.replace('：', ":");
        let year_str;
        let include_adult = if query.include_adult { "true" } else { "false" };
        let mut params = vec![
            ("query", normalized_query.as_str()),
            ("language", search_language),
            ("include_adult", include_adult),
        ];
        if let Some(y) = query.year {
            year_str = y.to_string();
            match media_type {
                MediaType::Series => params.push(("first_air_date_year", &year_str)),
                MediaType::Movie => params.push(("year", &year_str)),
                _ => params.push(("year", &year_str)),
            }
        }

        #[derive(Deserialize)]
        struct SearchResponse {
            results: Vec<TmdbSearchItem>,
        }
        #[derive(Deserialize)]
        struct TmdbSearchItem {
            id: i64,
            title: Option<String>,
            name: Option<String>,
            original_title: Option<String>,
            original_name: Option<String>,
            overview: Option<String>,
            release_date: Option<String>,
            first_air_date: Option<String>,
            poster_path: Option<String>,
            profile_path: Option<String>,
        }

        let resp: SearchResponse = self.get(endpoint, &params).await?;

        let mut results: Vec<MetadataSearchResult> = resp
            .results
            .into_iter()
            .map(|item| {
                let name = item.title.or(item.name).unwrap_or_default();
                let original_name = item.original_title.or(item.original_name);
                let premiere_date = item.release_date.or(item.first_air_date);
                let year = premiere_date
                    .as_deref()
                    .and_then(|d| d.split('-').next())
                    .and_then(|y| y.parse().ok());
                let image_url = item
                    .poster_path
                    .as_deref()
                    .or(item.profile_path.as_deref())
                    .map(|p| Self::image_url(p, "original"));

                let mut provider_ids = HashMap::new();
                provider_ids.insert("Tmdb".into(), item.id.to_string());

                MetadataSearchResult {
                    provider_name: self.name().into(),
                    external_id: item.id.to_string(),
                    name,
                    original_name,
                    year,
                    premiere_date,
                    overview: item.overview,
                    image_url,
                    provider_ids,
                }
            })
            .collect();
        results.sort_by(|left, right| {
            Self::search_score(query, right)
                .cmp(&Self::search_score(query, left))
                .then_with(|| left.name.cmp(&right.name))
        });
        Ok(results)
    }

    async fn get_metadata(
        &self,
        external_id: &str,
        media_type: MediaType,
        language: Option<&str>,
    ) -> AppResult<MetadataResult> {
        let lang = language.unwrap_or(&self.language);
        if media_type == MediaType::Season {
            return self.get_season_metadata(external_id, lang).await;
        }
        if media_type == MediaType::Episode {
            return self.get_episode_metadata(external_id, lang).await;
        }
        let endpoint = match media_type {
            MediaType::Movie => {
                let id = validate_numeric_external_id(external_id, "TMDB movie")?;
                format!("/movie/{id}")
            }
            MediaType::Series => {
                let id = validate_numeric_external_id(external_id, "TMDB series")?;
                format!("/tv/{id}")
            }
            MediaType::Season | MediaType::Episode => unreachable!(),
            MediaType::Person => {
                let id = validate_numeric_external_id(external_id, "TMDB person")?;
                format!("/person/{id}")
            }
        };
        let appended = match media_type {
            MediaType::Movie => "credits,external_ids,release_dates",
            MediaType::Series => "credits,external_ids,content_ratings",
            // A person's `credits` response describes titles, not cast members;
            // it has a different shape from movie and series credits and is not
            // needed to materialize the canonical person profile.
            MediaType::Season | MediaType::Episode => "credits,external_ids",
            MediaType::Person => "external_ids",
        };
        let params = [("language", lang), ("append_to_response", appended)];

        #[derive(Deserialize, Default)]
        struct TmdbDetail {
            #[allow(dead_code)]
            id: i64,
            title: Option<String>,
            name: Option<String>,
            original_title: Option<String>,
            original_name: Option<String>,
            homepage: Option<String>,
            overview: Option<String>,
            biography: Option<String>,
            tagline: Option<String>,
            profile_path: Option<String>,
            imdb_id: Option<String>,
            release_date: Option<String>,
            first_air_date: Option<String>,
            last_air_date: Option<String>,
            birthday: Option<String>,
            place_of_birth: Option<String>,
            status: Option<String>,
            runtime: Option<i32>,
            #[serde(default)]
            episode_run_time: Vec<i32>,
            vote_average: Option<f32>,
            #[allow(dead_code)]
            vote_count: Option<i32>,
            #[serde(default)]
            genres: Vec<TmdbGenre>,
            #[serde(default)]
            production_companies: Vec<TmdbCompany>,
            #[serde(default)]
            networks: Vec<TmdbCompany>,
            #[serde(default)]
            production_countries: Vec<TmdbCountry>,
            number_of_seasons: Option<i32>,
            number_of_episodes: Option<i32>,
            credits: Option<TmdbCredits>,
            external_ids: Option<TmdbExternalIds>,
            content_ratings: Option<TmdbContentRatings>,
            release_dates: Option<TmdbReleaseDates>,
            belongs_to_collection: Option<TmdbBelongsToCollection>,
        }
        #[derive(Deserialize)]
        struct TmdbBelongsToCollection {
            id: i64,
            name: Option<String>,
        }
        #[derive(Deserialize)]
        struct TmdbGenre {
            id: i64,
            name: String,
        }
        #[derive(Deserialize)]
        struct TmdbCompany {
            name: String,
        }
        #[derive(Deserialize)]
        struct TmdbCountry {
            name: String,
        }
        #[derive(Deserialize, Default)]
        struct TmdbCredits {
            #[serde(default)]
            cast: Vec<TmdbCastMember>,
            #[serde(default)]
            crew: Vec<TmdbCrewMember>,
        }
        #[derive(Deserialize)]
        struct TmdbCastMember {
            name: String,
            character: Option<String>,
            order: Option<i32>,
            profile_path: Option<String>,
            id: i64,
        }
        #[derive(Deserialize)]
        struct TmdbCrewMember {
            name: String,
            job: Option<String>,
            profile_path: Option<String>,
            id: i64,
        }
        #[derive(Deserialize, Default)]
        struct TmdbExternalIds {
            imdb_id: Option<String>,
            tvdb_id: Option<i64>,
        }
        #[derive(Deserialize)]
        struct TmdbContentRatings {
            results: Vec<TmdbRating>,
        }
        #[derive(Deserialize)]
        struct TmdbRating {
            iso_3166_1: String,
            rating: String,
        }
        #[derive(Deserialize)]
        struct TmdbReleaseDates {
            results: Vec<TmdbReleaseCountry>,
        }
        #[derive(Deserialize)]
        struct TmdbReleaseCountry {
            iso_3166_1: String,
            release_dates: Vec<TmdbReleaseDate>,
        }
        #[derive(Deserialize)]
        struct TmdbReleaseDate {
            certification: String,
        }

        let mut detail: TmdbDetail = self.get(&endpoint, &params).await?;

        if matches!(media_type, MediaType::Movie | MediaType::Series) {
            #[derive(Deserialize, Default)]
            struct FallbackDetailText {
                title: Option<String>,
                name: Option<String>,
                overview: Option<String>,
                tagline: Option<String>,
            }
            for fallback_lang in fallback_languages(lang) {
                let current_title = detail.title.as_deref().or(detail.name.as_deref());
                let needs_title = current_title.is_none_or(|v| v.trim().is_empty());
                let needs_overview = detail
                    .overview
                    .as_deref()
                    .is_none_or(|v| v.trim().is_empty());
                let needs_tagline = detail
                    .tagline
                    .as_deref()
                    .is_none_or(|v| v.trim().is_empty());
                if !needs_title && !needs_overview {
                    break;
                }
                if let Ok(fallback) = self
                    .get::<FallbackDetailText>(&endpoint, &[("language", fallback_lang)])
                    .await
                {
                    if needs_title {
                        if let Some(t) = fallback.title.filter(|v| !v.trim().is_empty()) {
                            detail.title = Some(t);
                        } else if let Some(n) = fallback.name.filter(|v| !v.trim().is_empty()) {
                            detail.name = Some(n);
                        }
                    }
                    if needs_overview
                        && let Some(ov) = fallback.overview.filter(|v| !v.trim().is_empty())
                    {
                        detail.overview = Some(ov);
                    }
                    if needs_tagline
                        && let Some(tl) = fallback.tagline.filter(|v| !v.trim().is_empty())
                    {
                        detail.tagline = Some(tl);
                    }
                }
            }
        }

        let title = detail.title.or(detail.name);
        let original_title = detail.original_title.or(detail.original_name);
        let premiere_date = detail.release_date.or(detail.first_air_date);
        let year = premiere_date
            .as_deref()
            .and_then(|d| d.split('-').next())
            .and_then(|y| y.parse().ok());

        let mut provider_ids = HashMap::new();
        provider_ids.insert("Tmdb".into(), external_id.to_string());
        if let Some(imdb) = detail.imdb_id.as_deref().or_else(|| {
            detail
                .external_ids
                .as_ref()
                .and_then(|ext| ext.imdb_id.as_deref())
        }) {
            provider_ids.insert("Imdb".into(), imdb.to_string());
        }
        if let Some(ref ext) = detail.external_ids {
            if let Some(tvdb) = ext.tvdb_id {
                provider_ids.insert("Tvdb".into(), tvdb.to_string());
            }
        }
        if let Some(homepage) = detail.homepage.as_ref().filter(|v| !v.trim().is_empty()) {
            provider_ids.insert("Official Website".into(), homepage.clone());
        }

        let credits = detail.credits.unwrap_or_default();
        let actors: Vec<PersonInfo> = credits
            .cast
            .into_iter()
            .take(20)
            .map(|c| PersonInfo {
                name: c.name,
                role: c.character,
                order: c.order,
                image_url: c
                    .profile_path
                    .as_deref()
                    .map(|p| Self::image_url(p, "w185")),
                provider_ids: {
                    let mut m = HashMap::new();
                    m.insert("Tmdb".into(), c.id.to_string());
                    m
                },
            })
            .collect();

        let directors: Vec<PersonInfo> = credits
            .crew
            .iter()
            .filter(|c| c.job.as_deref() == Some("Director"))
            .map(|c| PersonInfo {
                name: c.name.clone(),
                role: Some("Director".into()),
                order: None,
                image_url: c
                    .profile_path
                    .as_deref()
                    .map(|p| Self::image_url(p, "w185")),
                provider_ids: {
                    let mut m = HashMap::new();
                    m.insert("Tmdb".into(), c.id.to_string());
                    m
                },
            })
            .collect();

        let writers: Vec<PersonInfo> = credits
            .crew
            .iter()
            .filter(|c| {
                matches!(
                    c.job.as_deref(),
                    Some("Writer") | Some("Screenplay") | Some("Story")
                )
            })
            .map(|c| PersonInfo {
                name: c.name.clone(),
                role: c.job.clone(),
                order: None,
                image_url: c
                    .profile_path
                    .as_deref()
                    .map(|p| Self::image_url(p, "w185")),
                provider_ids: {
                    let mut m = HashMap::new();
                    m.insert("Tmdb".into(), c.id.to_string());
                    m
                },
            })
            .collect();

        // Official rating respecting preferred MetadataCountryCode with clean fallback chain.
        let country_priority = certification_country_chain(&self.country_code);
        let official_rating = detail
            .content_ratings
            .as_ref()
            .and_then(|cr| {
                let pairs: Vec<(&str, &str)> = cr
                    .results
                    .iter()
                    .map(|r| (r.iso_3166_1.as_str(), r.rating.as_str()))
                    .collect();
                pick_rating_for_countries(&pairs, &country_priority)
            })
            .or_else(|| {
                detail.release_dates.as_ref().and_then(|rd| {
                    let pairs: Vec<(&str, &str)> = rd
                        .results
                        .iter()
                        .filter_map(|r| {
                            r.release_dates
                                .iter()
                                .map(|d| d.certification.trim())
                                .find(|cert| !cert.is_empty())
                                .map(|cert| (r.iso_3166_1.as_str(), cert))
                        })
                        .collect();
                    pick_rating_for_countries(&pairs, &country_priority)
                })
            });

        let (collection_id, collection_name) = match detail.belongs_to_collection {
            Some(collection) => (
                Some(collection.id.to_string()),
                collection.name.filter(|v| !v.trim().is_empty()),
            ),
            None => (None, None),
        };

        let runtime_minutes = detail.runtime.or_else(|| {
            detail
                .episode_run_time
                .into_iter()
                .find(|minutes| *minutes > 0)
        });
        let mut studios: Vec<String> = detail
            .production_companies
            .into_iter()
            .map(|company| company.name)
            .filter(|name| !name.trim().is_empty())
            .collect();
        for network in detail.networks {
            if !network.name.trim().is_empty() && !studios.iter().any(|name| name == &network.name)
            {
                studios.push(network.name);
            }
        }

        Ok(MetadataResult {
            provider_name: self.name().into(),
            priority: self.priority(),
            title,
            original_title,
            overview: if media_type == MediaType::Person {
                detail.biography.or(detail.overview)
            } else {
                detail.overview
            },
            tagline: detail.tagline.filter(|value| !value.trim().is_empty()),
            year,
            premiere_date: if media_type == MediaType::Person {
                detail
                    .birthday
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .or(premiere_date)
            } else {
                premiere_date
            },
            end_date: detail.last_air_date,
            status: detail.status,
            runtime_minutes,
            community_rating: detail.vote_average,
            official_rating,
            genres: detail
                .genres
                .into_iter()
                .map(|g| localize_tmdb_genre(g.id, &g.name, lang))
                .collect(),
            studios,
            production_locations: if media_type == MediaType::Person {
                detail
                    .place_of_birth
                    .into_iter()
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                    .collect()
            } else {
                detail
                    .production_countries
                    .into_iter()
                    .map(|c| c.name)
                    .collect()
            },
            season_count: detail.number_of_seasons,
            episode_count: detail.number_of_episodes,
            directors,
            writers,
            actors,
            provider_ids,
            collection_id,
            collection_name,
            primary_image_url: (media_type == MediaType::Person)
                .then(|| {
                    detail
                        .profile_path
                        .as_deref()
                        .map(|path| Self::image_url(path, "original"))
                })
                .flatten(),
            ..Default::default()
        })
    }

    async fn get_images(
        &self,
        external_id: &str,
        media_type: MediaType,
    ) -> AppResult<Vec<RemoteImageResult>> {
        let endpoint = match media_type {
            MediaType::Movie => {
                let id = validate_numeric_external_id(external_id, "TMDB movie")?;
                format!("/movie/{id}/images")
            }
            MediaType::Series => {
                let id = validate_numeric_external_id(external_id, "TMDB series")?;
                format!("/tv/{id}/images")
            }
            MediaType::Season => {
                let Ok((series_id, season_num)) = Self::parse_season_external_id(external_id)
                else {
                    return Ok(vec![]);
                };
                format!("/tv/{series_id}/season/{season_num}/images")
            }
            MediaType::Episode => {
                let Ok((series_id, season_num, ep_num)) =
                    Self::parse_episode_external_id(external_id)
                else {
                    return Ok(vec![]);
                };
                format!("/tv/{series_id}/season/{season_num}/episode/{ep_num}/images")
            }
            _ => return Ok(vec![]),
        };

        #[derive(Deserialize)]
        struct ImagesResponse {
            #[serde(default)]
            posters: Vec<TmdbImage>,
            #[serde(default)]
            backdrops: Vec<TmdbImage>,
            #[serde(default)]
            logos: Vec<TmdbImage>,
            #[serde(default)]
            stills: Vec<TmdbImage>,
        }
        #[derive(Deserialize)]
        struct TmdbImage {
            file_path: String,
            width: Option<u32>,
            height: Option<u32>,
            iso_639_1: Option<String>,
            vote_average: Option<f64>,
            vote_count: Option<u32>,
        }

        let resp: ImagesResponse = self.get(&endpoint, &[]).await?;

        let mut images = Vec::new();

        for img in resp.posters {
            images.push(RemoteImageResult {
                url: Self::image_url(&img.file_path, "original"),
                thumbnail_url: Some(Self::image_url(&img.file_path, "w500")),
                image_type: "Primary".into(),
                width: img.width,
                height: img.height,
                language: img.iso_639_1,
                provider_name: self.name().into(),
                rating: img.vote_average,
                vote_count: img.vote_count,
            });
        }
        for img in resp.backdrops {
            images.push(RemoteImageResult {
                url: Self::image_url(&img.file_path, "original"),
                thumbnail_url: Some(Self::image_url(&img.file_path, "w1280")),
                image_type: "Backdrop".into(),
                width: img.width,
                height: img.height,
                language: img.iso_639_1,
                provider_name: self.name().into(),
                rating: img.vote_average,
                vote_count: img.vote_count,
            });
        }
        for img in resp.logos {
            images.push(RemoteImageResult {
                url: Self::image_url(&img.file_path, "original"),
                thumbnail_url: Some(Self::image_url(&img.file_path, "w500")),
                image_type: "Logo".into(),
                width: img.width,
                height: img.height,
                language: img.iso_639_1,
                provider_name: self.name().into(),
                rating: img.vote_average,
                vote_count: img.vote_count,
            });
        }
        for img in resp.stills {
            images.push(RemoteImageResult {
                url: Self::image_url(&img.file_path, "original"),
                thumbnail_url: Some(Self::image_url(&img.file_path, "w500")),
                image_type: "Primary".into(),
                width: img.width,
                height: img.height,
                language: img.iso_639_1,
                provider_name: self.name().into(),
                rating: img.vote_average,
                vote_count: img.vote_count,
            });
        }

        Ok(images)
    }

    async fn get_episode_catalog(
        &self,
        external_id: &str,
        language: Option<&str>,
    ) -> AppResult<Vec<EpisodeCatalogEntry>> {
        let external_id = validate_numeric_external_id(external_id, "TMDB series")?;
        #[derive(Deserialize)]
        struct SeriesDetail {
            #[serde(default)]
            seasons: Vec<Season>,
        }
        #[derive(Deserialize)]
        struct Season {
            season_number: Option<i32>,
        }
        #[derive(Deserialize)]
        struct SeasonDetail {
            #[serde(default)]
            episodes: Vec<Episode>,
        }
        #[derive(Deserialize)]
        struct Episode {
            name: Option<String>,
            overview: Option<String>,
            air_date: Option<String>,
            season_number: Option<i32>,
            episode_number: Option<i32>,
        }

        let language = language.unwrap_or(&self.language);
        let series: SeriesDetail = self
            .get(&format!("/tv/{external_id}"), &[("language", language)])
            .await?;
        let season_numbers = series
            .seasons
            .into_iter()
            .filter_map(|season| season.season_number)
            .filter(|number| *number >= 0)
            .collect::<Vec<_>>();
        let season_entries =
            stream::iter(season_numbers.into_iter().map(|season_number| async move {
                let season: SeasonDetail = self
                    .get(
                        &format!("/tv/{external_id}/season/{season_number}"),
                        &[("language", language)],
                    )
                    .await?;
                Ok::<_, AppError>(
                    season
                        .episodes
                        .into_iter()
                        .filter_map(|episode| {
                            let season_number = episode.season_number.unwrap_or(season_number);
                            let episode_number = episode.episode_number?;
                            (season_number >= 0 && episode_number >= 0).then(|| {
                                EpisodeCatalogEntry {
                                    season_number,
                                    episode_number,
                                    production_year: episode
                                        .air_date
                                        .as_deref()
                                        .and_then(|date| date.split('-').next())
                                        .and_then(|year| year.parse().ok()),
                                    name: episode.name,
                                    overview: episode.overview,
                                    premiere_date: episode.air_date,
                                }
                            })
                        })
                        .collect::<Vec<_>>(),
                )
            }))
            .buffer_unordered(4)
            .try_collect::<Vec<_>>()
            .await?;
        let mut entries = season_entries.into_iter().flatten().collect::<Vec<_>>();
        entries.sort_by_key(|entry| (entry.season_number, entry.episode_number));
        entries.dedup_by_key(|entry| (entry.season_number, entry.episode_number));
        Ok(entries)
    }
}

fn fallback_languages(primary: &str) -> Vec<&'static str> {
    let normalized = primary.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "zh-cn" | "zh-sg" | "zh" | "zh-hans" => vec!["zh-TW", "zh-HK", "en-US"],
        "zh-tw" | "zh-hk" | "zh-hant" => vec!["zh-CN", "en-US"],
        other if other.starts_with("en") => Vec::new(),
        _ => vec!["en-US"],
    }
}

fn certification_country_chain(country_code: &str) -> Vec<String> {
    let primary = country_code.trim().to_ascii_uppercase();
    let mut chain = Vec::new();
    let mut push_unique = |code: &str| {
        if !code.is_empty() && !chain.iter().any(|existing: &String| existing == code) {
            chain.push(code.to_string());
        }
    };
    if !primary.is_empty() {
        push_unique(&primary);
    }
    match primary.as_str() {
        "CN" => {
            for code in ["HK", "TW", "SG", "US"] {
                push_unique(code);
            }
        }
        "HK" => {
            for code in ["TW", "CN", "SG", "US"] {
                push_unique(code);
            }
        }
        "TW" => {
            for code in ["HK", "CN", "SG", "US"] {
                push_unique(code);
            }
        }
        "SG" => {
            for code in ["HK", "TW", "CN", "US"] {
                push_unique(code);
            }
        }
        _ => push_unique("US"),
    }
    chain
}

fn pick_rating_for_countries(
    pairs: &[(&str, &str)],
    country_priority: &[String],
) -> Option<String> {
    for target in country_priority {
        if let Some((_, rating)) = pairs.iter().find(|(country, rating)| {
            country.eq_ignore_ascii_case(target) && !rating.trim().is_empty()
        }) {
            return Some(rating.trim().to_string());
        }
    }
    pairs
        .iter()
        .find(|(_, rating)| !rating.trim().is_empty())
        .map(|(_, rating)| rating.trim().to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use emby_core::error::AppError;
    use tokio::sync::Semaphore;

    use crate::provider::{MediaType, MetadataProvider, MetadataSearchQuery, MetadataSearchResult};

    use super::{
        TmdbProvider, certification_country_chain, fallback_languages, normalized_search_key,
        pick_rating_for_countries,
    };

    #[test]
    fn fallback_languages_cover_chinese_and_non_english_locales() {
        assert_eq!(fallback_languages("zh-CN"), vec!["zh-TW", "zh-HK", "en-US"]);
        assert_eq!(fallback_languages("zh-TW"), vec!["zh-CN", "en-US"]);
        assert_eq!(fallback_languages("ja-JP"), vec!["en-US"]);
        assert!(fallback_languages("en-US").is_empty());
    }

    #[test]
    fn certification_picker_respects_country_and_fallback_chain() {
        let chain = certification_country_chain("CN");
        assert_eq!(chain, vec!["CN", "HK", "TW", "SG", "US"]);
        assert_eq!(
            pick_rating_for_countries(&[("US", "PG-13"), ("HK", "IIB"), ("JP", "G")], &chain),
            Some("IIB".to_string())
        );
        assert_eq!(
            pick_rating_for_countries(&[("KR", "15"), ("JP", "PG12")], &chain),
            Some("15".to_string())
        );
        assert_eq!(
            pick_rating_for_countries(
                &[("US", " "), ("JP", "G")],
                &certification_country_chain("US")
            ),
            Some("G".to_string())
        );
    }

    #[test]
    fn can_replace_the_instance_rate_limiter() {
        let limiter = Arc::new(Semaphore::new(2));
        let provider = TmdbProvider::new("key".into(), 1).with_shared_rate_limiter(limiter.clone());

        assert!(Arc::ptr_eq(&provider.rate_limiter, &limiter));
    }

    #[test]
    fn search_ranking_treats_diacritics_as_the_same_title() {
        let query = MetadataSearchQuery {
            name: "Berlin".into(),
            year: Some(2023),
            ..Default::default()
        };
        let result = |name: &str, original_name: Option<&str>| MetadataSearchResult {
            provider_name: "TheMovieDb".into(),
            external_id: "1".into(),
            name: name.into(),
            original_name: original_name.map(str::to_string),
            year: Some(2023),
            premiere_date: None,
            overview: None,
            image_url: None,
            provider_ids: HashMap::new(),
        };

        assert_eq!(normalized_search_key("Berlín"), "berlin");
        assert!(
            TmdbProvider::search_score(&query, &result("柏林", Some("Berlín")))
                > TmdbProvider::search_score(
                    &query,
                    &result("Berlin 1933 - Tagebuch einer Großstadt", None),
                )
        );
    }

    #[tokio::test]
    async fn rejects_path_traversal_external_ids_before_network() {
        let provider = TmdbProvider::with_proxy("key".into(), 1, Some("http://127.0.0.1:1"));
        for bad_id in ["../account", "123/credits", "123?api_key=x", "abc", ""] {
            let err = provider
                .get_metadata(bad_id, MediaType::Movie, None)
                .await
                .expect_err("path traversal / non-numeric TMDB ID must be rejected");
            assert!(
                matches!(err, AppError::ValidationError(_)),
                "expected ValidationError for '{bad_id}', got {err:?}"
            );
            let col_err = provider
                .get_collection_metadata(bad_id, None)
                .await
                .expect_err("path traversal / non-numeric TMDB collection ID must be rejected");
            assert!(
                matches!(col_err, AppError::ValidationError(_)),
                "expected ValidationError for collection '{bad_id}', got {col_err:?}"
            );
        }
    }
}
