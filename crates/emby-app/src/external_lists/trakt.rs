use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraktEndpointKind {
    ListItems,
    WrappedMovie,
    DirectMovie,
    WrappedShow,
    DirectShow,
}

fn is_valid_trakt_slug(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn normalize_trakt_path_segments(raw_path: &str) -> Result<(String, String), String> {
    let trimmed_path = raw_path.trim().trim_matches('/');
    if trimmed_path.is_empty() {
        return Err("Trakt URL 缺少有效的榜单路径".into());
    }
    let segments: Vec<&str> = trimmed_path.split('/').collect();
    if segments.iter().any(|s| s.is_empty()) {
        return Err("Trakt 榜单路径格式无效".into());
    }

    match segments.as_slice() {
        [users_kw, username, lists_kw, list_slug]
        | [users_kw, username, lists_kw, list_slug, "items" | "ITEMS"]
            if users_kw.eq_ignore_ascii_case("users")
                && lists_kw.eq_ignore_ascii_case("lists")
                && is_valid_trakt_slug(username)
                && is_valid_trakt_slug(list_slug) =>
        {
            let canonical_id = format!("users/{username}/lists/{list_slug}");
            let canonical_url = format!("https://trakt.tv/{canonical_id}");
            Ok((canonical_url, canonical_id))
        }
        [lists_kw, raw_id] | [lists_kw, raw_id, "items" | "ITEMS"]
            if lists_kw.eq_ignore_ascii_case("lists") =>
        {
            let numeric_id = raw_id
                .bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| raw_id.parse::<u64>().ok())
                .flatten()
                .filter(|&id| id > 0)
                .ok_or_else(|| "Trakt 官方片单 ID 必须为正整数".to_string())?;
            let canonical_id = format!("lists/{numeric_id}");
            let canonical_url = format!("https://trakt.tv/{canonical_id}");
            Ok((canonical_url, canonical_id))
        }
        [kind, chart] => {
            let k = kind.to_ascii_lowercase();
            let c = chart.to_ascii_lowercase();
            if matches!(k.as_str(), "movies" | "shows")
                && matches!(c.as_str(), "trending" | "popular" | "anticipated")
            {
                let canonical_id = format!("{k}/{c}");
                let canonical_url = format!("https://trakt.tv/{canonical_id}");
                Ok((canonical_url, canonical_id))
            } else {
                Err(
                    "不支持的 Trakt 榜单路径：仅支持公开片单（users/{用户名}/lists/{片单}、lists/{ID}）或官方榜单（movies|shows/trending|popular|anticipated）"
                        .into(),
                )
            }
        }
        _ => Err(
            "不支持的 Trakt 榜单地址：请使用公开片单链接（trakt.tv/users/{用户名}/lists/{片单}、trakt.tv/lists/{ID}）或官方榜单（movies|shows/trending|popular|anticipated）"
                .into(),
        ),
    }
}

fn normalize_single_trakt_source(raw: &str) -> Result<(String, String), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Trakt 榜单地址或 ID 不能为空".into());
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let numeric_id = trimmed
            .parse::<u64>()
            .ok()
            .filter(|&id| id > 0)
            .ok_or_else(|| "Trakt 榜单 ID 必须为正整数".to_string())?;
        let canonical_id = format!("lists/{numeric_id}");
        let canonical_url = format!("https://trakt.tv/{canonical_id}");
        return Ok((canonical_url, canonical_id));
    }
    if trimmed.contains("://") {
        let url =
            reqwest::Url::parse(trimmed).map_err(|_| "Trakt 榜单地址不是合法的 URL".to_string())?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err("Trakt 榜单 URL 仅支持 http 或 https 协议".into());
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err("Trakt 榜单 URL 不允许包含认证凭据".into());
        }
        let host_ok = url
            .host_str()
            .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
            .is_some_and(|host| {
                matches!(host.as_str(), "trakt.tv" | "www.trakt.tv" | "app.trakt.tv")
            });
        if !host_ok {
            return Err("Trakt 榜单 URL 仅支持 trakt.tv 官方域名".into());
        }
        return normalize_trakt_path_segments(url.path());
    }

    let without_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let stripped_host = without_query
        .strip_prefix("trakt.tv/")
        .or_else(|| without_query.strip_prefix("www.trakt.tv/"))
        .or_else(|| without_query.strip_prefix("app.trakt.tv/"))
        .unwrap_or(without_query);
    normalize_trakt_path_segments(stripped_host)
}

