use super::*;

pub fn normalize_tmdb_list_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("TMDB 榜单 ID 不能为空".into());
    }

    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return trimmed
            .parse::<u64>()
            .ok()
            .filter(|&id| id > 0)
            .map(|id| id.to_string())
            .ok_or_else(|| "TMDB 榜单 ID 必须为正整数".into());
    }

    if let Ok(url) = reqwest::Url::parse(trimmed) {
        if !matches!(url.scheme(), "http" | "https") {
            return Err("TMDB 榜单 URL 仅支持 http 或 https 协议".into());
        }
        let host_ok = url
            .host_str()
            .map(str::to_ascii_lowercase)
            .is_some_and(|host| host == "themoviedb.org" || host == "www.themoviedb.org");
        if !host_ok {
            return Err("TMDB 榜单 URL 仅支持 themoviedb.org 官方域名".into());
        }
        if let Some(mut segments) = url.path_segments() {
            while let Some(seg) = segments.next() {
                if seg.eq_ignore_ascii_case("list") {
                    return segments
                        .next()
                        .and_then(extract_positive_numeric_prefix)
                        .ok_or_else(|| "无法从 TMDB 榜单 URL 中提取数字榜单 ID".into());
                }
            }
        }
        return Err("TMDB URL 中未找到 /list/{id} 路径".into());
    }

    let stripped = trimmed.trim_start_matches('/');
    if let Some(rest) = stripped
        .strip_prefix("list/")
        .or_else(|| stripped.strip_prefix("LIST/"))
    {
        let first_seg = rest.split('/').next().unwrap_or("");
        if let Some(id) = extract_positive_numeric_prefix(first_seg) {
            return Ok(id);
        }
    }

    Err("请输入有效的 TMDB 数字榜单 ID 或 themoviedb.org/list/{id} 链接".into())
}

fn parse_tmdb_list_entry(entry: &Value, collection_type: &str) -> Option<UpsertExternalListItem> {
    let obj = entry.as_object()?;
    let media_type = match obj.get("media_type").and_then(Value::as_str) {
        Some(raw) => normalize_media_type(raw)?,
        None => {
            if obj.contains_key("first_air_date")
                || (obj.contains_key("name") && !obj.contains_key("title"))
            {
                "Series"
            } else if obj.contains_key("title") {
                "Movie"
            } else {
                return None;
            }
        }
    };
    if !matches_collection_type(media_type, collection_type) {
        return None;
    }

    let title = non_empty_str(obj.get("title")).or_else(|| non_empty_str(obj.get("name")))?;
    let original_title = non_empty_str(obj.get("original_title"))
        .or_else(|| non_empty_str(obj.get("original_name")));
    let tmdb_id = parse_positive_numeric_id(obj.get("id"));
    let imdb_id = parse_imdb_id(obj.get("imdb_id"));
    let community_rating = value_as_f64(obj.get("vote_average"))
        .filter(|v| (0.0..=10.0).contains(v))
        .map(|v| v as f32);
    let poster_url = normalize_image_url(obj.get("poster_path"), TMDB_POSTER_BASE);
    let backdrop_url = normalize_image_url(obj.get("backdrop_path"), TMDB_BACKDROP_BASE);

    Some(UpsertExternalListItem {
        position: 0,
        media_type: media_type.to_owned(),
        title,
        original_title,
        production_year: parse_year_from_object(obj),
        overview: non_empty_str(obj.get("overview")),
        community_rating,
        tmdb_id,
        imdb_id,
        poster_url,
        backdrop_url,
        genres: parse_genres_from_object(obj),
    })
}

pub fn parse_tmdb_list_page(
    body: &str,
    collection_type: &str,
) -> Result<(Vec<UpsertExternalListItem>, i32), String> {
    let root: Value =
        serde_json::from_str(body).map_err(|err| format!("TMDB 榜单 JSON 解析失败: {err}"))?;
    let Some(obj) = root.as_object() else {
        return Err("TMDB 榜单响应不是有效的 JSON 对象".into());
    };
    let Some(raw_items) = obj
        .get("items")
        .or_else(|| obj.get("results"))
        .and_then(Value::as_array)
    else {
        if let Some(msg) = obj.get("status_message").and_then(Value::as_str) {
            return Err(format!("TMDB 返回错误: {msg}"));
        }
        return Err("TMDB 榜单响应缺少 items 数组".into());
    };

    let total_pages = if let Some(pages) = obj
        .get("total_pages")
        .and_then(Value::as_i64)
        .filter(|&p| p >= 1)
    {
        i32::try_from(pages).unwrap_or(i32::MAX)
    } else if let Some(item_count) = obj
        .get("item_count")
        .and_then(Value::as_i64)
        .filter(|&c| c > 0)
    {
        if (raw_items.len() as i64) >= item_count || raw_items.is_empty() {
            1
        } else {
            i32::try_from((item_count + 19) / 20).unwrap_or(1).max(1)
        }
    } else {
        1
    };

    let mut items = Vec::with_capacity(raw_items.len());
    for entry in raw_items {
        if let Some(mut parsed) = parse_tmdb_list_entry(entry, collection_type) {
            parsed.position = (items.len() + 1) as i32;
            items.push(parsed);
        }
    }

    Ok((items, total_pages))
}

