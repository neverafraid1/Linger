//! TVDB (The TV Database) metadata provider.
//!
//! API docs: https://thetvdb.github.io/v4-api/
//! Requires API key + JWT authentication.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use emby_core::error::{AppError, AppResult};
use reqwest::Client;
use serde::Deserialize;
use tokio::sync::{RwLock, Semaphore};
use tracing::debug;

use crate::provider::{
    EpisodeCatalogEntry, MediaType, MetadataProvider, MetadataResult, MetadataSearchQuery,
    MetadataSearchResult, PersonInfo, RemoteImageResult, shared_http_client,
    validate_numeric_external_id,
};

const TVDB_BASE: &str = "https://api4.thetvdb.com/v4";

pub struct TvdbProvider {
    client: Client,
    api_key: String,
    /// Cached JWT token
    token: Arc<RwLock<Option<(String, String)>>>,
    rate_limiter: Arc<Semaphore>,
}

#[derive(Debug, Default, Deserialize)]
struct TvdbTranslationSet {
    #[serde(rename = "nameTranslations", default)]
    names: Vec<TvdbTranslation>,
    #[serde(rename = "overviewTranslations", default)]
    overviews: Vec<TvdbTranslation>,
}

#[derive(Debug, Deserialize)]
struct TvdbTranslation {
    language: Option<String>,
    name: Option<String>,
    overview: Option<String>,
}

impl TvdbTranslationSet {
    fn localized_name(&self, language: &str) -> Option<String> {
        self.names
            .iter()
            .find(|translation| translation.language.as_deref() == Some(language))
            .and_then(|translation| translation.name.clone())
    }

    fn localized_overview(&self, language: &str) -> Option<String> {
        self.overviews
            .iter()
            .find(|translation| translation.language.as_deref() == Some(language))
            .and_then(|translation| translation.overview.clone())
    }
}

impl TvdbProvider {
    pub fn new(api_key: String, max_concurrent: usize) -> Self {
        Self::with_proxy(api_key, max_concurrent, None)
    }

    pub fn with_proxy(api_key: String, max_concurrent: usize, proxy_url: Option<&str>) -> Self {
        let client =
            shared_http_client(proxy_url, Duration::from_secs(30)).unwrap_or_else(|error| {
                tracing::warn!(%error, "Invalid metadata proxy; TVDB will connect directly");
                shared_http_client(None, Duration::from_secs(30)).unwrap_or_else(|_| Client::new())
            });

        Self {
            client,
            api_key,
            token: Arc::new(RwLock::new(None)),
            rate_limiter: Arc::new(Semaphore::new(max_concurrent.max(1))),
        }
    }

    /// Reuse an application-wide provider gate when callers may construct
    /// short-lived clients for different request paths.
    pub fn with_shared_rate_limiter(mut self, rate_limiter: Arc<Semaphore>) -> Self {
        self.rate_limiter = rate_limiter;
        self
    }

    /// Reuse the authenticated JWT across short-lived provider instances.
    pub fn with_shared_token(mut self, token: Arc<RwLock<Option<(String, String)>>>) -> Self {
        self.token = token;
        self
    }

    /// TVDB stores translations under ISO 639-3 codes while the Emby API and
    /// library options use BCP 47 language tags.
    fn translation_language(language: Option<&str>) -> &str {
        let language = language.unwrap_or("zho").trim();
        let base = language
            .split(['-', '_'])
            .next()
            .unwrap_or(language)
            .to_ascii_lowercase();
        match base.as_str() {
            "zh" | "zho" | "chi" | "chs" | "cht" => "zho",
            "en" | "eng" => "eng",
            "ja" | "jpn" => "jpn",
            "ko" | "kor" => "kor",
            "fr" | "fra" | "fre" => "fra",
            "de" | "deu" | "ger" => "deu",
            "es" | "spa" => "spa",
            "it" | "ita" => "ita",
            "pt" | "por" => "por",
            "ru" | "rus" => "rus",
            _ => language,
        }
    }

    /// Authenticate and get a JWT token.
    async fn authenticate(&self) -> AppResult<String> {
        #[derive(Deserialize)]
        struct AuthResponse {
            data: AuthData,
        }
        #[derive(Deserialize)]
        struct AuthData {
            token: String,
        }

        let resp = self
            .client
            .post(format!("{TVDB_BASE}/login"))
            .json(&serde_json::json!({"apikey": self.api_key}))
            .send()
            .await
            .map_err(|e| AppError::InternalError(format!("TVDB auth failed: {e}")))?;

        if !resp.status().is_success() {
            return Err(AppError::InternalError(format!(
                "TVDB auth returned HTTP {}",
                resp.status()
            )));
        }

        let auth: AuthResponse = resp
            .json()
            .await
            .map_err(|e| AppError::InternalError(format!("TVDB auth parse error: {e}")))?;

        Ok(auth.data.token)
    }