pub fn normalize_trakt_list_source(
    raw_source_url: &str,
    raw_source_list_id: &str,
) -> Result<(String, String), String> {
    let trimmed_url = raw_source_url.trim();
    let trimmed_id = raw_source_list_id.trim();
    if trimmed_url.is_empty() && trimmed_id.is_empty() {
        return Err("Trakt 榜单地址或 ID 不能为空".into());
    }
    if !trimmed_url.is_empty() {
        let parsed_url = normalize_single_trakt_source(trimmed_url)?;
        if !trimmed_id.is_empty() {
            let _ = normalize_single_trakt_source(trimmed_id)?;
        }
        return Ok(parsed_url);
    }
    normalize_single_trakt_source(trimmed_id)
}

pub fn validate_trakt_chart_collection_type(
    canonical_source_id: &str,
    collection_type: &str,
) -> Result<(), String> {
    let col_type = collection_type.trim().to_ascii_lowercase();
    if canonical_source_id.starts_with("shows/") && col_type == "movies" {
        return Err(
            "Trakt 剧集官方榜单（shows/*）不能使用电影（movies）媒体类型，请改为剧集（tvshows）或混合（mixed）"
                .into(),
        );
    }
    if canonical_source_id.starts_with("movies/") && col_type == "tvshows" {
        return Err(
            "Trakt 电影官方榜单（movies/*）不能使用剧集（tvshows）媒体类型，请改为电影（movies）或混合（mixed）"
                .into(),
        );
    }
    Ok(())
}

pub fn build_trakt_page_endpoint_for_source(
    api_base: &str,
    canonical_source_id: &str,
    page: u32,
    limit: usize,
) -> Result<(String, TraktEndpointKind), String> {
    let base = api_base.trim_end_matches('/');
    match canonical_source_id {
        "movies/trending" | "movies/anticipated" => Ok((
            format!("{base}/{canonical_source_id}?extended=full&page={page}&limit={limit}"),
            TraktEndpointKind::WrappedMovie,
        )),
        "movies/popular" => Ok((
            format!("{base}/movies/popular?extended=full&page={page}&limit={limit}"),
            TraktEndpointKind::DirectMovie,
        )),
        "shows/trending" | "shows/anticipated" => Ok((
            format!("{base}/{canonical_source_id}?extended=full&page={page}&limit={limit}"),
            TraktEndpointKind::WrappedShow,
        )),
        "shows/popular" => Ok((
            format!("{base}/shows/popular?extended=full&page={page}&limit={limit}"),
            TraktEndpointKind::DirectShow,
        )),
        path if path.starts_with("users/") || path.starts_with("lists/") => Ok((
            format!("{base}/{path}/items?extended=full&page={page}&limit={limit}"),
            TraktEndpointKind::ListItems,
        )),
        other => Err(format!("不支持的 Trakt 榜单标识: {other}")),
    }
}

#[cfg(test)]
pub(super) fn build_trakt_endpoint_for_source(
    api_base: &str,
    canonical_source_id: &str,
) -> Result<(String, TraktEndpointKind), String> {
    build_trakt_page_endpoint_for_source(api_base, canonical_source_id, 1, TRAKT_PAGE_LIMIT)
}

pub(super) struct TraktRuntimeCredentials {
    pub(super) client_id: String,
    pub(super) api_base: String,
}