pub(super) fn resolve_tmdb_api_base(test_override: Option<&str>) -> String {
    test_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_owned())
        .unwrap_or_else(|| DEFAULT_TMDB_API_BASE.to_owned())
}

pub(super) fn build_tmdb_endpoint(base: &str, path_after_v3: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    if trimmed.ends_with("/3") {
        format!("{trimmed}/{path_after_v3}")
    } else {
        format!("{trimmed}/3/{path_after_v3}")
    }
}

pub(super) fn apply_tmdb_auth(
    req: reqwest::RequestBuilder,
    api_key: Option<&str>,
) -> reqwest::RequestBuilder {
    let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) else {
        return req;
    };
    if key.starts_with("eyJ") {
        req.bearer_auth(key)
    } else {
        req.query(&[("api_key", key)])
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn fetch_tmdb_list_items(
    state: &AppState,
    client: &reqwest::Client,
    list: &ExternalListRow,
    tmdb_api_key: Option<&str>,
    tmdb_api_base_override: Option<&str>,
    has_proxy: bool,
    language: &str,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> Result<Vec<UpsertExternalListItem>, SyncStepError> {
    let raw_id = if !list.source_list_id.trim().is_empty() {
        list.source_list_id.as_str()
    } else {
        list.source_url.as_str()
    };
    let list_id = normalize_tmdb_list_id(raw_id)
        .map_err(AppError::ValidationError)
        .map_err(SyncStepError::Failed)?;
    let Some(api_key) = tmdb_api_key else {
        return Err(SyncStepError::Failed(AppError::ValidationError(
            "同步 TMDB 榜单需要先在系统设置中配置 TMDB API Key".into(),
        )));
    };

    let pinned_base = resolve_pinned_tmdb_base_url(tmdb_api_base_override, has_proxy)
        .await
        .map_err(SyncStepError::Failed)?;
    let api_base = resolve_tmdb_api_base(tmdb_api_base_override);
    let endpoint = build_tmdb_endpoint(&api_base, &format!("list/{list_id}"));
    let cap = resolve_max_items(list.max_items);
    let mut collected = Vec::new();
    let mut page = 1_i32;
    let mut max_page = 1_i32;

    while page <= max_page && page <= MAX_TMDB_LIST_PAGES && collected.len() < cap {
        if is_cancelled(cancel_rx) {
            return Err(SyncStepError::Cancelled);
        }
        let _permit = if tmdb_api_base_override.is_none() {
            state.tmdb_rate_limiter.acquire(None).await
        } else {
            None
        };
        let page_str = page.to_string();
        let response = send_ssrf_safe_get(
            client,
            &endpoint,
            &[("language", language), ("page", page_str.as_str())],
            has_proxy,
            Some(api_key),
            Some(&pinned_base),
            "TMDB 榜单",
        )
        .await
        .map_err(SyncStepError::Failed)?;
        let status = response.status();
        if !status.is_success() {
            return Err(SyncStepError::Failed(AppError::BadGateway(format!(
                "TMDB 榜单返回异常状态码（HTTP {}）",
                status.as_u16()
            ))));
        }
        let body = read_response_text_limited(response, "TMDB 榜单")
            .await
            .map_err(SyncStepError::Failed)?;
        let (page_items, total_pages) = parse_tmdb_list_page(&body, &list.collection_type)
            .map_err(AppError::BadGateway)
            .map_err(SyncStepError::Failed)?;
        if page == 1 {
            max_page = total_pages.clamp(1, MAX_TMDB_LIST_PAGES);
        }
        if page_items.is_empty() && page > 1 {
            break;
        }
        collected.extend(page_items);
        page += 1;
    }

    Ok(deduplicate_and_cap_items(collected, list.max_items))
}

fn has_non_empty_text(value: Option<&str>) -> bool {
    value.map(str::trim).is_some_and(|s| !s.is_empty())
}

fn has_non_empty_genres(value: &Value) -> bool {
    value.as_array().is_some_and(|arr| !arr.is_empty())
}

pub(super) fn merge_existing_enriched_metadata(
    items: &mut [UpsertExternalListItem],
    existing: &[ExternalListItemRow],
) {
    let mut by_tmdb: HashMap<(&str, &str), &ExternalListItemRow> =
        HashMap::with_capacity(existing.len());
    let mut by_imdb: HashMap<(&str, String), &ExternalListItemRow> =
        HashMap::with_capacity(existing.len());

    for row in existing {
        if let Some(tmdb) = row
            .tmdb_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            by_tmdb
                .entry((row.media_type.as_str(), tmdb))
                .or_insert(row);
        }
        if let Some(imdb) = row
            .imdb_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            by_imdb
                .entry((row.media_type.as_str(), imdb.to_ascii_lowercase()))
                .or_insert(row);
        }
    }

    for item in items {
        let matched = item
            .tmdb_id
            .as_deref()
            .and_then(|tmdb| by_tmdb.get(&(item.media_type.as_str(), tmdb)).copied())
            .or_else(|| {
                item.imdb_id.as_deref().and_then(|imdb| {
                    by_imdb
                        .get(&(item.media_type.as_str(), imdb.to_ascii_lowercase()))
                        .copied()
                })
            });
        let Some(prev) = matched else {
            continue;
        };

        let incoming_lacks_enrichment = !has_non_empty_text(item.poster_url.as_deref())
            && !has_non_empty_text(item.overview.as_deref());
        let prev_is_enriched = has_non_empty_text(prev.poster_url.as_deref())
            && has_non_empty_text(prev.overview.as_deref());

        if incoming_lacks_enrichment && prev_is_enriched && !prev.title.trim().is_empty() {
            if item.original_title.is_none() && item.title != prev.title {
                item.original_title = Some(item.title.clone());
            }
            item.title = prev.title.clone();
        }
        if !has_non_empty_text(item.original_title.as_deref()) {
            item.original_title = prev.original_title.clone();
        }
        if !has_non_empty_text(item.overview.as_deref()) {
            item.overview = prev.overview.clone();
        }
        if !has_non_empty_text(item.poster_url.as_deref()) {
            item.poster_url = prev.poster_url.clone();
        }
        if !has_non_empty_text(item.backdrop_url.as_deref()) {
            item.backdrop_url = prev.backdrop_url.clone();
        }
        if item.community_rating.is_none() {
            item.community_rating = prev.community_rating;
        }
        if !has_non_empty_genres(&item.genres) && has_non_empty_genres(&prev.genres) {
            item.genres = prev.genres.clone();
        }
    }
}