    /// Get or refresh the JWT token.
    async fn get_token(&self) -> AppResult<String> {
        {
            let guard = self.token.read().await;
            if let Some((api_key, token)) = guard.as_ref()
                && api_key == &self.api_key
            {
                return Ok(token.clone());
            }
        }

        let mut guard = self.token.write().await;
        if let Some((api_key, token)) = guard.as_ref()
            && api_key == &self.api_key
        {
            return Ok(token.clone());
        }
        let token = self.authenticate().await?;
        *guard = Some((self.api_key.clone(), token.clone()));
        Ok(token)
    }

    async fn get<T: for<'de> Deserialize<'de>>(&self, path: &str) -> AppResult<T> {
        let _permit = self
            .rate_limiter
            .acquire()
            .await
            .map_err(|_| AppError::InternalError("TVDB rate limiter closed".into()))?;

        let token = self.get_token().await?;
        let url = format!("{TVDB_BASE}{path}");
        debug!("TVDB GET {url}");

        let resp = self
            .client
            .get(&url)
            .bearer_auth(&token)
            .send()
            .await
            .map_err(|e| AppError::InternalError(format!("TVDB request failed: {e}")))?;

        if resp.status() == 401 {
            // Token expired — only clear it when this request still observes
            // the rejected value. Concurrent requests may already have
            // refreshed it; clearing that replacement would make every 401
            // perform another login under a scrape burst.
            {
                let mut current_token = self.token.write().await;
                if current_token
                    .as_ref()
                    .is_some_and(|(api_key, current)| api_key == &self.api_key && current == &token)
                {
                    *current_token = None;
                }
            }
            let new_token = self.get_token().await?;
            let resp2 = self
                .client
                .get(&url)
                .bearer_auth(&new_token)
                .send()
                .await
                .map_err(|e| AppError::InternalError(format!("TVDB retry failed: {e}")))?;
            if !resp2.status().is_success() {
                return Err(AppError::InternalError(format!(
                    "TVDB retry returned HTTP {}",
                    resp2.status()
                )));
            }
            return resp2
                .json::<T>()
                .await
                .map_err(|e| AppError::InternalError(format!("TVDB JSON error: {e}")));
        }

        if !resp.status().is_success() {
            return Err(AppError::InternalError(format!(
                "TVDB returned HTTP {}",
                resp.status()
            )));
        }

        resp.json::<T>()
            .await
            .map_err(|e| AppError::InternalError(format!("TVDB JSON error: {e}")))
    }

    fn hierarchy_parts(external_id: &str, expected: usize) -> AppResult<Vec<i64>> {
        let parts: Vec<i64> = external_id
            .split(':')
            .map(|part| {
                part.parse::<i64>().map_err(|_| {
                    AppError::ValidationError(format!("Invalid TVDB hierarchy id: {external_id}"))
                })
            })
            .collect::<AppResult<_>>()?;
        if parts.len() != expected {
            return Err(AppError::ValidationError(format!(
                "Invalid TVDB hierarchy id: {external_id}"
            )));
        }
        Ok(parts)
    }

    async fn resolve_season_id(&self, external_id: &str) -> AppResult<i64> {
        if !external_id.contains(':') {
            return external_id.parse().map_err(|_| {
                AppError::ValidationError(format!("Invalid TVDB season id: {external_id}"))
            });
        }
        let parts = Self::hierarchy_parts(external_id, 2)?;
        let (series_id, season_number) = (parts[0], parts[1]);

        #[derive(Deserialize)]
        struct Response {
            data: Series,
        }
        #[derive(Deserialize)]
        struct Series {
            #[serde(default)]
            seasons: Vec<Season>,
        }
        #[derive(Deserialize)]
        struct Season {
            id: i64,
            number: i64,
            #[serde(rename = "type")]
            season_type: Option<SeasonType>,
        }
        #[derive(Deserialize)]
        struct SeasonType {
            #[serde(rename = "type")]
            kind: Option<String>,
        }

        let response: Response = self.get(&format!("/series/{series_id}/extended")).await?;
        response
            .data
            .seasons
            .iter()
            .find(|season| {
                season.number == season_number
                    && season
                        .season_type
                        .as_ref()
                        .and_then(|kind| kind.kind.as_deref())
                        .map(|kind| kind.eq_ignore_ascii_case("official"))
                        .unwrap_or(false)
            })
            .or_else(|| {
                response
                    .data
                    .seasons
                    .iter()
                    .find(|season| season.number == season_number)
            })
            .map(|season| season.id)
            .ok_or_else(|| {
                AppError::NotFound(format!(
                    "TVDB season {season_number} not found for series {series_id}"
                ))
            })
    }