fn non_empty_trimmed_string(value: Option<String>) -> Option<String> {
    value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

pub(super) async fn resolve_trakt_credentials(
    state: &AppState,
) -> AppResult<TraktRuntimeCredentials> {
    let db_client_id = match non_empty_trimmed_string(
        emby_db::repo::settings::get(&state.db, "trakt_client_id").await?,
    ) {
        Some(id) => Some(id),
        None => non_empty_trimmed_string(
            emby_db::repo::settings::get(&state.db, "scrobble_trakt_client_id").await?,
        ),
    };
    let env_client_id = non_empty_trimmed_string(std::env::var("LINLANG_TRAKT_CLIENT_ID").ok())
        .or_else(|| non_empty_trimmed_string(std::env::var("TRAKT_CLIENT_ID").ok()));
    let builtin_client_id = crate::scrobble::ScrobbleProvider::Trakt
        .builtin_client_id()
        .map(str::to_owned);

    let client_id = db_client_id
        .or(env_client_id)
        .or(builtin_client_id)
        .ok_or_else(|| AppError::ValidationError(MISSING_TRAKT_CLIENT_ID_ERROR.into()))?;

    let api_base = match non_empty_trimmed_string(std::env::var("LINLANG_TRAKT_API_BASE").ok()) {
        Some(base) => base,
        None => non_empty_trimmed_string(
            emby_db::repo::settings::get(&state.db, "trakt_api_base").await?,
        )
        .unwrap_or_else(|| {
            crate::scrobble::ScrobbleProvider::Trakt
                .default_api_base_url()
                .to_owned()
        }),
    }
    .trim_end_matches('/')
    .to_owned();

    Ok(TraktRuntimeCredentials {
        client_id,
        api_base,
    })
}

fn is_loopback_base_url(api_base: &str) -> bool {
    reqwest::Url::parse(api_base)
        .ok()
        .and_then(|url| {
            url.host_str()
                .map(|h| h.trim_matches(['[', ']']).to_ascii_lowercase())
        })
        .is_some_and(|host| matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1"))
}

async fn trakt_http_client(
    default_client: &reqwest::Client,
    api_base: &str,
    has_proxy: bool,
) -> AppResult<reqwest::Client> {
    if is_loopback_base_url(api_base) {
        return reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("Linlang/1.0")
            .build()
            .map_err(|err| AppError::InternalError(format!("Failed to build HTTP client: {err}")));
    }
    let parsed_base = reqwest::Url::parse(api_base)
        .map_err(|_| AppError::ValidationError("Trakt API 地址格式无效".into()))?;
    validate_outbound_url(&parsed_base, has_proxy).await?;
    Ok(default_client.clone())
}

async fn send_trakt_list_get(
    client: &reqwest::Client,
    url: &str,
    client_id: &str,
) -> AppResult<reqwest::Response> {
    client
        .get(url)
        .header("trakt-api-version", "2")
        .header("trakt-api-key", client_id)
        .header("User-Agent", "Linlang/1.0")
        .header("Content-Type", "application/json")
        .send()
        .await
        .map_err(|err| {
            let is_timeout = err.is_timeout();
            let msg = redact_error_secrets(&err.without_url().to_string(), &[client_id]);
            if is_timeout {
                AppError::GatewayTimeout(format!("Trakt 榜单请求超时: {msg}"))
            } else {
                AppError::BadGateway(format!("Trakt 榜单请求失败: {msg}"))
            }
        })
}

fn parse_trakt_pagination_page_count(headers: &reqwest::header::HeaderMap) -> Option<u32> {
    headers
        .get("x-pagination-page-count")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u32>().ok())
}

fn parse_trakt_year(obj: &Map<String, Value>) -> Option<i32> {
    parse_year_value(obj.get("year"))
        .or_else(|| parse_year_value(obj.get("released")))
        .or_else(|| parse_year_value(obj.get("first_aired")))
}

fn parse_trakt_rating(obj: &Map<String, Value>) -> Option<f32> {
    value_as_f64(obj.get("rating"))
        .filter(|val| (0.0..=10.0).contains(val))
        .map(|val| val as f32)
}

fn extract_trakt_media_object(
    elem: &Value,
    kind: TraktEndpointKind,
) -> Option<(&'static str, &Map<String, Value>)> {
    let obj = elem.as_object()?;
    match kind {
        TraktEndpointKind::ListItems => {
            let item_type = obj
                .get("type")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase());
            match item_type.as_deref() {
                Some("person") => None,
                Some("movie") => Some(("Movie", obj.get("movie")?.as_object()?)),
                Some("show" | "season" | "episode") => {
                    Some(("Series", obj.get("show")?.as_object()?))
                }
                Some(_) => None,
                None => {
                    if let Some(movie_obj) = obj.get("movie").and_then(Value::as_object) {
                        Some(("Movie", movie_obj))
                    } else {
                        obj.get("show")
                            .and_then(Value::as_object)
                            .map(|show_obj| ("Series", show_obj))
                    }
                }
            }
        }
        TraktEndpointKind::WrappedMovie => obj
            .get("movie")
            .and_then(Value::as_object)
            .or(Some(obj))
            .map(|m| ("Movie", m)),
        TraktEndpointKind::DirectMovie => Some(("Movie", obj)),
        TraktEndpointKind::WrappedShow => obj
            .get("show")
            .and_then(Value::as_object)
            .or(Some(obj))
            .map(|s| ("Series", s)),
        TraktEndpointKind::DirectShow => Some(("Series", obj)),
    }
}