struct TmdbItemEnrichment {
    title: Option<String>,
    original_title: Option<String>,
    overview: Option<String>,
    poster_url: Option<String>,
    backdrop_url: Option<String>,
    community_rating: Option<f32>,
    genres: Value,
}

#[allow(clippy::too_many_arguments)]
async fn fetch_tmdb_item_enrichment(
    state: &AppState,
    client: &reqwest::Client,
    tmdb_api_key: &str,
    tmdb_api_base_override: Option<&str>,
    has_proxy: bool,
    media_type: &str,
    tmdb_id: &str,
    language: &str,
) -> Result<TmdbItemEnrichment, String> {
    let _permit = if tmdb_api_base_override.is_none() {
        state.tmdb_rate_limiter.acquire(None).await
    } else {
        None
    };
    let kind = if media_type == "Series" {
        "tv"
    } else {
        "movie"
    };
    let pinned_base = resolve_pinned_tmdb_base_url(tmdb_api_base_override, has_proxy)
        .await
        .map_err(|err| redact_error_secrets(&err.to_string(), &[tmdb_api_key]))?;
    let api_base = resolve_tmdb_api_base(tmdb_api_base_override);
    let endpoint = build_tmdb_endpoint(&api_base, &format!("{kind}/{tmdb_id}"));
    let response = send_ssrf_safe_get(
        client,
        &endpoint,
        &[("language", language)],
        has_proxy,
        Some(tmdb_api_key),
        Some(&pinned_base),
        "TMDB 详情",
    )
    .await
    .map_err(|err| redact_error_secrets(&err.to_string(), &[tmdb_api_key]))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    let body = read_response_text_limited(response, "TMDB 详情")
        .await
        .map_err(|err| redact_error_secrets(&err.to_string(), &[tmdb_api_key]))?;
    let root: Value = serde_json::from_str(&body).map_err(|err| err.to_string())?;
    let Some(obj) = root.as_object() else {
        return Err("TMDB 详情响应不是 JSON 对象".into());
    };
    let title = if media_type == "Series" {
        non_empty_str(obj.get("name")).or_else(|| non_empty_str(obj.get("title")))
    } else {
        non_empty_str(obj.get("title")).or_else(|| non_empty_str(obj.get("name")))
    };
    let original_title = if media_type == "Series" {
        non_empty_str(obj.get("original_name")).or_else(|| non_empty_str(obj.get("original_title")))
    } else {
        non_empty_str(obj.get("original_title")).or_else(|| non_empty_str(obj.get("original_name")))
    };
    let community_rating = value_as_f64(obj.get("vote_average"))
        .filter(|&v| v > 0.0 && v <= 10.0)
        .map(|v| v as f32);

    Ok(TmdbItemEnrichment {
        title,
        original_title,
        overview: non_empty_str(obj.get("overview")),
        poster_url: normalize_image_url(obj.get("poster_path"), TMDB_POSTER_BASE),
        backdrop_url: normalize_image_url(obj.get("backdrop_path"), TMDB_BACKDROP_BASE),
        community_rating,
        genres: parse_genres_from_object(obj),
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn enrich_missing_mdblist_items(
    state: &AppState,
    client: &reqwest::Client,
    list_id: i64,
    effective_library_ids: &[i64],
    tmdb_api_key: &str,
    tmdb_api_base_override: Option<&str>,
    has_proxy: bool,
    language: &str,
    items: &mut [UpsertExternalListItem],
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> Result<(), SyncStepError> {
    if is_cancelled(cancel_rx) {
        return Err(SyncStepError::Cancelled);
    }
    let tmdb_pairs: Vec<(String, String)> = items
        .iter()
        .filter_map(|item| {
            item.tmdb_id
                .as_ref()
                .map(|id| (item.media_type.clone(), id.clone()))
        })
        .collect();
    let imdb_pairs: Vec<(String, String)> = items
        .iter()
        .filter_map(|item| {
            item.imdb_id
                .as_ref()
                .map(|id| (item.media_type.clone(), id.to_ascii_lowercase()))
        })
        .collect();

    let (matched_tmdb, matched_imdb) = external_lists::find_matched_provider_keys(
        &state.db,
        effective_library_ids,
        &tmdb_pairs,
        &imdb_pairs,
    )
    .await
    .map_err(SyncStepError::Failed)?;

    let candidates: Vec<(usize, String, String)> = items
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            let locally_matched =
                item.tmdb_id.as_ref().is_some_and(|id| {
                    matched_tmdb.contains(&(item.media_type.clone(), id.clone()))
                }) || item.imdb_id.as_ref().is_some_and(|id| {
                    matched_imdb.contains(&(item.media_type.clone(), id.to_ascii_lowercase()))
                });
            if locally_matched {
                return None;
            }
            let already_enriched = has_non_empty_text(item.poster_url.as_deref())
                && has_non_empty_text(item.overview.as_deref());
            if already_enriched {
                return None;
            }
            let tmdb_id = item.tmdb_id.clone()?;
            Some((idx, item.media_type.clone(), tmdb_id))
        })
        .take(MAX_TMDB_ENRICH_PER_SYNC)
        .collect();

    if candidates.is_empty() {
        return Ok(());
    }

    let enrichments: Vec<(usize, Option<TmdbItemEnrichment>)> = stream::iter(candidates)
        .map(|(idx, media_type, tmdb_id)| async move {
            if is_cancelled(cancel_rx) {
                return (idx, None);
            }
            match fetch_tmdb_item_enrichment(
                state,
                client,
                tmdb_api_key,
                tmdb_api_base_override,
                has_proxy,
                &media_type,
                &tmdb_id,
                language,
            )
            .await
            {
                Ok(enrichment) => (idx, Some(enrichment)),
                Err(error) => {
                    debug!(
                        list_id,
                        %media_type,
                        %tmdb_id,
                        %error,
                        "Skipped TMDB enrichment for missing external list item"
                    );
                    (idx, None)
                }
            }
        })
        .buffer_unordered(TMDB_ENRICH_CONCURRENCY)
        .collect()
        .await;

    if is_cancelled(cancel_rx) {
        return Err(SyncStepError::Cancelled);
    }

    for (idx, maybe_enrichment) in enrichments {
        let Some(enrichment) = maybe_enrichment else {
            continue;
        };
        let Some(item) = items.get_mut(idx) else {
            continue;
        };
        if let Some(zh_title) = enrichment.title {
            if item.original_title.is_none() {
                item.original_title = enrichment
                    .original_title
                    .or_else(|| (item.title != zh_title).then(|| item.title.clone()));
            }
            item.title = zh_title;
        } else if item.original_title.is_none() {
            item.original_title = enrichment.original_title;
        }
        if let Some(overview) = enrichment.overview {
            item.overview = Some(overview);
        }
        if let Some(poster_url) = enrichment.poster_url {
            item.poster_url = Some(poster_url);
        }
        if let Some(backdrop_url) = enrichment.backdrop_url {
            item.backdrop_url = Some(backdrop_url);
        }
        if let Some(rating) = enrichment.community_rating {
            item.community_rating = Some(rating);
        }
        if has_non_empty_genres(&enrichment.genres) {
            item.genres = enrichment.genres;
        }
    }

    Ok(())
}
