use super::*;

fn is_valid_mdblist_slug_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub fn normalize_mdblist_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("MDBList 榜单地址不能为空".into());
    }

    let candidate = if !trimmed.contains("://") {
        let cleaned = trimmed.trim_matches('/');
        let parts: Vec<&str> = cleaned.split('/').collect();
        match parts.as_slice() {
            [user, slug] | [user, slug, "json"]
                if is_valid_mdblist_slug_segment(user) && is_valid_mdblist_slug_segment(slug) =>
            {
                format!("https://mdblist.com/lists/{user}/{slug}/json")
            }
            _ => {
                return Err("请输入有效的 MDBList URL（http/https）或 user/slug 快捷格式".into());
            }
        }
    } else {
        trimmed.to_owned()
    };

    let mut url = reqwest::Url::parse(&candidate)
        .map_err(|_| "MDBList 榜单地址不是合法的 URL".to_string())?;
    let _ = validate_outbound_url_syntax(&url)?;
    let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
        return Err("MDBList 榜单地址缺少主机名".into());
    };
    if host == "mdblist.com" || host == "www.mdblist.com" {
        let path = url.path().trim_end_matches('/');
        if path.is_empty() {
            return Err("MDBList URL 缺少榜单路径".into());
        }
        let normalized_path = if path.ends_with("/json") {
            path.to_owned()
        } else {
            format!("{path}/json")
        };
        url.set_path(&normalized_path);
    }
    Ok(url.into())
}

pub(super) fn extract_positive_numeric_prefix(segment: &str) -> Option<String> {
    let head = segment.split('-').next()?;
    if head.is_empty() || !head.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    head.parse::<u64>()
        .ok()
        .filter(|&id| id > 0)
        .map(|id| id.to_string())
}

fn parse_mdblist_entry(entry: &Value, collection_type: &str) -> Option<UpsertExternalListItem> {
    let obj = entry.as_object()?;
    let raw_type = obj
        .get("mediatype")
        .or_else(|| obj.get("media_type"))
        .or_else(|| obj.get("type"))
        .and_then(Value::as_str);
    let media_type = match raw_type {
        Some(raw) => normalize_media_type(raw)?,
        None => match collection_type.trim().to_ascii_lowercase().as_str() {
            "movies" => "Movie",
            "tvshows" => "Series",
            _ => return None,
        },
    };
    if !matches_collection_type(media_type, collection_type) {
        return None;
    }

    let title = non_empty_str(obj.get("title")).or_else(|| non_empty_str(obj.get("name")))?;
    let original_title = non_empty_str(obj.get("original_title"))
        .or_else(|| non_empty_str(obj.get("original_name")));
    let tmdb_id = parse_positive_numeric_id(obj.get("tmdb_id"))
        .or_else(|| parse_positive_numeric_id(obj.get("id")));
    let imdb_id = parse_imdb_id(obj.get("imdb_id")).or_else(|| parse_imdb_id(obj.get("imdb")));
    let poster_url = normalize_image_url(
        obj.get("poster_url")
            .or_else(|| obj.get("poster"))
            .or_else(|| obj.get("poster_path")),
        TMDB_POSTER_BASE,
    );
    let backdrop_url = normalize_image_url(
        obj.get("backdrop_url")
            .or_else(|| obj.get("backdrop"))
            .or_else(|| obj.get("backdrop_path")),
        TMDB_BACKDROP_BASE,
    );
    let overview =
        non_empty_str(obj.get("overview")).or_else(|| non_empty_str(obj.get("description")));

    Some(UpsertExternalListItem {
        position: 0,
        media_type: media_type.to_owned(),
        title,
        original_title,
        production_year: parse_year_from_object(obj),
        overview,
        community_rating: parse_mdblist_rating(obj),
        tmdb_id,
        imdb_id,
        poster_url,
        backdrop_url,
        genres: parse_genres_from_object(obj),
    })
}

pub fn parse_mdblist_json(
    body: &str,
    collection_type: &str,
    max_items: Option<i32>,
) -> Result<Vec<UpsertExternalListItem>, String> {
    let root: Value =
        serde_json::from_str(body).map_err(|err| format!("MDBList JSON 解析失败: {err}"))?;
    let raw_items: &[Value] = match &root {
        Value::Array(arr) => arr.as_slice(),
        Value::Object(map) => {
            if let Some(arr) = map.get("items").and_then(Value::as_array) {
                arr.as_slice()
            } else if let Some(arr) = map.get("results").and_then(Value::as_array) {
                arr.as_slice()
            } else if let Some(err) = map.get("error").and_then(Value::as_str) {
                return Err(format!("MDBList 返回错误: {err}"));
            } else {
                return Err("MDBList JSON 缺少榜单条目数组".into());
            }
        }
        _ => return Err("MDBList JSON 顶层结构不是数组或对象".into()),
    };

    let parsed: Vec<UpsertExternalListItem> = raw_items
        .iter()
        .filter_map(|entry| parse_mdblist_entry(entry, collection_type))
        .collect();
    Ok(deduplicate_and_cap_items(parsed, max_items))
}

pub(super) async fn fetch_mdblist_items(
    client: &reqwest::Client,
    list: &ExternalListRow,
    has_proxy: bool,
) -> AppResult<Vec<UpsertExternalListItem>> {
    let url = normalize_mdblist_url(&list.source_url).map_err(AppError::ValidationError)?;
    let response = send_ssrf_safe_get(client, &url, &[], has_proxy, None, None, "MDBList").await?;
    let status = response.status();
    if !status.is_success() {
        return Err(AppError::BadGateway(format!(
            "MDBList 返回异常状态码（HTTP {}）",
            status.as_u16()
        )));
    }
    let body = read_response_text_limited(response, "MDBList").await?;
    parse_mdblist_json(&body, &list.collection_type, list.max_items).map_err(AppError::BadGateway)
}