fn parse_trakt_media_object(
    media_type: &'static str,
    media_obj: &Map<String, Value>,
    collection_type: &str,
) -> Option<UpsertExternalListItem> {
    if !matches_collection_type(media_type, collection_type) {
        return None;
    }
    let title =
        non_empty_str(media_obj.get("title")).or_else(|| non_empty_str(media_obj.get("name")))?;
    let original_title = non_empty_str(media_obj.get("original_title"))
        .or_else(|| non_empty_str(media_obj.get("original_name")));
    let ids_obj = media_obj.get("ids").and_then(Value::as_object);
    let tmdb_id = parse_positive_numeric_id(ids_obj.and_then(|ids| ids.get("tmdb")));
    let imdb_id = parse_imdb_id(ids_obj.and_then(|ids| ids.get("imdb")));

    Some(UpsertExternalListItem {
        position: 0,
        media_type: media_type.to_owned(),
        title,
        original_title,
        production_year: parse_trakt_year(media_obj),
        overview: non_empty_str(media_obj.get("overview")),
        community_rating: parse_trakt_rating(media_obj),
        tmdb_id,
        imdb_id,
        poster_url: None,
        backdrop_url: None,
        genres: parse_genres_from_object(media_obj),
    })
}

pub fn parse_trakt_list_page(
    body: &str,
    kind: TraktEndpointKind,
    collection_type: &str,
) -> Result<(Vec<UpsertExternalListItem>, usize), String> {
    let root: Value =
        serde_json::from_str(body).map_err(|err| format!("Trakt 榜单 JSON 解析失败: {err}"))?;
    let Some(arr) = root.as_array() else {
        if let Some(err_msg) = root.get("error").and_then(Value::as_str) {
            return Err(format!("Trakt 返回错误: {err_msg}"));
        }
        return Err("Trakt 榜单 JSON 顶层结构不是数组".into());
    };
    let raw_count = arr.len();
    let parsed: Vec<UpsertExternalListItem> = arr
        .iter()
        .filter_map(|elem| {
            let (media_type, media_obj) = extract_trakt_media_object(elem, kind)?;
            parse_trakt_media_object(media_type, media_obj, collection_type)
        })
        .collect();
    Ok((parsed, raw_count))
}

#[cfg(test)]
pub(super) fn parse_trakt_list_json(
    body: &str,
    kind: TraktEndpointKind,
    collection_type: &str,
    max_items: Option<i32>,
) -> Result<Vec<UpsertExternalListItem>, String> {
    let (parsed, _) = parse_trakt_list_page(body, kind, collection_type)?;
    Ok(deduplicate_and_cap_items(parsed, max_items))
}

