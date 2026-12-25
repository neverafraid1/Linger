//! Bangumi (bgm.tv) anime metadata and poster provider.
//!
//! API docs: https://bangumi.github.io/api/
//! Public anime queries work without an access token; an optional Personal
//! Access Token (`Authorization: Bearer ...`) unlocks private/NSFW subjects and
//! higher rate limits.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use emby_core::concurrency::ProviderRateLimiter;
use emby_core::error::{AppError, AppResult};
use emby_core::state::{BANGUMI_MIN_INTERVAL, non_empty_config_value};
use reqwest::header::{ACCEPT, USER_AGENT};
use reqwest::{Method, RequestBuilder};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::provider::{
    EpisodeCatalogEntry, MediaType, MetadataProvider, MetadataResult, MetadataSearchQuery,
    MetadataSearchResult, PersonInfo, ProviderHttp, RemoteImageResult, provider_year,
    score_search_result, validate_numeric_external_id,
};

const BANGUMI_BASE: &str = "https://api.bgm.tv";
const BANGUMI_USER_AGENT: &str = "Linlang/0.1 (https://github.com/neverafraid1/Linlang)";
const EPISODE_PAGE_LIMIT: usize = 100;
const MAX_EPISODE_PAGES: usize = 10;
const MAX_SEQUEL_SEASON: i32 = 50;
const MAX_CATALOG_SEASONS: i32 = 20;
const MAX_GENRES: usize = 6;
const MAX_TAGS: usize = 12;
const MAX_ACTORS: usize = 20;

const IGNORED_GENRE_TAGS: &[&str] = &[
    "tv",
    "web",
    "ova",
    "oad",
    "ona",
    "sp",
    "movie",
    "anime",
    "tv动画",
    "剧场版",
    "动画电影",
    "电影",
    "动画",
    "番剧",
    "新番",
    "续作",
    "泡面番",
    "表番",
    "里番",
    "日本",
    "日本动画",
    "中国",
    "国产",
    "国产动画",
    "欧美",
    "美国",
    "未确定",
    "未定",
    "原创",
    "漫改",
    "漫画改",
    "轻改",
    "轻小说改",
    "游戏改",
    "小说改",
];

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn non_empty_str(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn non_empty(value: String) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn push_unique_ci(out: &mut Vec<String>, candidate: &str) {
    let trimmed = candidate.trim();
    if !trimmed.is_empty()
        && !out
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(trimmed))
    {
        out.push(trimmed.to_string());
    }
}

#[derive(Debug, Default, Deserialize)]
struct BangumiImages {
    #[serde(default)]
    large: Option<String>,
    #[serde(default)]
    common: Option<String>,
    #[serde(default)]
    medium: Option<String>,
    #[serde(default)]
    small: Option<String>,
}

impl BangumiImages {
    fn best_poster(&self) -> Option<String> {
        non_empty_str(self.large.as_deref())
            .or_else(|| non_empty_str(self.common.as_deref()))
            .or_else(|| non_empty_str(self.medium.as_deref()))
            .map(str::to_string)
    }

    fn best_thumb(&self) -> Option<String> {
        non_empty_str(self.medium.as_deref())
            .or_else(|| non_empty_str(self.common.as_deref()))
            .or_else(|| non_empty_str(self.large.as_deref()))
            .map(str::to_string)
    }

    fn best_person_image(&self) -> Option<String> {
        non_empty_str(self.medium.as_deref())
            .or_else(|| non_empty_str(self.large.as_deref()))
            .or_else(|| non_empty_str(self.common.as_deref()))
            .or_else(|| non_empty_str(self.small.as_deref()))
            .map(str::to_string)
    }
}

#[derive(Debug, Default, Deserialize)]
struct BangumiInfoboxItem {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    key: String,
    #[serde(default)]
    value: serde_json::Value,
}

#[derive(Debug, Default, Deserialize)]
struct BangumiSearchResponse {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    data: Vec<BangumiSearchItem>,
}

#[derive(Debug, Default, Deserialize)]
struct BangumiSearchItem {
    id: i64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    name_cn: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    summary: String,
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    platform: Option<String>,
    #[serde(default)]
    images: Option<BangumiImages>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    infobox: Vec<BangumiInfoboxItem>,
}

#[derive(Debug, Default, Deserialize)]
struct BangumiRating {
    #[serde(default)]
    score: Option<f32>,
}

#[derive(Debug, Default, Clone, Deserialize)]
struct BangumiTag {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    name: String,
    #[serde(default)]
    count: i64,
}

#[derive(Debug, Default, Deserialize)]
struct BangumiSubject {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    name_cn: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    summary: String,
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    images: Option<BangumiImages>,
    #[serde(default)]
    rating: Option<BangumiRating>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    tags: Vec<BangumiTag>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    infobox: Vec<BangumiInfoboxItem>,
}

#[derive(Debug, Default, Deserialize)]
struct BangumiCharacter {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    actors: Vec<BangumiActor>,
}

#[derive(Debug, Default, Deserialize)]
struct BangumiActor {
    #[serde(default)]
    id: i64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    name: String,
    #[serde(default)]
    images: Option<BangumiImages>,
}

#[derive(Debug, Default, Deserialize)]
struct BangumiPerson {
    #[serde(default)]
    id: i64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    relation: String,
    #[serde(default)]
    images: Option<BangumiImages>,
}

#[derive(Debug, Default, Deserialize)]
struct BangumiRelatedSubject {
    #[serde(default)]
    id: i64,
    #[serde(rename = "type", default)]
    subject_type: i32,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    relation: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    name_cn: String,
    #[serde(default)]
    platform: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct BangumiEpisodesResponse {
    #[serde(default)]
    total: usize,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    data: Vec<BangumiEpisode>,
}

#[derive(Debug, Default, Deserialize)]
struct BangumiEpisode {
    id: i64,
    #[serde(rename = "type", default)]
    ep_type: i32,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    name_cn: String,
    #[serde(default)]
    sort: f64,
    #[serde(default)]
    ep: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    airdate: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    duration: String,
    #[serde(default)]
    duration_seconds: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    desc: String,
}

#[derive(Clone)]
pub struct BangumiProvider {
    pub(crate) http: ProviderHttp,
    access_token: Option<String>,
}

impl BangumiProvider {
    pub fn new(access_token: Option<String>, max_concurrent: usize) -> Self {
        Self::with_proxy(access_token, max_concurrent, None)
    }

    pub fn with_proxy(
        access_token: Option<String>,
        max_concurrent: usize,
        proxy_url: Option<&str>,
    ) -> Self {
        Self {
            http: ProviderHttp::new(
                "Bangumi",
                BANGUMI_BASE,
                proxy_url,
                max_concurrent,
                BANGUMI_MIN_INTERVAL,
            ),
            access_token: non_empty_config_value(access_token),
        }
    }

    pub fn with_shared_rate_limiter(mut self, rate_limiter: Arc<ProviderRateLimiter>) -> Self {
        self.http.rate_limiter = rate_limiter;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_base_url(
        access_token: Option<String>,
        base_url: impl AsRef<str>,
        max_concurrent: usize,
    ) -> Self {
        Self {
            http: ProviderHttp::new(
                "Bangumi",
                base_url.as_ref(),
                None,
                max_concurrent,
                std::time::Duration::ZERO,
            ),
            access_token: non_empty_config_value(access_token),
        }
    }

    fn apply_headers(&self, request: RequestBuilder) -> RequestBuilder {
        let request = request
            .header(USER_AGENT, BANGUMI_USER_AGENT)
            .header(ACCEPT, "application/json");
        if let Some(ref token) = self.access_token {
            request.bearer_auth(token)
        } else {
            request
        }
    }

    fn is_cancelled(&self) -> bool {
        self.http.cancel_rx.as_ref().is_some_and(|rx| *rx.borrow())
    }

    fn auth_scope(&self) -> &'static str {
        if self.access_token.is_some() {
            "auth"
        } else {
            "anon"
        }
    }

    async fn get_cached<T: DeserializeOwned>(&self, path: &str) -> AppResult<T> {
        let request = self
            .http
            .send_with_rate_limit_retry(Method::GET, path, |req| self.apply_headers(req));
        self.http
            .cached_get(path, &[("meta", self.auth_scope())], request)
            .await
    }