    async fn resolve_episode_id(&self, external_id: &str) -> AppResult<i64> {
        if !external_id.contains(':') {
            return external_id.parse().map_err(|_| {
                AppError::ValidationError(format!("Invalid TVDB episode id: {external_id}"))
            });
        }
        let parts = Self::hierarchy_parts(external_id, 3)?;
        let (series_id, season_number, episode_number) = (parts[0], parts[1], parts[2]);

        #[derive(Deserialize)]
        struct Response {
            data: Episodes,
        }
        #[derive(Deserialize)]
        struct Episodes {
            #[serde(default)]
            episodes: Vec<Episode>,
        }
        #[derive(Deserialize)]
        struct Episode {
            id: i64,
            number: i64,
            #[serde(rename = "seasonNumber")]
            season_number: i64,
        }

        let path = format!(
            "/series/{series_id}/episodes/official?page=0&season={season_number}&episodeNumber={episode_number}"
        );
        let response: Response = self.get(&path).await?;
        response
            .data
            .episodes
            .into_iter()
            .find(|episode| {
                episode.season_number == season_number && episode.number == episode_number
            })
            .map(|episode| episode.id)
            .ok_or_else(|| {
                AppError::NotFound(format!(
                    "TVDB episode S{season_number:02}E{episode_number:02} not found for series {series_id}"
                ))
            })
    }

    async fn season_metadata(
        &self,
        external_id: &str,
        language: &str,
    ) -> AppResult<MetadataResult> {
        let season_id = self.resolve_season_id(external_id).await?;

        #[derive(Deserialize)]
        struct Response {
            data: Season,
        }
        #[derive(Deserialize)]
        struct Season {
            name: Option<String>,
            number: Option<i32>,
            year: Option<String>,
            #[serde(default)]
            episodes: Vec<Episode>,
            translations: Option<TvdbTranslationSet>,
        }
        #[derive(Deserialize)]
        struct Episode {
            aired: Option<String>,
        }
        let response: Response = self
            .get(&format!("/seasons/{season_id}/extended?meta=translations"))
            .await?;
        let season = response.data;
        let translated_name = season
            .translations
            .as_ref()
            .and_then(|translations| translations.localized_name(language));
        let translated_overview = season
            .translations
            .as_ref()
            .and_then(|translations| translations.localized_overview(language));
        let premiere_date = season
            .episodes
            .iter()
            .filter_map(|episode| episode.aired.as_deref())
            .min()
            .map(str::to_string);
        let year = season
            .year
            .as_deref()
            .and_then(|year| year.parse().ok())
            .or_else(|| {
                premiere_date
                    .as_deref()
                    .and_then(|date| date.split('-').next())
                    .and_then(|year| year.parse().ok())
            });

        Ok(MetadataResult {
            provider_name: self.name().into(),
            priority: self.priority(),
            title: translated_name.or(season.name),
            overview: translated_overview,
            year,
            premiere_date,
            season_number: season.number,
            provider_ids: HashMap::from([("Tvdb".into(), season_id.to_string())]),
            ..Default::default()
        })
    }