pub(super) async fn fetch_trakt_list_items(
    creds: &TraktRuntimeCredentials,
    default_client: &reqwest::Client,
    list: &ExternalListRow,
    has_proxy: bool,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> Result<Vec<UpsertExternalListItem>, SyncStepError> {
    let (_, canonical_id) = normalize_trakt_list_source(&list.source_url, &list.source_list_id)
        .map_err(AppError::ValidationError)
        .map_err(SyncStepError::Failed)?;
    validate_trakt_chart_collection_type(&canonical_id, &list.collection_type)
        .map_err(AppError::ValidationError)
        .map_err(SyncStepError::Failed)?;
    let trakt_client = trakt_http_client(default_client, &creds.api_base, has_proxy)
        .await
        .map_err(SyncStepError::Failed)?;

    let mut collector = DedupItemCollector::new(list.max_items);
    for page in 1..=MAX_TRAKT_PAGES {
        if is_cancelled(cancel_rx) {
            return Err(SyncStepError::Cancelled);
        }
        let (endpoint, kind) = build_trakt_page_endpoint_for_source(
            &creds.api_base,
            &canonical_id,
            page,
            TRAKT_PAGE_LIMIT,
        )
        .map_err(AppError::ValidationError)
        .map_err(SyncStepError::Failed)?;
        let response = send_trakt_list_get(&trakt_client, &endpoint, &creds.client_id)
            .await
            .map_err(SyncStepError::Failed)?;
        let status = response.status();
        if !status.is_success() {
            let err = match status {
                reqwest::StatusCode::NOT_FOUND => {
                    AppError::BadGateway("Trakt 榜单不存在或未公开（HTTP 404）".into())
                }
                reqwest::StatusCode::TOO_MANY_REQUESTS => {
                    AppError::BadGateway("Trakt API 触发限流（HTTP 429），请稍后重试".into())
                }
                _ => AppError::BadGateway(format!(
                    "Trakt 榜单返回异常状态码（HTTP {}）",
                    status.as_u16()
                )),
            };
            return Err(SyncStepError::Failed(err));
        }
        let total_pages = parse_trakt_pagination_page_count(response.headers());
        let body = read_response_text_limited(response, "Trakt 榜单")
            .await
            .map_err(SyncStepError::Failed)?;
        let (page_items, raw_count) = parse_trakt_list_page(&body, kind, &list.collection_type)
            .map_err(AppError::BadGateway)
            .map_err(SyncStepError::Failed)?;
        collector.push_all(page_items);
        if collector.is_full()
            || raw_count < TRAKT_PAGE_LIMIT
            || total_pages.is_some_and(|count| page >= count)
        {
            break;
        }
    }

    Ok(collector.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalize_trakt_list_source_supports_urls_slugs_charts_and_rejects_invalid() {
        // User custom public lists (full URL with query params & shorthand)
        assert_eq!(
            normalize_trakt_list_source(
                "https://trakt.tv/users/justin/lists/imdb-top-rated-movies?sort=rank,asc",
                ""
            )
            .unwrap(),
            (
                "https://trakt.tv/users/justin/lists/imdb-top-rated-movies".into(),
                "users/justin/lists/imdb-top-rated-movies".into(),
            )
        );
        assert_eq!(
            normalize_trakt_list_source("", "users/alice_1/lists/best-sci-fi").unwrap(),
            (
                "https://trakt.tv/users/alice_1/lists/best-sci-fi".into(),
                "users/alice_1/lists/best-sci-fi".into(),
            )
        );

        // Official / global numeric list IDs
        assert_eq!(
            normalize_trakt_list_source("https://trakt.tv/lists/12345?sort=added,desc", "")
                .unwrap(),
            ("https://trakt.tv/lists/12345".into(), "lists/12345".into())
        );
        assert_eq!(
            normalize_trakt_list_source("", "98765").unwrap(),
            ("https://trakt.tv/lists/98765".into(), "lists/98765".into())
        );

        // Built-in Trakt charts
        for chart in [
            "movies/trending",
            "movies/popular",
            "movies/anticipated",
            "shows/trending",
            "shows/popular",
            "shows/anticipated",
        ] {
            let expected_url = format!("https://trakt.tv/{chart}");
            assert_eq!(
                normalize_trakt_list_source(&expected_url, "").unwrap(),
                (expected_url.clone(), chart.to_owned())
            );
            assert_eq!(
                normalize_trakt_list_source("", chart).unwrap(),
                (expected_url, chart.to_owned())
            );
        }

        // Endpoint mapping (paginated limit=100 per page across page=1..=5)
        assert_eq!(
            build_trakt_endpoint_for_source(
                "https://api.trakt.tv/",
                "users/justin/lists/top-movies"
            )
            .unwrap(),
            (
                "https://api.trakt.tv/users/justin/lists/top-movies/items?extended=full&page=1&limit=100"
                    .into(),
                TraktEndpointKind::ListItems,
            )
        );
        assert_eq!(
            build_trakt_page_endpoint_for_source("https://api.trakt.tv", "lists/42", 3, 100)
                .unwrap(),
            (
                "https://api.trakt.tv/lists/42/items?extended=full&page=3&limit=100".into(),
                TraktEndpointKind::ListItems,
            )
        );
        assert_eq!(
            build_trakt_endpoint_for_source("https://api.trakt.tv", "movies/trending").unwrap(),
            (
                "https://api.trakt.tv/movies/trending?extended=full&page=1&limit=100".into(),
                TraktEndpointKind::WrappedMovie,
            )
        );
        assert_eq!(
            build_trakt_endpoint_for_source("https://api.trakt.tv", "movies/popular").unwrap(),
            (
                "https://api.trakt.tv/movies/popular?extended=full&page=1&limit=100".into(),
                TraktEndpointKind::DirectMovie,
            )
        );

        // Chart vs CollectionType conflict checks
        assert!(validate_trakt_chart_collection_type("shows/trending", "movies").is_err());
        assert!(validate_trakt_chart_collection_type("movies/popular", "tvshows").is_err());
        assert!(validate_trakt_chart_collection_type("shows/trending", "tvshows").is_ok());
        assert!(validate_trakt_chart_collection_type("shows/trending", "mixed").is_ok());
        assert!(validate_trakt_chart_collection_type("movies/popular", "movies").is_ok());
        assert!(validate_trakt_chart_collection_type("movies/popular", "mixed").is_ok());
        assert!(validate_trakt_chart_collection_type("users/alice/lists/fav", "movies").is_ok());

        // Invalid / unsupported inputs
        assert!(normalize_trakt_list_source("", "").is_err());
        assert!(normalize_trakt_list_source("", "0").is_err());
        assert!(
            normalize_trakt_list_source("https://evil.example.com/movies/trending", "").is_err()
        );
        assert!(normalize_trakt_list_source("ftp://trakt.tv/movies/trending", "").is_err());
        assert!(normalize_trakt_list_source("https://user:pass@trakt.tv/lists/1", "").is_err());
        assert!(normalize_trakt_list_source("https://trakt.tv/users/alice/watchlist", "").is_err());
        assert!(normalize_trakt_list_source("https://trakt.tv/movies/boxoffice", "").is_err());
        assert!(normalize_trakt_list_source("https://trakt.tv/lists/not-a-number", "").is_err());
    }

    #[test]
    fn parse_trakt_list_json_handles_custom_items_trending_wrappers_and_popular_direct() {
        // 1. Custom list `/items` with movie, show, episode/season (deduped to show), and person (skipped)
        let custom_items_json = json!([
            {
                "rank": 1,
                "type": "movie",
                "movie": {
                    "title": "Dune: Part Two",
                    "year": 2024,
                    "overview": "Paul Atreides unites with the Fremen.",
                    "rating": 8.6,
                    "genres": ["science-fiction", "adventure"],
                    "ids": { "trakt": 1, "imdb": "TT15239678", "tmdb": 693134 }
                }
            },
            {
                "rank": 2,
                "type": "person",
                "person": {
                    "name": "Denis Villeneuve",
                    "ids": { "tmdb": 137427 }
                }
            },
            {
                "rank": 3,
                "type": "episode",
                "show": {
                    "title": "Severance",
                    "year": 2022,
                    "overview": "Mark leads a team of office workers.",
                    "rating": 8.7,
                    "genres": ["drama", "mystery"],
                    "ids": { "imdb": "tt11280740", "tmdb": "95396" }
                },
                "episode": { "season": 1, "number": 1 }
            },
            {
                "rank": 4,
                "type": "season",
                "show": {
                    "title": "Severance",
                    "year": 2022,
                    "ids": { "imdb": "tt11280740", "tmdb": 95396 }
                },
                "season": { "number": 2 }
            }
        ])
        .to_string();

        let parsed_custom = parse_trakt_list_json(
            &custom_items_json,
            TraktEndpointKind::ListItems,
            "mixed",
            None,
        )
        .unwrap();
        assert_eq!(parsed_custom.len(), 2);
        assert_eq!(parsed_custom[0].position, 1);
        assert_eq!(parsed_custom[0].media_type, "Movie");
        assert_eq!(parsed_custom[0].title, "Dune: Part Two");
        assert_eq!(parsed_custom[0].production_year, Some(2024));
        assert_eq!(parsed_custom[0].tmdb_id.as_deref(), Some("693134"));
        assert_eq!(parsed_custom[0].imdb_id.as_deref(), Some("tt15239678"));
        assert_eq!(parsed_custom[0].community_rating, Some(8.6));
        assert_eq!(
            parsed_custom[0].genres,
            json!(["science-fiction", "adventure"])
        );

        assert_eq!(parsed_custom[1].position, 2);
        assert_eq!(parsed_custom[1].media_type, "Series");
        assert_eq!(parsed_custom[1].title, "Severance");
        assert_eq!(parsed_custom[1].tmdb_id.as_deref(), Some("95396"));

        // 2. Trending wrapper (`{"watchers": ..., "movie": {...}}`)
        let trending_json = json!([
            {
                "watchers": 120,
                "movie": {
                    "title": "Oppenheimer",
                    "year": 2023,
                    "rating": 8.4,
                    "overview": "The story of J. Robert Oppenheimer.",
                    "genres": ["drama", "history"],
                    "ids": { "tmdb": 872585, "imdb": "tt15398776" }
                }
            }
        ])
        .to_string();
        let parsed_trending = parse_trakt_list_json(
            &trending_json,
            TraktEndpointKind::WrappedMovie,
            "movies",
            None,
        )
        .unwrap();
        assert_eq!(parsed_trending.len(), 1);
        assert_eq!(parsed_trending[0].title, "Oppenheimer");
        assert_eq!(parsed_trending[0].tmdb_id.as_deref(), Some("872585"));

        // 3. Popular direct items (`[{"title": ..., "year": ..., "ids": {...}}]`)
        let popular_shows_json = json!([
            {
                "title": "Breaking Bad",
                "year": 2008,
                "rating": 9.3,
                "overview": "A chemistry teacher diagnosed with inoperable lung cancer.",
                "genres": ["drama", "crime"],
                "ids": { "tmdb": 1396, "imdb": "tt0903747" }
            }
        ])
        .to_string();
        let parsed_popular = parse_trakt_list_json(
            &popular_shows_json,
            TraktEndpointKind::DirectShow,
            "tvshows",
            None,
        )
        .unwrap();
        assert_eq!(parsed_popular.len(), 1);
        assert_eq!(parsed_popular[0].media_type, "Series");
        assert_eq!(parsed_popular[0].title, "Breaking Bad");
        assert_eq!(parsed_popular[0].production_year, Some(2008));
        assert_eq!(parsed_popular[0].tmdb_id.as_deref(), Some("1396"));
        assert_eq!(parsed_popular[0].imdb_id.as_deref(), Some("tt0903747"));
    }
}