    async fn get_optional_list<T: DeserializeOwned>(&self, path: &str) -> AppResult<Vec<T>> {
        match self.get_cached::<Vec<T>>(path).await {
            Ok(items) => Ok(items),
            Err(error) if self.is_cancelled() => Err(error),
            Err(error) => {
                tracing::debug!(path, %error, "Bangumi optional endpoint unavailable");
                Ok(Vec::new())
            }
        }
    }

    async fn post_search(
        &self,
        keyword: &str,
        include_adult: bool,
    ) -> AppResult<BangumiSearchResponse> {
        let body = serde_json::json!({
            "keyword": keyword,
            "sort": "match",
            "filter": {
                "type": [2],
                "nsfw": include_adult,
            }
        });
        let nsfw = if include_adult { "true" } else { "false" };
        let request =
            self.http
                .send_with_rate_limit_retry(Method::POST, "/v0/search/subjects", |req| {
                    self.apply_headers(req)
                        .query(&[("limit", "15"), ("offset", "0")])
                        .json(&body)
                });
        self.http
            .cached_get(
                "/search/bangumi",
                &[
                    ("query", keyword),
                    ("include_adult", nsfw),
                    ("meta", self.auth_scope()),
                ],
                request,
            )
            .await
    }

    async fn get_episodes_page(
        &self,
        subject_id: &str,
        ep_type: u8,
        offset: usize,
    ) -> AppResult<BangumiEpisodesResponse> {
        let ep_type_str = ep_type.to_string();
        let limit_str = EPISODE_PAGE_LIMIT.to_string();
        let offset_str = offset.to_string();
        let request = self
            .http
            .send_with_rate_limit_retry(Method::GET, "/v0/episodes", |req| {
                self.apply_headers(req).query(&[
                    ("subject_id", subject_id),
                    ("type", ep_type_str.as_str()),
                    ("limit", limit_str.as_str()),
                    ("offset", offset_str.as_str()),
                ])
            });
        // ProviderHttp::cached_get keeps only allowlisted query names in its
        // normalized cache key (`id`, `type`, `page`, `meta`), so map
        // `(subject_id, ep_type, offset, auth_scope)` onto those keys to
        // prevent cross-subject and anon/auth cache collisions.
        self.http
            .cached_get(
                "/v0/episodes",
                &[
                    ("id", subject_id),
                    ("type", ep_type_str.as_str()),
                    ("page", offset_str.as_str()),
                    ("meta", self.auth_scope()),
                ],
                request,
            )
            .await
    }

    async fn fetch_subject_episodes(
        &self,
        subject_id: &str,
        ep_type: u8,
    ) -> AppResult<Vec<BangumiEpisode>> {
        let mut all = Vec::new();
        for page in 0..MAX_EPISODE_PAGES {
            let offset = page * EPISODE_PAGE_LIMIT;
            let resp = self.get_episodes_page(subject_id, ep_type, offset).await?;
            let page_len = resp.data.len();
            all.extend(resp.data);
            if page_len == 0
                || page_len < EPISODE_PAGE_LIMIT
                || (resp.total > 0 && all.len() >= resp.total)
            {
                break;
            }
        }
        Ok(all)
    }