    async fn episode_metadata(
        &self,
        external_id: &str,
        language: &str,
    ) -> AppResult<MetadataResult> {
        let episode_id = self.resolve_episode_id(external_id).await?;

        #[derive(Deserialize)]
        struct Response {
            data: Episode,
        }
        #[derive(Deserialize)]
        struct Episode {
            name: Option<String>,
            overview: Option<String>,
            aired: Option<String>,
            runtime: Option<i32>,
            number: Option<i32>,
            #[serde(rename = "seasonNumber")]
            season_number: Option<i32>,
            translations: Option<TvdbTranslationSet>,
            #[serde(rename = "remoteIds", default)]
            remote_ids: Vec<RemoteId>,
        }
        #[derive(Deserialize)]
        struct RemoteId {
            id: Option<String>,
            #[serde(rename = "sourceName")]
            source_name: Option<String>,
        }

        let response: Response = self
            .get(&format!(
                "/episodes/{episode_id}/extended?meta=translations"
            ))
            .await?;
        let episode = response.data;
        let translated_name = episode
            .translations
            .as_ref()
            .and_then(|translations| translations.localized_name(language));
        let translated_overview = episode
            .translations
            .as_ref()
            .and_then(|translations| translations.localized_overview(language));
        let year = episode
            .aired
            .as_deref()
            .and_then(|date| date.split('-').next())
            .and_then(|year| year.parse().ok());
        let mut provider_ids = HashMap::from([("Tvdb".into(), episode_id.to_string())]);
        for remote_id in episode.remote_ids {
            let Some(id) = remote_id.id.filter(|id| !id.trim().is_empty()) else {
                continue;
            };
            match remote_id.source_name.as_deref() {
                Some(source) if source.eq_ignore_ascii_case("IMDB") => {
                    provider_ids.insert("Imdb".into(), id);
                }
                Some(source) if source.eq_ignore_ascii_case("TheMovieDB.com") => {
                    provider_ids.insert("Tmdb".into(), id);
                }
                _ => {}
            }
        }

        Ok(MetadataResult {
            provider_name: self.name().into(),
            priority: self.priority(),
            title: translated_name.or(episode.name),
            overview: translated_overview.or(episode.overview),
            year,
            premiere_date: episode.aired,
            runtime_minutes: episode.runtime,
            season_number: episode.season_number,
            episode_number: episode.number,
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

    fn search_path(query: &MetadataSearchQuery) -> String {
        let media_type = match query.media_type {
            Some(MediaType::Movie) => "movie",
            _ => "series",
        };
        let mut path = format!(
            "/search?query={}&type={media_type}",
            urlencoding::encode(&query.name)
        );
        if let Some(year) = query.year {
            path.push_str(&format!("&year={year}"));
        }
        // TVDB accepts IMDb IDs as remote_id. It is substantially safer than
        // a title-only movie search, especially for translated titles.
        if matches!(query.media_type, Some(MediaType::Movie)) {
            if let Some(imdb_id) = query.provider_ids.get("Imdb") {
                path.push_str("&remote_id=");
                path.push_str(&urlencoding::encode(imdb_id));
            }
        }
        path
    }

    async fn movie_metadata(&self, external_id: &str) -> AppResult<MetadataResult> {
        #[derive(Deserialize)]
        struct Response {
            data: Option<Movie>,
        }
        #[derive(Deserialize, Default)]
        struct Movie {
            name: Option<String>,
            overview: Option<String>,
            year: Option<String>,
            runtime: Option<i32>,
            score: Option<f32>,
            genres: Option<Vec<NamedValue>>,
            studios: Option<Vec<NamedValue>>,
            #[serde(rename = "first_release")]
            first_release: Option<Release>,
            #[serde(rename = "remoteIds")]
            remote_ids: Option<Vec<RemoteId>>,
        }
        #[derive(Deserialize)]
        struct NamedValue {
            name: String,
        }
        #[derive(Deserialize)]
        struct Release {
            date: Option<String>,
        }
        #[derive(Deserialize)]
        struct RemoteId {
            id: Option<String>,
            #[serde(rename = "sourceName")]
            source_name: Option<String>,
        }

        let external_id = validate_numeric_external_id(external_id, "TVDB movie")?;
        let response: Response = self
            .get(&format!("/movies/{external_id}/extended?short=true"))
            .await?;
        let movie = response.data.unwrap_or_default();
        let premiere_date = movie.first_release.and_then(|release| release.date);
        let year = movie
            .year
            .as_deref()
            .and_then(|year| year.parse().ok())
            .or_else(|| {
                premiere_date
                    .as_deref()
                    .and_then(|date| date.split('-').next())
                    .and_then(|year| year.parse().ok())
            });
        let mut provider_ids = HashMap::from([("Tvdb".into(), external_id.to_string())]);
        for remote_id in movie.remote_ids.unwrap_or_default() {
            let Some(id) = remote_id.id.filter(|id| !id.trim().is_empty()) else {
                continue;
            };
            match remote_id.source_name.as_deref() {
                Some(source) if source.eq_ignore_ascii_case("IMDB") => {
                    provider_ids.insert("Imdb".into(), id);
                }
                Some(source) if source.eq_ignore_ascii_case("TheMovieDB.com") => {
                    provider_ids.insert("Tmdb".into(), id);
                }
                _ => {}
            }
        }

        Ok(MetadataResult {
            provider_name: self.name().into(),
            priority: self.priority(),
            title: movie.name,
            overview: movie.overview,
            year,
            premiere_date,
            runtime_minutes: movie.runtime,
            community_rating: emby_community_rating(movie.score),
            genres: movie
                .genres
                .unwrap_or_default()
                .into_iter()
                .map(|genre| genre.name)
                .collect(),
            studios: movie
                .studios
                .unwrap_or_default()
                .into_iter()
                .map(|studio| studio.name)
                .collect(),
            provider_ids,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{TvdbProvider, TvdbTranslationSet, emby_community_rating};
    use crate::provider::{MediaType, MetadataSearchQuery};

    #[test]
    fn parses_tvdb_hierarchy_ids() {
        assert_eq!(
            TvdbProvider::hierarchy_parts("396983:1", 2).unwrap(),
            vec![396983, 1]
        );
        assert_eq!(
            TvdbProvider::hierarchy_parts("396983:1:2", 3).unwrap(),
            vec![396983, 1, 2]
        );
        assert!(TvdbProvider::hierarchy_parts("396983:1", 3).is_err());
    }

    #[test]
    fn accepts_emby_scale_community_rating() {
        assert_eq!(emby_community_rating(Some(0.0)), Some(0.0));
        assert_eq!(emby_community_rating(Some(7.7)), Some(7.7));
        assert_eq!(emby_community_rating(Some(10.0)), Some(10.0));
    }

    #[test]
    fn rejects_non_emby_scale_tvdb_scores() {
        assert_eq!(emby_community_rating(Some(77776.0)), None);
        assert_eq!(emby_community_rating(Some(-1.0)), None);
        assert_eq!(emby_community_rating(Some(f32::NAN)), None);
    }

    #[test]
    fn movie_search_uses_imdb_crosswalk() {
        let query = MetadataSearchQuery {
            name: "Train to Busan".into(),
            year: Some(2016),
            media_type: Some(MediaType::Movie),
            provider_ids: HashMap::from([("Imdb".into(), "tt5700672".into())]),
            ..Default::default()
        };

        assert_eq!(
            TvdbProvider::search_path(&query),
            "/search?query=Train%20to%20Busan&type=movie&year=2016&remote_id=tt5700672"
        );
    }

    #[test]
    fn converts_emby_language_tags_for_tvdb_translations() {
        assert_eq!(TvdbProvider::translation_language(Some("zh-CN")), "zho");
        assert_eq!(TvdbProvider::translation_language(Some("en")), "eng");
        assert_eq!(TvdbProvider::translation_language(Some("ja")), "jpn");
    }

    #[test]
    fn parses_current_season_translation_object() {
        let translations: TvdbTranslationSet = serde_json::from_value(serde_json::json!({
            "nameTranslations": [
                {"language": "eng", "name": "Season 1"},
                {"language": "zho", "name": "第 1 季"}
            ],
            "overviewTranslations": [
                {"language": "zho", "overview": "本季简介"}
            ],
            "aliases": []
        }))
        .unwrap();

        assert_eq!(
            translations.localized_name("zho").as_deref(),
            Some("第 1 季")
        );
        assert_eq!(
            translations.localized_overview("zho").as_deref(),
            Some("本季简介")
        );
    }
}

fn normalized_search_key(value: &str) -> String {
    value
        .replace('：', ":")
        .chars()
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

fn emby_community_rating(score: Option<f32>) -> Option<f32> {
    score.filter(|value| value.is_finite() && (0.0..=10.0).contains(value))
}

#[async_trait]
impl MetadataProvider for TvdbProvider {
    fn name(&self) -> &str {
        "TheTvDb"
    }
    fn priority(&self) -> u32 {
        3
    }

    fn supports(&self, media_type: MediaType) -> bool {
        matches!(
            media_type,
            MediaType::Movie | MediaType::Series | MediaType::Season | MediaType::Episode
        )
    }

    async fn search(&self, query: &MetadataSearchQuery) -> AppResult<Vec<MetadataSearchResult>> {
        let path = Self::search_path(query);

        #[derive(Deserialize)]
        struct SearchResponse {
            data: Option<Vec<TvdbSearchItem>>,
        }
        #[derive(Deserialize)]
        struct TvdbSearchItem {
            tvdb_id: Option<String>,
            name: Option<String>,
            title: Option<String>,
            first_air_time: Option<String>,
            year: Option<String>,
            overview: Option<String>,
            image_url: Option<String>,
        }

        let resp: SearchResponse = self.get(&path).await?;
        let items = resp.data.unwrap_or_default();

        let mut results: Vec<MetadataSearchResult> = items
            .into_iter()
            .filter_map(|item| {
                let id = item.tvdb_id?;
                let name = item.name.or(item.title).unwrap_or_default();
                let premiere_date = item.first_air_time;
                let year = item
                    .year
                    .as_deref()
                    .and_then(|year| year.parse().ok())
                    .or_else(|| {
                        premiere_date
                            .as_deref()
                            .and_then(|d| d.split('-').next())
                            .and_then(|y| y.parse().ok())
                    });

                let mut provider_ids = HashMap::new();
                provider_ids.insert("Tvdb".into(), id.clone());

                Some(MetadataSearchResult {
                    provider_name: self.name().into(),
                    external_id: id,
                    name,
                    original_name: None,
                    year,
                    premiere_date,
                    overview: item.overview,
                    image_url: item.image_url,
                    provider_ids,
                })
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
        let translation_language = Self::translation_language(language);
        match media_type {
            MediaType::Movie => return self.movie_metadata(external_id).await,
            MediaType::Season => {
                return self
                    .season_metadata(external_id, translation_language)
                    .await;
            }
            MediaType::Episode => {
                return self
                    .episode_metadata(external_id, translation_language)
                    .await;
            }
            MediaType::Series => {}
            _ => {
                return Err(AppError::ValidationError(
                    "TVDB only supports movies, series, seasons, and episodes".into(),
                ));
            }
        }

        let external_id = validate_numeric_external_id(external_id, "TVDB series")?;
        let path = format!("/series/{external_id}/extended");

        #[derive(Deserialize)]
        struct SeriesResponse {
            data: Option<TvdbSeries>,
        }
        #[derive(Deserialize, Default)]
        struct TvdbSeries {
            #[allow(dead_code)]
            id: i64,
            name: Option<String>,
            overview: Option<String>,
            #[serde(rename = "firstAired")]
            first_aired: Option<String>,
            #[serde(rename = "lastAired")]
            last_aired: Option<String>,
            status: Option<TvdbStatus>,
            #[serde(rename = "averageRuntime")]
            average_runtime: Option<i32>,
            score: Option<f32>,
            #[serde(default)]
            genres: Vec<TvdbGenre>,
            #[serde(default)]
            companies: Vec<TvdbCompany>,
            #[serde(default)]
            characters: Vec<TvdbCharacter>,
            seasons: Option<Vec<TvdbSeason>>,
            translations: Option<TvdbTranslationSet>,
        }
        #[derive(Deserialize)]
        struct TvdbStatus {
            name: Option<String>,
        }
        #[derive(Deserialize)]
        struct TvdbGenre {
            name: String,
        }
        #[derive(Deserialize)]
        struct TvdbCompany {
            name: String,
        }
        #[derive(Deserialize)]
        struct TvdbSeason {
            number: i32,
        }

        let resp: SeriesResponse = self.get(&format!("{path}?meta=translations")).await?;
        let series = resp.data.unwrap_or_default();
        let translated_name = series
            .translations
            .as_ref()
            .and_then(|translations| translations.localized_name(translation_language));
        let translated_overview = series
            .translations
            .as_ref()
            .and_then(|translations| translations.localized_overview(translation_language));

        let year = series
            .first_aired
            .as_deref()
            .and_then(|d| d.split('-').next())
            .and_then(|y| y.parse().ok());

        let mut provider_ids = HashMap::new();
        provider_ids.insert("Tvdb".into(), external_id.to_string());

        let (actors, directors) = parse_tvdb_characters(&series.characters);

        let season_count = series
            .seasons
            .as_ref()
            .map(|s| s.iter().filter(|s| s.number > 0).count() as i32);

        Ok(MetadataResult {
            provider_name: self.name().into(),
            priority: self.priority(),
            title: translated_name.or(series.name),
            overview: translated_overview.or(series.overview),
            year,
            premiere_date: series.first_aired,
            end_date: series.last_aired,
            status: series.status.and_then(|s| s.name),
            runtime_minutes: series.average_runtime,
            community_rating: emby_community_rating(series.score),
            genres: series.genres.into_iter().map(|g| g.name).collect(),
            studios: series.companies.into_iter().map(|c| c.name).collect(),
            directors,
            actors,
            season_count,
            provider_ids,
            ..Default::default()
        })
    }

    async fn get_images(
        &self,
        external_id: &str,
        media_type: MediaType,
    ) -> AppResult<Vec<RemoteImageResult>> {
        if matches!(media_type, MediaType::Season | MediaType::Episode) {
            #[derive(Deserialize)]
            struct ImageResponse {
                data: ImageData,
            }
            #[derive(Deserialize)]
            struct ImageData {
                image: Option<String>,
            }

            let (entity, id) = match media_type {
                MediaType::Season => ("seasons", self.resolve_season_id(external_id).await?),
                MediaType::Episode => ("episodes", self.resolve_episode_id(external_id).await?),
                _ => unreachable!(),
            };
            let response: ImageResponse = self.get(&format!("/{entity}/{id}/extended")).await?;
            return Ok(response
                .data
                .image
                .filter(|url| !url.trim().is_empty())
                .map(|url| {
                    vec![RemoteImageResult {
                        url,
                        thumbnail_url: None,
                        image_type: "Primary".into(),
                        width: None,
                        height: None,
                        language: None,
                        provider_name: self.name().into(),
                        rating: None,
                        vote_count: None,
                    }]
                })
                .unwrap_or_default());
        }

        let entity = match media_type {
            MediaType::Movie => "movies",
            MediaType::Series => "series",
            MediaType::Season | MediaType::Episode | MediaType::Person => return Ok(Vec::new()),
        };
        let external_id = validate_numeric_external_id(external_id, "TVDB")?;
        let path = format!("/{entity}/{external_id}/artworks");

        #[derive(Deserialize)]
        struct ArtworksResponse {
            data: Option<serde_json::Value>,
        }
        #[derive(Deserialize, Default)]
        struct TvdbArtwork {
            image: Option<String>,
            thumbnail: Option<String>,
            #[serde(rename = "type")]
            artwork_type: Option<i32>,
            width: Option<u32>,
            height: Option<u32>,
            score: Option<f64>,
        }

        let resp: ArtworksResponse = self.get(&path).await?;
        let artworks: Vec<TvdbArtwork> = match resp.data {
            Some(serde_json::Value::Array(items)) => items
                .into_iter()
                .filter_map(|item| serde_json::from_value(item).ok())
                .collect(),
            Some(serde_json::Value::Object(mut obj)) => obj
                .remove("artworks")
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default(),
            _ => Vec::new(),
        };

        Ok(artworks
            .into_iter()
            .filter_map(|a| {
                let url = a.image?;
                // TVDB artwork types: 1=banner, 2=poster, 3=background, 22=season poster
                let image_type = match a.artwork_type {
                    Some(2) | Some(22) => "Primary",
                    Some(3) => "Backdrop",
                    Some(1) => "Banner",
                    _ => "Primary",
                };
                Some(RemoteImageResult {
                    url,
                    thumbnail_url: a.thumbnail,
                    image_type: image_type.into(),
                    width: a.width,
                    height: a.height,
                    language: None,
                    provider_name: self.name().into(),
                    rating: a.score,
                    vote_count: None,
                })
            })
            .collect())
    }

    async fn get_episode_catalog(
        &self,
        external_id: &str,
        _language: Option<&str>,
    ) -> AppResult<Vec<EpisodeCatalogEntry>> {
        let external_id = validate_numeric_external_id(external_id, "TVDB series")?;
        #[derive(Deserialize)]
        struct Response {
            data: Episodes,
            links: Links,
        }
        #[derive(Deserialize)]
        struct Episodes {
            #[serde(default)]
            episodes: Vec<Episode>,
        }
        #[derive(Deserialize)]
        struct Links {
            next: Option<String>,
        }
        #[derive(Deserialize)]
        struct Episode {
            name: Option<String>,
            overview: Option<String>,
            aired: Option<String>,
            number: Option<i32>,
            #[serde(rename = "seasonNumber")]
            season_number: Option<i32>,
            year: Option<String>,
        }

        let mut page = 0usize;
        let mut entries = Vec::new();
        loop {
            let response: Response = self
                .get(&format!(
                    "/series/{external_id}/episodes/default?page={page}"
                ))
                .await?;
            entries.extend(response.data.episodes.into_iter().filter_map(|episode| {
                let season_number = episode.season_number?;
                let episode_number = episode.number?;
                (season_number >= 0 && episode_number >= 0).then(|| EpisodeCatalogEntry {
                    season_number,
                    episode_number,
                    production_year: episode
                        .year
                        .as_deref()
                        .and_then(|year| year.parse().ok())
                        .or_else(|| {
                            episode
                                .aired
                                .as_deref()
                                .and_then(|date| date.split('-').next())
                                .and_then(|year| year.parse().ok())
                        }),
                    name: episode.name,
                    overview: episode.overview,
                    premiere_date: episode.aired,
                })
            }));
            if response.links.next.is_none() {
                break;
            }
            page += 1;
            if page >= 100 {
                return Err(AppError::InternalError(format!(
                    "TVDB episode catalogue for series {external_id} exceeded 100 pages"
                )));
            }
        }
        entries.sort_by_key(|entry| (entry.season_number, entry.episode_number));
        entries.dedup_by_key(|entry| (entry.season_number, entry.episode_number));
        Ok(entries)
    }
}

#[derive(Debug, Default, Deserialize)]
struct TvdbCharacter {
    /// Character/role name in TVDB v4 (e.g. "Walter White")
    name: Option<String>,
    /// Real person name in TVDB v4 (e.g. "Bryan Cranston")
    #[serde(rename = "personName")]
    person_name: Option<String>,
    #[serde(rename = "peopleType")]
    people_type: Option<String>,
    /// TVDB v4 people type ID: 1 = Director, 3 = Actor
    #[serde(rename = "type")]
    char_type: Option<i32>,
    sort: Option<i32>,
    image: Option<String>,
    #[serde(rename = "personImgURL")]
    person_img_url: Option<String>,
    #[serde(rename = "peopleId")]
    people_id: Option<i64>,
}

fn parse_tvdb_characters(characters: &[TvdbCharacter]) -> (Vec<PersonInfo>, Vec<PersonInfo>) {
    let mut actors = Vec::new();
    let mut directors = Vec::new();
    for c in characters {
        let is_actor = c.char_type == Some(3)
            || c.people_type
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("Actor"));
        let is_director = c.char_type == Some(1)
            || c.people_type
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("Director"));
        if !is_actor && !is_director {
            continue;
        }
        let Some(person_name) = c
            .person_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        let role = is_actor
            .then(|| {
                c.name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .flatten();
        let image_url = c
            .person_img_url
            .as_deref()
            .or(c.image.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mut provider_ids = HashMap::new();
        if let Some(pid) = c.people_id {
            provider_ids.insert("TvdbPerson".into(), pid.to_string());
        }
        let info = PersonInfo {
            name: person_name,
            role,
            order: c.sort,
            image_url,
            provider_ids,
        };
        if is_actor {
            actors.push(info);
        } else if is_director {
            directors.push(info);
        }
    }
    (actors, directors)
}

#[cfg(test)]
mod shared_limiter_tests {
    use std::sync::Arc;

    use tokio::sync::Semaphore;

    use super::{TvdbCharacter, TvdbProvider, parse_tvdb_characters};

    #[test]
    fn can_replace_the_instance_rate_limiter() {
        let limiter = Arc::new(Semaphore::new(2));
        let provider = TvdbProvider::new("key".into(), 1).with_shared_rate_limiter(limiter.clone());

        assert!(Arc::ptr_eq(&provider.rate_limiter, &limiter));
    }

    #[test]
    fn can_share_authentication_across_provider_instances() {
        let token = Arc::new(tokio::sync::RwLock::new(None));
        let provider = TvdbProvider::new("key".into(), 1).with_shared_token(token.clone());

        assert!(Arc::ptr_eq(&provider.token, &token));
    }

    #[test]
    fn translation_language_normalizes_regional_and_legacy_codes() {
        assert_eq!(TvdbProvider::translation_language(Some("zh-cn")), "zho");
        assert_eq!(TvdbProvider::translation_language(Some("ZH_Hant")), "zho");
        assert_eq!(TvdbProvider::translation_language(Some("en-US")), "eng");
        assert_eq!(TvdbProvider::translation_language(Some("fre")), "fra");
        assert_eq!(TvdbProvider::translation_language(Some("pt-BR")), "por");
    }

    #[test]
    fn translation_language_preserves_unknown_provider_codes() {
        assert_eq!(TvdbProvider::translation_language(Some("nld")), "nld");
    }

    #[test]
    fn parses_tvdb_v4_characters_for_actors_and_directors() {
        let characters: Vec<TvdbCharacter> = serde_json::from_value(serde_json::json!([
            {
                "type": 3,
                "peopleType": "Actor",
                "personName": "Bryan Cranston",
                "name": "Walter White",
                "sort": 1,
                "personImgURL": "https://artworks.thetvdb.com/bryan.jpg",
                "peopleId": 12345
            },
            {
                "type": 1,
                "peopleType": "Director",
                "personName": "Vince Gilligan",
                "name": null,
                "sort": 0,
                "peopleId": 67890
            }
        ]))
        .unwrap();

        let (actors, directors) = parse_tvdb_characters(&characters);
        assert_eq!(actors.len(), 1);
        assert_eq!(actors[0].name, "Bryan Cranston");
        assert_eq!(actors[0].role.as_deref(), Some("Walter White"));
        assert_eq!(
            actors[0].image_url.as_deref(),
            Some("https://artworks.thetvdb.com/bryan.jpg")
        );
        assert_eq!(
            actors[0].provider_ids.get("TvdbPerson").map(String::as_str),
            Some("12345")
        );

        assert_eq!(directors.len(), 1);
        assert_eq!(directors[0].name, "Vince Gilligan");
        assert!(directors[0].role.is_none());
    }
}