    async fn fetch_related_subjects(
        &self,
        subject_id: &str,
    ) -> AppResult<Vec<BangumiRelatedSubject>> {
        let path = format!("/v0/subjects/{subject_id}/subjects");
        match self.get_cached(&path).await {
            Ok(items) => Ok(items),
            Err(AppError::NotFound(_)) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    async fn next_catalog_sequel(
        &self,
        current_id: &str,
        season_num: i32,
        visited: &mut HashSet<String>,
    ) -> AppResult<Option<String>> {
        let relations = match self.fetch_related_subjects(current_id).await {
            Ok(items) => items,
            Err(error) if self.is_cancelled() => return Err(error),
            Err(error) => {
                tracing::debug!(
                    subject_id = %current_id,
                    season_num,
                    %error,
                    "Bangumi related subjects unavailable while building catalog"
                );
                return Ok(None);
            }
        };
        let Some(next_id) = pick_sequel(&relations, visited) else {
            return Ok(None);
        };
        Ok(visited.insert(next_id.clone()).then_some(next_id))
    }

    async fn resolve_season_subject_id(
        &self,
        series_subject_id: &str,
        season_num: i32,
    ) -> AppResult<Option<String>> {
        if !(0..=MAX_SEQUEL_SEASON).contains(&season_num) {
            return Ok(None);
        }
        if season_num <= 1 {
            return Ok(Some(series_subject_id.to_string()));
        }

        let mut current = series_subject_id.to_string();
        let mut visited = HashSet::from([current.clone()]);
        for _ in 1..season_num {
            let relations = self.fetch_related_subjects(&current).await?;
            let Some(next_id) = pick_sequel(&relations, &visited) else {
                return Ok(None);
            };
            visited.insert(next_id.clone());
            current = next_id;
        }
        Ok(Some(current))
    }

    async fn subject_metadata(&self, external_id: &str) -> AppResult<MetadataResult> {
        let subject_id = validate_numeric_external_id(external_id, "Bangumi")?;
        let subject: BangumiSubject = self
            .get_cached(&format!("/v0/subjects/{subject_id}"))
            .await?;
        let characters: Vec<BangumiCharacter> = self
            .get_optional_list(&format!("/v0/subjects/{subject_id}/characters"))
            .await?;
        let persons: Vec<BangumiPerson> = self
            .get_optional_list(&format!("/v0/subjects/{subject_id}/persons"))
            .await?;

        Ok(build_subject_metadata(
            subject_id, subject, characters, persons,
        ))
    }

    async fn season_metadata(&self, external_id: &str) -> AppResult<MetadataResult> {
        if !external_id.contains(':') {
            let subject_id = validate_numeric_external_id(external_id, "Bangumi")?;
            let subject: BangumiSubject = self
                .get_cached(&format!("/v0/subjects/{subject_id}"))
                .await?;
            return Ok(build_season_metadata(subject_id, None, None, subject));
        }

        let (series_id, season_num) = parse_season_external_id(external_id)?;
        let target_id = self
            .resolve_season_subject_id(series_id, season_num)
            .await?
            .ok_or_else(|| {
                AppError::NotFound(format!(
                    "Bangumi sequel not found for subject {series_id} season {season_num}"
                ))
            })?;
        let subject: BangumiSubject = self
            .get_cached(&format!("/v0/subjects/{target_id}"))
            .await?;
        Ok(build_season_metadata(
            &target_id,
            Some(series_id),
            Some(season_num),
            subject,
        ))
    }

    async fn episode_metadata(&self, external_id: &str) -> AppResult<MetadataResult> {
        if !external_id.contains(':') {
            let ep_id = validate_numeric_external_id(external_id, "Bangumi")?;
            let ep: BangumiEpisode = self.get_cached(&format!("/v0/episodes/{ep_id}")).await?;
            let season = Some(if ep.ep_type == 1 { 0 } else { 1 });
            let episode = positive_episode_number(&ep);
            return Ok(build_episode_metadata(&ep, ep_id, None, season, episode));
        }

        let (series_id, season_num, episode_num) = parse_episode_external_id(external_id)?;
        let subject_id = self
            .resolve_season_subject_id(series_id, season_num)
            .await?
            .ok_or_else(|| {
                AppError::NotFound(format!(
                    "Bangumi sequel not found for subject {series_id} season {season_num}"
                ))
            })?;
        let ep_type = if season_num == 0 { 1 } else { 0 };
        let episodes = self.fetch_subject_episodes(&subject_id, ep_type).await?;
        let ep = find_matching_episode(&episodes, episode_num).ok_or_else(|| {
            AppError::NotFound(format!(
                "Bangumi episode S{season_num:02}E{episode_num:02} not found for subject {subject_id}"
            ))
        })?;
        let ep_id = ep.id.to_string();
        Ok(build_episode_metadata(
            ep,
            &ep_id,
            Some(series_id),
            Some(season_num),
            Some(episode_num),
        ))
    }
}

#[async_trait]
impl MetadataProvider for BangumiProvider {
    fn name(&self) -> &str {
        "Bangumi"
    }

    fn priority(&self) -> u32 {
        4
    }

    fn supports(&self, media_type: MediaType) -> bool {
        matches!(
            media_type,
            MediaType::Movie | MediaType::Series | MediaType::Season | MediaType::Episode
        )
    }

    async fn search(&self, query: &MetadataSearchQuery) -> AppResult<Vec<MetadataSearchResult>> {
        let keyword = query.name.trim();
        if keyword.is_empty() {
            return Ok(Vec::new());
        }
        let resp = self.post_search(keyword, query.include_adult).await?;
        let mut ranked: Vec<(i32, u8, MetadataSearchResult)> = resp
            .data
            .into_iter()
            .filter(|item| item.id > 0)
            .map(|item| {
                let p_rank = search_platform_bonus(query.media_type, item.platform.as_deref());
                let result = search_item_to_result(item, self.name());
                let score = score_search_result(query, &result);
                (score, p_rank, result)
            })
            .collect();

        ranked.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
        Ok(ranked.into_iter().map(|(_, _, result)| result).collect())
    }

    async fn get_metadata(
        &self,
        external_id: &str,
        media_type: MediaType,
        _language: Option<&str>,
    ) -> AppResult<MetadataResult> {
        match media_type {
            MediaType::Movie | MediaType::Series => self.subject_metadata(external_id).await,
            MediaType::Season => self.season_metadata(external_id).await,
            MediaType::Episode => self.episode_metadata(external_id).await,
            MediaType::Person => Err(AppError::ValidationError(
                "Bangumi does not support direct person metadata lookup".into(),
            )),
        }
    }

    async fn get_images(
        &self,
        external_id: &str,
        media_type: MediaType,
    ) -> AppResult<Vec<RemoteImageResult>> {
        let target_id = match media_type {
            MediaType::Movie | MediaType::Series => {
                validate_numeric_external_id(external_id, "Bangumi")?.to_string()
            }
            MediaType::Season => {
                if external_id.contains(':') {
                    let (series_id, season_num) = parse_season_external_id(external_id)?;
                    self.resolve_season_subject_id(series_id, season_num)
                        .await?
                        .ok_or_else(|| {
                            AppError::NotFound(format!(
                                "Bangumi sequel not found for subject {series_id} season {season_num}"
                            ))
                        })?
                } else {
                    validate_numeric_external_id(external_id, "Bangumi")?.to_string()
                }
            }
            MediaType::Episode | MediaType::Person => return Ok(Vec::new()),
        };

        let subject: BangumiSubject = self
            .get_cached(&format!("/v0/subjects/{target_id}"))
            .await?;
        let Some(images) = subject.images else {
            return Ok(Vec::new());
        };
        let Some(url) = images.best_poster() else {
            return Ok(Vec::new());
        };
        Ok(vec![RemoteImageResult {
            url,
            thumbnail_url: images.best_thumb(),
            image_type: "Primary".into(),
            width: None,
            height: None,
            language: None,
            provider_name: self.name().into(),
            rating: None,
            vote_count: None,
        }])
    }

    async fn get_episode_catalog(
        &self,
        external_id: &str,
        _language: Option<&str>,
    ) -> AppResult<Vec<EpisodeCatalogEntry>> {
        let subject_id = validate_numeric_external_id(external_id, "Bangumi")?;
        let mut seen = HashSet::new();
        let mut entries = Vec::new();

        let sp_eps = match self.fetch_subject_episodes(subject_id, 1).await {
            Ok(eps) => eps,
            Err(AppError::NotFound(_)) => Vec::new(),
            Err(error) => return Err(error),
        };
        append_catalog_entries(&mut entries, &mut seen, 0, sp_eps);

        let mut current_id = subject_id.to_string();
        let mut visited = HashSet::from([current_id.clone()]);
        for season_num in 1..=MAX_CATALOG_SEASONS {
            let main_eps = match self.fetch_subject_episodes(&current_id, 0).await {
                Ok(eps) => eps,
                Err(error) if season_num == 1 || self.is_cancelled() => return Err(error),
                Err(error) => {
                    tracing::debug!(
                        subject_id = %current_id,
                        season_num,
                        %error,
                        "Bangumi sequel episode list unavailable while building catalog"
                    );
                    break;
                }
            };
            append_catalog_entries(&mut entries, &mut seen, season_num, main_eps);
            if season_num == MAX_CATALOG_SEASONS {
                break;
            }
            let Some(next_id) = self
                .next_catalog_sequel(&current_id, season_num, &mut visited)
                .await?
            else {
                break;
            };
            current_id = next_id;
        }

        entries.sort_by_key(|entry| (entry.season_number, entry.episode_number));
        Ok(entries)
    }
}

fn search_platform_bonus(media_type: Option<MediaType>, platform: Option<&str>) -> u8 {
    let Some(platform) = non_empty_str(platform) else {
        return 0;
    };
    match media_type {
        Some(MediaType::Movie) => match platform {
            "剧场版" => 2,
            "OVA" => 1,
            _ => 0,
        },
        Some(MediaType::Series) => match platform {
            "TV" | "WEB" => 2,
            "OVA" => 1,
            _ => 0,
        },
        _ => 0,
    }
}

fn search_item_to_result(item: BangumiSearchItem, provider_name: &str) -> MetadataSearchResult {
    let mut alternate_names = Vec::new();
    push_unique_ci(&mut alternate_names, &item.name);
    push_unique_ci(&mut alternate_names, &item.name_cn);
    for alias in extract_infobox_values(&item.infobox, &["别名"], false) {
        push_unique_ci(&mut alternate_names, &alias);
    }

    let name = non_empty_str(Some(&item.name_cn))
        .or_else(|| non_empty_str(Some(&item.name)))
        .unwrap_or_default()
        .to_string();
    let original_name = non_empty(item.name);
    let premiere_date = item.date.and_then(non_empty);
    let year = provider_year(None, premiere_date.as_deref());
    let overview = non_empty(item.summary);
    let image_url = item.images.as_ref().and_then(BangumiImages::best_poster);
    let id = item.id.to_string();

    MetadataSearchResult {
        provider_name: provider_name.into(),
        external_id: id.clone(),
        name,
        original_name,
        alternate_names,
        year,
        premiere_date,
        overview,
        image_url,
        provider_ids: HashMap::from([("Bangumi".into(), id)]),
    }
}

fn build_subject_metadata(
    subject_id: &str,
    subject: BangumiSubject,
    characters: Vec<BangumiCharacter>,
    persons: Vec<BangumiPerson>,
) -> MetadataResult {
    let premiere_date = subject.date.and_then(non_empty);
    let year = provider_year(None, premiere_date.as_deref());
    let community_rating = subject
        .rating
        .and_then(|rating| rating.score)
        .filter(|score| score.is_finite() && *score > 0.0 && *score <= 10.0);
    let primary_image_url = subject.images.as_ref().and_then(BangumiImages::best_poster);
    let title = non_empty_str(Some(&subject.name_cn))
        .or_else(|| non_empty_str(Some(&subject.name)))
        .map(str::to_string);
    let original_title = non_empty(subject.name);
    let overview = non_empty(subject.summary);

    let studios = extract_studios(&persons, &subject.infobox);
    let directors = extract_directors(&persons, &subject.infobox);
    let writers = extract_writers(&persons);
    let actors = extract_actors(characters);
    let (genres, tags) = extract_genres_and_tags(&subject.tags, &studios);

    MetadataResult {
        title,
        original_title,
        overview,
        year,
        premiere_date,
        community_rating,
        genres,
        tags,
        studios,
        directors,
        writers,
        actors,
        primary_image_url,
        provider_ids: HashMap::from([("Bangumi".into(), subject_id.to_string())]),
        ..Default::default()
    }
}

fn build_season_metadata(
    target_id: &str,
    series_id: Option<&str>,
    season_num: Option<i32>,
    subject: BangumiSubject,
) -> MetadataResult {
    let premiere_date = subject.date.and_then(non_empty);
    let year = provider_year(None, premiere_date.as_deref());
    let community_rating = subject
        .rating
        .and_then(|rating| rating.score)
        .filter(|score| score.is_finite() && *score > 0.0 && *score <= 10.0);
    let primary_image_url = subject.images.as_ref().and_then(BangumiImages::best_poster);

    let (title, original_title, overview) = if season_num == Some(0) {
        (Some("特别篇".into()), None, None)
    } else {
        let title = non_empty_str(Some(&subject.name_cn))
            .or_else(|| non_empty_str(Some(&subject.name)))
            .map(str::to_string);
        (title, non_empty(subject.name), non_empty(subject.summary))
    };

    let mut provider_ids = HashMap::from([("Bangumi".into(), target_id.to_string())]);
    if let Some(series_id) = series_id {
        provider_ids.insert("BangumiSeries".into(), series_id.to_string());
    }

    MetadataResult {
        title,
        original_title,
        overview,
        year,
        premiere_date,
        community_rating,
        primary_image_url,
        season_number: season_num,
        provider_ids,
        ..Default::default()
    }
}

fn build_episode_metadata(
    ep: &BangumiEpisode,
    ep_id: &str,
    series_id: Option<&str>,
    season_num: Option<i32>,
    episode_num: Option<i32>,
) -> MetadataResult {
    let title = non_empty_str(Some(&ep.name_cn))
        .or_else(|| non_empty_str(Some(&ep.name)))
        .map(str::to_string);
    let original_title = non_empty_str(Some(&ep.name)).map(str::to_string);
    let overview = non_empty_str(Some(&ep.desc)).map(str::to_string);
    let premiere_date = non_empty_str(Some(&ep.airdate)).map(str::to_string);
    let year = provider_year(None, premiere_date.as_deref());
    let runtime_minutes = parse_duration_minutes(&ep.duration).or_else(|| {
        ep.duration_seconds
            .filter(|secs| *secs > 0)
            .and_then(|secs| i32::try_from((secs + 30) / 60).ok())
            .filter(|mins| *mins > 0)
    });

    let mut provider_ids = HashMap::from([("Bangumi".into(), ep_id.to_string())]);
    if let Some(series_id) = series_id {
        provider_ids.insert("BangumiSeries".into(), series_id.to_string());
    }

    MetadataResult {
        title,
        original_title,
        overview,
        year,
        premiere_date,
        runtime_minutes,
        season_number: season_num,
        episode_number: episode_num,
        provider_ids,
        ..Default::default()
    }
}

fn extract_infobox_values(
    infobox: &[BangumiInfoboxItem],
    keys: &[&str],
    split_delimiters: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    for item in infobox {
        if !keys.iter().any(|k| *k == item.key.trim()) {
            continue;
        }
        match &item.value {
            serde_json::Value::String(text) if split_delimiters => {
                for part in text.split(['、', '，', ',']) {
                    for sub in part.split(" / ") {
                        push_unique_ci(&mut out, sub);
                    }
                }
            }
            serde_json::Value::String(text) => push_unique_ci(&mut out, text),
            serde_json::Value::Array(arr) => {
                for entry in arr {
                    let candidate = entry
                        .as_str()
                        .or_else(|| entry.get("v").and_then(serde_json::Value::as_str));
                    if let Some(value) = candidate {
                        push_unique_ci(&mut out, value);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn extract_studios(persons: &[BangumiPerson], infobox: &[BangumiInfoboxItem]) -> Vec<String> {
    let mut studios = Vec::new();
    for person in persons {
        if matches!(person.relation.trim(), "动画制作" | "制作") {
            push_unique_ci(&mut studios, &person.name);
        }
    }
    if studios.is_empty() {
        for studio in extract_infobox_values(infobox, &["动画制作", "制作"], true) {
            push_unique_ci(&mut studios, &studio);
        }
    }
    studios
}

fn person_from_bangumi(person: &BangumiPerson) -> PersonInfo {
    let mut provider_ids = HashMap::new();
    if person.id > 0 {
        provider_ids.insert("Bangumi".into(), person.id.to_string());
    }
    PersonInfo {
        name: person.name.trim().to_string(),
        role: non_empty_str(Some(&person.relation)).map(str::to_string),
        order: None,
        image_url: person
            .images
            .as_ref()
            .and_then(BangumiImages::best_person_image),
        provider_ids,
    }
}

fn push_unique_person(out: &mut Vec<PersonInfo>, seen: &mut HashSet<String>, person: PersonInfo) {
    if person.name.is_empty() {
        return;
    }
    let key = person
        .provider_ids
        .get("Bangumi")
        .map(|id| format!("id:{id}"))
        .unwrap_or_else(|| format!("name:{}", person.name.to_ascii_lowercase()));
    if seen.insert(key) {
        out.push(person);
    }
}

fn extract_directors(persons: &[BangumiPerson], infobox: &[BangumiInfoboxItem]) -> Vec<PersonInfo> {
    let mut directors = Vec::new();
    let mut seen = HashSet::new();
    for person in persons {
        if matches!(
            person.relation.trim(),
            "导演" | "监督" | "总导演" | "总监督"
        ) {
            push_unique_person(&mut directors, &mut seen, person_from_bangumi(person));
        }
    }
    if directors.is_empty() {
        for name in extract_infobox_values(infobox, &["导演", "监督", "总导演", "总监督"], true)
        {
            push_unique_person(
                &mut directors,
                &mut seen,
                PersonInfo {
                    name,
                    role: Some("导演".into()),
                    ..Default::default()
                },
            );
        }
    }
    directors
}

fn extract_writers(persons: &[BangumiPerson]) -> Vec<PersonInfo> {
    let mut writers = Vec::new();
    let mut seen = HashSet::new();
    for person in persons {
        if matches!(person.relation.trim(), "系列构成" | "脚本" | "原作") {
            push_unique_person(&mut writers, &mut seen, person_from_bangumi(person));
        }
    }
    writers
}

fn extract_actors(characters: Vec<BangumiCharacter>) -> Vec<PersonInfo> {
    let mut actors = Vec::new();
    let mut seen = HashSet::new();
    for character in characters {
        let role = non_empty(character.name);
        for actor in character.actors {
            if actors.len() >= MAX_ACTORS {
                return actors;
            }
            let Some(name) = non_empty(actor.name) else {
                continue;
            };
            let dedup_key = if actor.id > 0 {
                format!("id:{}", actor.id)
            } else {
                format!("name:{}", name.to_ascii_lowercase())
            };
            if !seen.insert(dedup_key) {
                continue;
            }
            let mut provider_ids = HashMap::new();
            if actor.id > 0 {
                provider_ids.insert("Bangumi".into(), actor.id.to_string());
            }
            let order = i32::try_from(actors.len()).ok();
            actors.push(PersonInfo {
                name,
                role: role.clone(),
                order,
                image_url: actor
                    .images
                    .as_ref()
                    .and_then(BangumiImages::best_person_image),
                provider_ids,
            });
        }
    }
    actors
}

fn is_year_or_date_tag(tag: &str) -> bool {
    tag.bytes().all(|b| b.is_ascii_digit())
        || (tag.len() >= 4 && tag.as_bytes()[..4].iter().all(u8::is_ascii_digit))
        || tag
            .strip_suffix('月')
            .is_some_and(|prefix| !prefix.is_empty() && prefix.bytes().all(|b| b.is_ascii_digit()))
}

fn is_meaningful_genre(tag: &str, studios: &[String]) -> bool {
    let trimmed = tag.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 16 || is_year_or_date_tag(trimmed) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if IGNORED_GENRE_TAGS.contains(&lower.as_str()) {
        return false;
    }
    !studios
        .iter()
        .any(|studio| studio.eq_ignore_ascii_case(trimmed))
}

fn extract_genres_and_tags(
    raw_tags: &[BangumiTag],
    studios: &[String],
) -> (Vec<String>, Vec<String>) {
    let mut sorted = raw_tags.to_vec();
    sorted.sort_by_key(|left| std::cmp::Reverse(left.count));

    let mut genres = Vec::new();
    let mut tags = Vec::new();
    for tag in &sorted {
        let name = tag.name.trim();
        if name.is_empty() {
            continue;
        }
        if tags.len() < MAX_TAGS {
            push_unique_ci(&mut tags, name);
        }
        if genres.len() < MAX_GENRES && is_meaningful_genre(name, studios) {
            push_unique_ci(&mut genres, name);
        }
    }
    if genres.is_empty() {
        genres.push("动画".into());
    }
    (genres, tags)
}

fn sequel_platform_rank(rel: &BangumiRelatedSubject) -> u8 {
    if let Some(platform) = non_empty_str(rel.platform.as_deref()) {
        return match platform {
            "TV" | "WEB" => 0,
            "OVA" => 2,
            "剧场版" => 3,
            _ => 1,
        };
    }
    let combined = format!("{} {}", rel.name, rel.name_cn);
    if combined.contains("剧场版")
        || combined.contains("劇場版")
        || combined.to_ascii_lowercase().contains("movie")
    {
        3
    } else if combined.to_ascii_uppercase().contains("OVA")
        || combined.to_ascii_uppercase().contains("OAD")
    {
        2
    } else {
        1
    }
}

fn pick_sequel(relations: &[BangumiRelatedSubject], visited: &HashSet<String>) -> Option<String> {
    relations
        .iter()
        .filter(|rel| {
            rel.subject_type == 2
                && rel.relation.trim() == "续集"
                && rel.id > 0
                && !visited.contains(&rel.id.to_string())
        })
        .min_by_key(|rel| (sequel_platform_rank(rel), rel.id))
        .map(|rel| rel.id.to_string())
}

fn parse_non_negative_int(raw: &str, label: &str) -> AppResult<i32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(AppError::ValidationError(format!(
            "Invalid Bangumi {label}"
        )));
    }
    trimmed
        .parse::<i32>()
        .map_err(|_| AppError::ValidationError(format!("Invalid Bangumi {label}")))
}

fn parse_season_external_id(external_id: &str) -> AppResult<(&str, i32)> {
    let parts: Vec<&str> = external_id.split(':').map(str::trim).collect();
    if parts.len() != 2 {
        return Err(AppError::ValidationError(
            "Bangumi season id must be subject_id:season_number".into(),
        ));
    }
    let series_id = validate_numeric_external_id(parts[0], "Bangumi")?;
    let season = parse_non_negative_int(parts[1], "season number")?;
    Ok((series_id, season))
}

fn parse_episode_external_id(external_id: &str) -> AppResult<(&str, i32, i32)> {
    let parts: Vec<&str> = external_id.split(':').map(str::trim).collect();
    if parts.len() != 3 {
        return Err(AppError::ValidationError(
            "Bangumi episode id must be subject_id:season_number:episode_number".into(),
        ));
    }
    let series_id = validate_numeric_external_id(parts[0], "Bangumi")?;
    let season = parse_non_negative_int(parts[1], "season number")?;
    let episode = parse_non_negative_int(parts[2], "episode number")?;
    if episode <= 0 {
        return Err(AppError::ValidationError(
            "Invalid Bangumi episode number".into(),
        ));
    }
    Ok((series_id, season, episode))
}

fn find_matching_episode(episodes: &[BangumiEpisode], episode_num: i32) -> Option<&BangumiEpisode> {
    let target = f64::from(episode_num);
    episodes
        .iter()
        .find(|ep| ep.ep.is_some_and(|n| (n - target).abs() < 0.001))
        .or_else(|| episodes.iter().find(|ep| (ep.sort - target).abs() < 0.001))
}

fn positive_episode_number(ep: &BangumiEpisode) -> Option<i32> {
    let candidate = ep.ep.filter(|v| *v >= 1.0).unwrap_or(ep.sort);
    if (1.0..=f64::from(i32::MAX)).contains(&candidate) && candidate.fract().abs() < 0.001 {
        Some(candidate.round() as i32)
    } else {
        None
    }
}

fn append_catalog_entries(
    entries: &mut Vec<EpisodeCatalogEntry>,
    seen: &mut HashSet<(i32, i32)>,
    season_number: i32,
    episodes: Vec<BangumiEpisode>,
) {
    for ep in episodes {
        let Some(episode_number) = positive_episode_number(&ep) else {
            continue;
        };
        if !seen.insert((season_number, episode_number)) {
            continue;
        }
        let premiere_date = non_empty(ep.airdate);
        let production_year = provider_year(None, premiere_date.as_deref());
        let name = non_empty_str(Some(&ep.name_cn))
            .or_else(|| non_empty_str(Some(&ep.name)))
            .map(str::to_string);
        entries.push(EpisodeCatalogEntry {
            season_number,
            episode_number,
            name,
            overview: non_empty(ep.desc),
            premiere_date,
            production_year,
        });
    }
}

fn parse_duration_minutes(raw: &str) -> Option<i32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains(':') {
        let parts: Vec<i32> = trimmed
            .split(':')
            .map(|part| part.trim().parse::<i32>().ok())
            .collect::<Option<_>>()?;
        let minutes = match parts.as_slice() {
            [hours, mins, _secs] => hours.checked_mul(60)?.checked_add(*mins)?,
            [mins, _secs] => *mins,
            _ => return None,
        };
        return (minutes > 0).then_some(minutes);
    }
    let lower = trimmed.to_ascii_lowercase();
    let numeric = lower
        .strip_suffix("mins")
        .or_else(|| lower.strip_suffix("min"))
        .or_else(|| lower.strip_suffix('m'))
        .or_else(|| lower.strip_suffix("分钟"))
        .or_else(|| lower.strip_suffix('分'))
        .unwrap_or(&lower)
        .trim();
    numeric.parse::<i32>().ok().filter(|minutes| *minutes > 0)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::JoinHandle;

    use super::*;
    use crate::provider::MIN_AUTO_MATCH_SCORE;

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        method: String,
        target: String,
        headers: HashMap<String, String>,
        body: String,
    }

    type RouteHandler = Arc<dyn Fn(&RecordedRequest) -> (u16, String) + Send + Sync>;

    struct MockBangumiServer {
        base_url: String,
        recorded: Arc<Mutex<Vec<RecordedRequest>>>,
        handle: JoinHandle<()>,
    }

    impl Drop for MockBangumiServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    impl MockBangumiServer {
        async fn start(
            handler: impl Fn(&RecordedRequest) -> (u16, String) + Send + Sync + 'static,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let recorded = Arc::new(Mutex::new(Vec::new()));
            let recorded_clone = Arc::clone(&recorded);
            let handler: RouteHandler = Arc::new(handler);

            let handle = tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let recorded = Arc::clone(&recorded_clone);
                    let handler = Arc::clone(&handler);
                    tokio::spawn(async move {
                        if let Some(req) = read_http_request(&mut socket).await {
                            let (status, body) = handler(&req);
                            recorded.lock().unwrap().push(req);
                            let response = format!(
                                "HTTP/1.1 {status} Status\r\nConnection: close\r\n\
                                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = socket.write_all(response.as_bytes()).await;
                        }
                    });
                }
            });

            Self {
                base_url,
                recorded,
                handle,
            }
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            self.recorded.lock().unwrap().clone()
        }
    }

    async fn read_http_request(socket: &mut TcpStream) -> Option<RecordedRequest> {
        let mut reader = BufReader::new(socket);
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).await.ok()? == 0 {
            return None;
        }
        let mut parts = request_line.split_whitespace();
        let method = parts.next()?.to_string();
        let target = parts.next()?.to_string();

        let mut headers = HashMap::new();
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await.ok()? == 0 {
                break;
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                let lower = name.trim().to_ascii_lowercase();
                let val = value.trim().to_string();
                if lower == "content-length" {
                    content_length = val.parse().unwrap_or(0);
                }
                headers.insert(lower, val);
            }
        }
        let mut body_bytes = vec![0u8; content_length];
        if content_length > 0 {
            reader.read_exact(&mut body_bytes).await.ok()?;
        }
        let body = String::from_utf8_lossy(&body_bytes).into_owned();
        Some(RecordedRequest {
            method,
            target,
            headers,
            body,
        })
    }

    #[test]
    fn parses_bangumi_episode_durations() {
        assert_eq!(parse_duration_minutes("24m"), Some(24));
        assert_eq!(parse_duration_minutes("24min"), Some(24));
        assert_eq!(parse_duration_minutes("24分"), Some(24));
        assert_eq!(parse_duration_minutes("24分钟"), Some(24));
        assert_eq!(parse_duration_minutes("00:24:00"), Some(24));
        assert_eq!(parse_duration_minutes("01:30:00"), Some(90));
        assert_eq!(parse_duration_minutes("24:00"), Some(24));
        assert_eq!(parse_duration_minutes("24"), Some(24));
        assert_eq!(parse_duration_minutes("00:00:00"), None);
        assert_eq!(parse_duration_minutes(""), None);
    }

    #[tokio::test]
    async fn search_sends_required_headers_optional_bearer_and_extracts_aliases() -> AppResult<()> {
        let server = MockBangumiServer::start(|req| {
            assert_eq!(req.method, "POST");
            assert_eq!(req.target, "/v0/search/subjects?limit=15&offset=0");
            (
                200,
                serde_json::json!({
                    "total": 2,
                    "data": [
                        {
                            "id": 400603,
                            "name": "葬送のフリーレン",
                            "name_cn": "葬送的芙莉莲",
                            "summary": "剧场总集篇",
                            "date": "2023-09-29",
                            "platform": "剧场版",
                            "images": { "large": "https://img.example/movie.jpg" }
                        },
                        {
                            "id": 400602,
                            "name": "葬送のフリーレン",
                            "name_cn": "葬送的芙莉莲",
                            "summary": "勇者一行打倒魔王之后的故事",
                            "date": "2023-09-29",
                            "platform": "TV",
                            "images": { "large": "https://img.example/tv.jpg" },
                            "infobox": [
                                {
                                    "key": "别名",
                                    "value": [
                                        { "k": "英文名", "v": "Frieren: Beyond Journey's End" },
                                        { "v": "Sousou no Frieren" }
                                    ]
                                }
                            ]
                        }
                    ]
                })
                .to_string(),
            )
        })
        .await;

        let anon = BangumiProvider::with_base_url(None, &server.base_url, 2);
        let series_query = MetadataSearchQuery {
            name: "葬送的芙莉莲".into(),
            year: Some(2023),
            media_type: Some(MediaType::Series),
            include_adult: false,
            ..Default::default()
        };
        let series_hits = anon.search(&series_query).await?;
        assert_eq!(series_hits.len(), 2);
        // TV platform sorts ahead of 剧场版 for Series on equal title/year score
        assert_eq!(series_hits[0].external_id, "400602");
        assert_eq!(series_hits[0].name, "葬送的芙莉莲");
        assert_eq!(
            series_hits[0].original_name.as_deref(),
            Some("葬送のフリーレン")
        );
        assert!(
            series_hits[0]
                .alternate_names
                .iter()
                .any(|a| a == "Frieren: Beyond Journey's End")
        );
        assert_eq!(series_hits[0].year, Some(2023));
        assert_eq!(
            series_hits[0].image_url.as_deref(),
            Some("https://img.example/tv.jpg")
        );
        assert_eq!(series_hits[0].provider_ids["Bangumi"], "400602");

        // Verify alias matching works for English query
        let en_query = MetadataSearchQuery {
            name: "Frieren: Beyond Journey's End".into(),
            year: Some(2023),
            media_type: Some(MediaType::Series),
            ..Default::default()
        };
        assert!(score_search_result(&en_query, &series_hits[0]) >= MIN_AUTO_MATCH_SCORE);

        // Movie query prefers 剧场版 while authenticated request sends Bearer token
        let authed =
            BangumiProvider::with_base_url(Some("bgm-secret-token".into()), &server.base_url, 2);
        let movie_query = MetadataSearchQuery {
            name: "葬送的芙莉莲".into(),
            year: Some(2023),
            media_type: Some(MediaType::Movie),
            include_adult: true,
            ..Default::default()
        };
        let movie_hits = authed.search(&movie_query).await?;
        assert_eq!(movie_hits[0].external_id, "400603");

        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].headers.get("user-agent").map(String::as_str),
            Some(BANGUMI_USER_AGENT)
        );
        assert_eq!(
            requests[0].headers.get("accept").map(String::as_str),
            Some("application/json")
        );
        assert!(!requests[0].headers.contains_key("authorization"));
        let body0: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body0["filter"]["type"], serde_json::json!([2]));
        assert_eq!(body0["filter"]["nsfw"], serde_json::json!(false));

        assert_eq!(
            requests[1].headers.get("authorization").map(String::as_str),
            Some("Bearer bgm-secret-token")
        );
        let body1: serde_json::Value = serde_json::from_str(&requests[1].body).unwrap();
        assert_eq!(body1["filter"]["nsfw"], serde_json::json!(true));
        Ok(())
    }

    #[tokio::test]
    async fn subject_detail_maps_credits_studios_rating_genres_and_poster() -> AppResult<()> {
        let server = MockBangumiServer::start(|req| match req.target.as_str() {
            "/v0/subjects/400602" => (
                200,
                serde_json::json!({
                    "id": 400602,
                    "name": "葬送のフリーレン",
                    "name_cn": "葬送的芙莉莲",
                    "summary": "打倒魔王后的旅程。",
                    "date": "2023-09-29",
                    "images": {
                        "large": "https://img.example/large.jpg",
                        "medium": "https://img.example/medium.jpg"
                    },
                    "rating": { "score": 8.6 },
                    "tags": [
                        { "name": "2023年10月", "count": 5000 },
                        { "name": "TV", "count": 4800 },
                        { "name": "MADHOUSE", "count": 4500 },
                        { "name": "奇幻", "count": 4200 },
                        { "name": "治愈", "count": 3900 },
                        { "name": "冒险", "count": 3500 },
                        { "name": "日本", "count": 3000 }
                    ],
                    "infobox": []
                })
                .to_string(),
            ),
            "/v0/subjects/400602/characters" => (
                200,
                serde_json::json!([
                    {
                        "id": 109480,
                        "name": "フリーレン",
                        "actors": [
                            {
                                "id": 7575,
                                "name": "種﨑敦美",
                                "images": { "medium": "https://img.example/va1.jpg" }
                            }
                        ]
                    },
                    {
                        "id": 109481,
                        "name": "フェルン",
                        "actors": [
                            {
                                "id": 34470,
                                "name": "市ノ瀬加那",
                                "images": { "large": "https://img.example/va2.jpg" }
                            }
                        ]
                    }
                ])
                .to_string(),
            ),
            "/v0/subjects/400602/persons" => (
                200,
                serde_json::json!([
                    { "id": 6073, "name": "斎藤圭一郎", "relation": "导演" },
                    { "id": 1001, "name": "鈴木智尋", "relation": "系列构成" },
                    { "id": 603, "name": "MADHOUSE", "relation": "动画制作" }
                ])
                .to_string(),
            ),
            _ => (404, r#"{"title":"Not Found"}"#.into()),
        })
        .await;

        let provider = BangumiProvider::with_base_url(None, &server.base_url, 2);
        let detail = provider
            .get_metadata("400602", MediaType::Series, Some("zh-CN"))
            .await?;

        assert_eq!(detail.title.as_deref(), Some("葬送的芙莉莲"));
        assert_eq!(detail.original_title.as_deref(), Some("葬送のフリーレン"));
        assert_eq!(detail.overview.as_deref(), Some("打倒魔王后的旅程。"));
        assert_eq!(detail.premiere_date.as_deref(), Some("2023-09-29"));
        assert_eq!(detail.year, Some(2023));
        assert_eq!(detail.community_rating, Some(8.6));
        assert_eq!(detail.studios, vec!["MADHOUSE"]);
        assert_eq!(detail.genres, vec!["奇幻", "治愈", "冒险"]);
        assert!(detail.tags.contains(&"2023年10月".to_string()));
        assert_eq!(detail.directors.len(), 1);
        assert_eq!(detail.directors[0].name, "斎藤圭一郎");
        assert_eq!(detail.writers.len(), 1);
        assert_eq!(detail.writers[0].name, "鈴木智尋");
        assert_eq!(detail.actors.len(), 2);
        assert_eq!(detail.actors[0].name, "種﨑敦美");
        assert_eq!(detail.actors[0].role.as_deref(), Some("フリーレン"));
        assert_eq!(detail.actors[0].provider_ids["Bangumi"], "7575");
        assert_eq!(
            detail.actors[0].image_url.as_deref(),
            Some("https://img.example/va1.jpg")
        );
        assert_eq!(
            detail.primary_image_url.as_deref(),
            Some("https://img.example/large.jpg")
        );
        assert_eq!(detail.provider_ids["Bangumi"], "400602");

        // 404 maps to AppError::NotFound, bad ID maps to ValidationError
        assert!(matches!(
            provider
                .get_metadata("999999", MediaType::Series, None)
                .await,
            Err(AppError::NotFound(_))
        ));
        assert!(matches!(
            provider
                .get_metadata("../evil", MediaType::Movie, None)
                .await,
            Err(AppError::ValidationError(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn multi_season_sequel_chain_resolves_s2_and_rejects_missing_s3() -> AppResult<()> {
        let server = MockBangumiServer::start(|req| match req.target.as_str() {
            "/v0/subjects/400602" => (
                200,
                serde_json::json!({
                    "name": "葬送のフリーレン",
                    "name_cn": "葬送的芙莉莲",
                    "summary": "第一季简介",
                    "date": "2023-09-29",
                    "images": { "large": "https://img.example/s1.jpg" }
                })
                .to_string(),
            ),
            "/v0/subjects/400602/subjects" => (
                200,
                serde_json::json!([
                    { "id": 500002, "type": 2, "relation": "续集", "name": "劇場版", "platform": "剧场版" },
                    { "id": 500001, "type": 2, "relation": "续集", "name": "葬送のフリーレン 第2期", "platform": "TV" },
                    { "id": 500003, "type": 1, "relation": "书籍", "name": "原作漫画" }
                ])
                .to_string(),
            ),
            "/v0/subjects/500001" => (
                200,
                serde_json::json!({
                    "name": "葬送のフリーレン 第2期",
                    "name_cn": "葬送的芙莉莲 第二季",
                    "summary": "第二季简介",
                    "date": "2026-01-16",
                    "images": { "large": "https://img.example/s2.jpg", "medium": "https://img.example/s2m.jpg" }
                })
                .to_string(),
            ),
            // Cycle back to 400602 must not loop or match Season 3
            "/v0/subjects/500001/subjects" => (
                200,
                serde_json::json!([
                    { "id": 400602, "type": 2, "relation": "续集", "name": "循环测试", "platform": "TV" },
                    { "id": 400602, "type": 2, "relation": "前传", "name": "第一季", "platform": "TV" }
                ])
                .to_string(),
            ),
            _ => (404, r#"{}"#.into()),
        })
        .await;

        let provider = BangumiProvider::with_base_url(None, &server.base_url, 2);

        let s1 = provider
            .get_metadata("400602:1", MediaType::Season, None)
            .await?;
        assert_eq!(s1.title.as_deref(), Some("葬送的芙莉莲"));
        assert_eq!(s1.season_number, Some(1));
        assert_eq!(s1.provider_ids["Bangumi"], "400602");
        assert_eq!(s1.provider_ids["BangumiSeries"], "400602");

        let s0 = provider
            .get_metadata("400602:0", MediaType::Season, None)
            .await?;
        assert_eq!(s0.title.as_deref(), Some("特别篇"));
        assert_eq!(s0.season_number, Some(0));
        assert_eq!(s0.provider_ids["Bangumi"], "400602");
        assert_eq!(s0.provider_ids["BangumiSeries"], "400602");

        let s2 = provider
            .get_metadata("400602:2", MediaType::Season, None)
            .await?;
        assert_eq!(s2.title.as_deref(), Some("葬送的芙莉莲 第二季"));
        assert_eq!(s2.season_number, Some(2));
        assert_eq!(s2.provider_ids["Bangumi"], "500001");
        assert_eq!(s2.provider_ids["BangumiSeries"], "400602");

        // Season 3 must return NotFound rather than inheriting Season 1!
        let s3 = provider
            .get_metadata("400602:3", MediaType::Season, None)
            .await;
        assert!(matches!(s3, Err(AppError::NotFound(_))));

        // Season 2 poster resolves sequel artwork; Season 3 poster returns NotFound
        let s2_imgs = provider.get_images("400602:2", MediaType::Season).await?;
        assert_eq!(s2_imgs.len(), 1);
        assert_eq!(s2_imgs[0].url, "https://img.example/s2.jpg");
        assert_eq!(
            s2_imgs[0].thumbnail_url.as_deref(),
            Some("https://img.example/s2m.jpg")
        );
        assert_eq!(s2_imgs[0].image_type, "Primary");
        assert_eq!(s2_imgs[0].provider_name, "Bangumi");
        assert!(matches!(
            provider.get_images("400602:3", MediaType::Season).await,
            Err(AppError::NotFound(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn episodes_match_sequel_sp_direct_id_and_catalog() -> AppResult<()> {
        let server = MockBangumiServer::start(|req| match req.target.as_str() {
            "/v0/subjects/400602/subjects" => (
                200,
                serde_json::json!([
                    { "id": 500001, "type": 2, "relation": "续集", "name": "S2", "platform": "TV" }
                ])
                .to_string(),
            ),
            "/v0/episodes?subject_id=500001&type=0&limit=100&offset=0" => (
                200,
                serde_json::json!({
                    "total": 1,
                    "data": [
                        {
                            "id": 900203,
                            "type": 0,
                            "name": "北方の旅",
                            "name_cn": "北方之旅",
                            "sort": 31.0,
                            "ep": 3.0,
                            "airdate": "2026-01-30",
                            "duration": "24m",
                            "desc": "第二季第三话简介"
                        }
                    ]
                })
                .to_string(),
            ),
            "/v0/episodes?subject_id=400602&type=0&limit=100&offset=0" => (
                200,
                serde_json::json!({
                    "total": 3,
                    "data": [
                        { "id": 900101, "type": 0, "name": "冒険の終わり", "name_cn": "冒险的终点", "sort": 1.0, "ep": 1.0, "airdate": "2023-09-29", "duration": "00:24:00", "desc": "第一话" },
                        { "id": 900102, "type": 0, "name": "Recap", "name_cn": "总集篇", "sort": 1.5, "ep": 1.5, "airdate": "2023-10-06", "duration": "24m", "desc": "" },
                        { "id": 900103, "type": 0, "name": "Duplicate", "name_cn": "重复", "sort": 1.0, "ep": 1.0, "airdate": "2023-09-29", "duration": "24m", "desc": "" }
                    ]
                })
                .to_string(),
            ),
            "/v0/episodes?subject_id=400602&type=1&limit=100&offset=0" => (
                200,
                serde_json::json!({
                    "total": 1,
                    "data": [
                        {
                            "id": 900001,
                            "type": 1,
                            "name": "まるまる魔法",
                            "name_cn": "圆滚滚魔法",
                            "sort": 1.0,
                            "ep": 1.0,
                            "airdate": "2023-10-11",
                            "duration": "00:24:00",
                            "desc": "迷你剧场 SP1"
                        }
                    ]
                })
                .to_string(),
            ),
            "/v0/episodes/900001" => (
                200,
                serde_json::json!({
                    "id": 900001,
                    "type": 1,
                    "name": "まるまる魔法",
                    "name_cn": "圆滚滚魔法",
                    "sort": 1.0,
                    "ep": 1.0,
                    "airdate": "2023-10-11",
                    "duration": "24:00",
                    "desc": "迷你剧场 SP1"
                })
                .to_string(),
            ),
            _ => (404, r#"{}"#.into()),
        })
        .await;

        let provider = BangumiProvider::with_base_url(None, &server.base_url, 2);

        // Season 2 Episode 3 resolves sequel 500001 and matches ep=3 (even when sort=31)
        let s2e3 = provider
            .get_metadata("400602:2:3", MediaType::Episode, None)
            .await?;
        assert_eq!(s2e3.title.as_deref(), Some("北方之旅"));
        assert_eq!(s2e3.original_title.as_deref(), Some("北方の旅"));
        assert_eq!(s2e3.overview.as_deref(), Some("第二季第三话简介"));
        assert_eq!(s2e3.premiere_date.as_deref(), Some("2026-01-30"));
        assert_eq!(s2e3.year, Some(2026));
        assert_eq!(s2e3.runtime_minutes, Some(24));
        assert_eq!(s2e3.season_number, Some(2));
        assert_eq!(s2e3.episode_number, Some(3));
        assert_eq!(s2e3.provider_ids["Bangumi"], "900203");
        assert_eq!(s2e3.provider_ids["BangumiSeries"], "400602");

        // Season 0 Episode 1 uses type=1 (SP)
        let s0e1 = provider
            .get_metadata("400602:0:1", MediaType::Episode, None)
            .await?;
        assert_eq!(s0e1.title.as_deref(), Some("圆滚滚魔法"));
        assert_eq!(s0e1.runtime_minutes, Some(24));
        assert_eq!(s0e1.season_number, Some(0));
        assert_eq!(s0e1.episode_number, Some(1));
        assert_eq!(s0e1.provider_ids["Bangumi"], "900001");
        assert_eq!(s0e1.provider_ids["BangumiSeries"], "400602");

        // Direct numeric episode ID lookup
        let direct = provider
            .get_metadata("900001", MediaType::Episode, None)
            .await?;
        assert_eq!(direct.title.as_deref(), Some("圆滚滚魔法"));
        assert_eq!(direct.runtime_minutes, Some(24));
        assert_eq!(direct.provider_ids["Bangumi"], "900001");

        // Episode images return empty (Bangumi has no episode stills)
        assert!(
            provider
                .get_images("400602:1:1", MediaType::Episode)
                .await?
                .is_empty()
        );

        // Catalog merges Season 0 (type=1), Season 1 (type=0), and sequel Season 2 (type=0)
        // while skipping fractional/duplicate episodes
        let catalog = provider.get_episode_catalog("400602", None).await?;
        assert_eq!(catalog.len(), 3);
        assert_eq!(catalog[0].season_number, 0);
        assert_eq!(catalog[0].episode_number, 1);
        assert_eq!(catalog[0].name.as_deref(), Some("圆滚滚魔法"));
        assert_eq!(catalog[1].season_number, 1);
        assert_eq!(catalog[1].episode_number, 1);
        assert_eq!(catalog[1].name.as_deref(), Some("冒险的终点"));
        assert_eq!(catalog[2].season_number, 2);
        assert_eq!(catalog[2].episode_number, 3);
        assert_eq!(catalog[2].name.as_deref(), Some("北方之旅"));
        Ok(())
    }

    #[tokio::test]
    async fn episode_catalog_follows_sequel_chain_and_stops_on_cycles() -> AppResult<()> {
        let server = MockBangumiServer::start(|req| match req.target.as_str() {
            "/v0/episodes?subject_id=600001&type=1&limit=100&offset=0" => (
                200,
                serde_json::json!({
                    "total": 1,
                    "data": [
                        { "id": 610001, "type": 1, "name": "SP1", "name_cn": "特别篇1", "sort": 1.0, "ep": 1.0, "airdate": "2023-10-01" }
                    ]
                })
                .to_string(),
            ),
            "/v0/episodes?subject_id=600001&type=0&limit=100&offset=0" => (
                200,
                serde_json::json!({
                    "total": 1,
                    "data": [
                        { "id": 610101, "type": 0, "name": "S1E1", "name_cn": "第一季第一话", "sort": 1.0, "ep": 1.0, "airdate": "2023-10-08" }
                    ]
                })
                .to_string(),
            ),
            "/v0/subjects/600001/subjects" => (
                200,
                serde_json::json!([
                    { "id": 600002, "type": 2, "relation": "续集", "name": "Season 2", "platform": "TV" }
                ])
                .to_string(),
            ),
            "/v0/episodes?subject_id=600002&type=0&limit=100&offset=0" => (
                200,
                serde_json::json!({
                    "total": 1,
                    "data": [
                        { "id": 610201, "type": 0, "name": "S2E1", "name_cn": "第二季第一话", "sort": 13.0, "ep": 1.0, "airdate": "2025-01-05" }
                    ]
                })
                .to_string(),
            ),
            // Cycle back to 600001 must terminate gracefully without infinite loops.
            "/v0/subjects/600002/subjects" => (
                200,
                serde_json::json!([
                    { "id": 600001, "type": 2, "relation": "续集", "name": "Cycle", "platform": "TV" }
                ])
                .to_string(),
            ),
            _ => (404, r#"{}"#.into()),
        })
        .await;

        let provider = BangumiProvider::with_base_url(None, &server.base_url, 2);
        let catalog = provider.get_episode_catalog("600001", None).await?;
        assert_eq!(catalog.len(), 3);
        assert_eq!(
            catalog
                .iter()
                .map(|ep| (ep.season_number, ep.episode_number, ep.name.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                (0, 1, Some("特别篇1")),
                (1, 1, Some("第一季第一话")),
                (2, 1, Some("第二季第一话")),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn auth_scope_isolates_cached_subject_and_episode_responses() -> AppResult<()> {
        let server = MockBangumiServer::start(|req| {
            let is_authed = req
                .headers
                .get("authorization")
                .is_some_and(|val| val == "Bearer secret-pat");
            if !is_authed {
                return (404, r#"{"title":"Not Found"}"#.into());
            }
            match req.target.as_str() {
                "/v0/subjects/777001" => (
                    200,
                    serde_json::json!({
                        "name": "Private Subject",
                        "name_cn": "私密番剧",
                        "summary": "仅认证可见",
                        "date": "2024-04-01"
                    })
                    .to_string(),
                ),
                "/v0/subjects/777001/characters" | "/v0/subjects/777001/persons" => {
                    (200, "[]".into())
                }
                "/v0/episodes?subject_id=777001&type=0&limit=100&offset=0" => (
                    200,
                    serde_json::json!({
                        "total": 1,
                        "data": [
                            {
                                "id": 777101,
                                "type": 0,
                                "name": "Secret Ep 1",
                                "name_cn": "私密第一话",
                                "sort": 1.0,
                                "ep": 1.0,
                                "airdate": "2024-04-01"
                            }
                        ]
                    })
                    .to_string(),
                ),
                _ => (404, r#"{"title":"Not Found"}"#.into()),
            }
        })
        .await;

        let anon = BangumiProvider::with_base_url(None, &server.base_url, 2);
        let authed = BangumiProvider::with_base_url(Some("secret-pat".into()), &server.base_url, 2);

        // Unauthenticated 404 is cached under `meta=anon` and must NOT poison `meta=auth`.
        assert!(matches!(
            anon.get_metadata("777001", MediaType::Series, None).await,
            Err(AppError::NotFound(_))
        ));
        let detail = authed
            .get_metadata("777001", MediaType::Series, None)
            .await?;
        assert_eq!(detail.title.as_deref(), Some("私密番剧"));

        // Conversely, the cached authenticated 200 must NOT leak to anonymous lookups.
        assert!(matches!(
            anon.get_metadata("777001", MediaType::Series, None).await,
            Err(AppError::NotFound(_))
        ));

        // Same isolation holds for `get_episodes_page`.
        assert!(matches!(
            anon.get_metadata("777001:1:1", MediaType::Episode, None)
                .await,
            Err(AppError::NotFound(_))
        ));
        let ep = authed
            .get_metadata("777001:1:1", MediaType::Episode, None)
            .await?;
        assert_eq!(ep.title.as_deref(), Some("私密第一话"));
        assert!(matches!(
            anon.get_metadata("777001:1:1", MediaType::Episode, None)
                .await,
            Err(AppError::NotFound(_))
        ));
        let ep_cached = authed
            .get_metadata("777001:1:1", MediaType::Episode, None)
            .await?;
        assert_eq!(ep_cached.title.as_deref(), Some("私密第一话"));

        // Verify each scope made exactly one upstream request per endpoint and served repeats from cache.
        let requests = server.requests();
        assert_eq!(
            requests
                .iter()
                .filter(|req| req.target == "/v0/subjects/777001")
                .count(),
            2
        );
        assert_eq!(
            requests
                .iter()
                .filter(|req| req.target.starts_with("/v0/episodes"))
                .count(),
            2
        );
        Ok(())
    }
}
