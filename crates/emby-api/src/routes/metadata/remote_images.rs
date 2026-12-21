use super::*;

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct RemoteImagesQuery {
    // The OpenAPI contract and reference server use `Type`. `ImageType` is
    // accepted by a few older clients but is deliberately ignored by Emby.
    #[serde(rename = "Type")]
    pub(super) image_type: Option<String>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    pub(super) start_index: Option<i32>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    pub(super) limit: Option<i32>,
    pub(super) provider_name: Option<String>,
    #[allow(dead_code)]
    pub(super) include_all_languages: Option<bool>,
}

pub(super) async fn get_remote_images(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<RemoteImagesQuery>,
) -> AppResult<impl IntoResponse> {
    let row = match require_metadata_read_resource(&state, &auth, &id).await? {
        MetadataReadResource::Collection(collection) => {
            return get_collection_remote_images(&state, &collection, &q).await;
        }
        MetadataReadResource::Item(row) => row,
    };
    let item_id = row.id;

    let rt = state.runtime_config.read().await;
    let tmdb_key = non_empty_config_value(rt.tmdb_api_key.clone())
        .or_else(|| non_empty_config_value(state.config.tmdb_api_key.clone()));
    let tvdb_key = non_empty_config_value(rt.tvdb_api_key.clone())
        .or_else(|| non_empty_config_value(state.config.tvdb_api_key.clone()));
    let fanart_key = non_empty_config_value(rt.fanart_api_key.clone())
        .or_else(|| non_empty_config_value(state.config.fanart_api_key.clone()));
    let proxy_url = rt.http_proxy.clone();
    drop(rt);

    // 从 provider_ids 获取 TMDB ID
    let provider_ids: std::collections::HashMap<String, String> =
        serde_json::from_value(row.provider_ids.clone()).unwrap_or_default();
    let media_type = match row.r#type.as_str() {
        "Movie" => emby_metadata::provider::MediaType::Movie,
        "Series" => emby_metadata::provider::MediaType::Series,
        "Season" => emby_metadata::provider::MediaType::Season,
        "Episode" => emby_metadata::provider::MediaType::Episode,
        _ => emby_metadata::provider::MediaType::Movie,
    };

    let tmdb_id = match media_type {
        emby_metadata::provider::MediaType::Season => {
            match (provider_ids.get("TmdbSeries"), row.index_number) {
                (Some(series_id), Some(season_number)) => {
                    Some(format!("{series_id}:{season_number}"))
                }
                _ => None,
            }
        }
        emby_metadata::provider::MediaType::Episode => {
            match (
                provider_ids.get("TmdbSeries"),
                row.parent_index_number,
                row.index_number,
            ) {
                (Some(series_id), Some(season_number), Some(episode_number)) => {
                    Some(format!("{series_id}:{season_number}:{episode_number}"))
                }
                _ => None,
            }
        }
        _ => provider_ids.get("Tmdb").cloned(),
    };

    let tvdb_id = match media_type {
        emby_metadata::provider::MediaType::Movie => None,
        emby_metadata::provider::MediaType::Series => provider_ids.get("Tvdb").cloned(),
        emby_metadata::provider::MediaType::Season
        | emby_metadata::provider::MediaType::Episode => {
            if let Some(series_id) = row.series_id {
                let ids_value =
                    emby_db::repo::items::get_provider_ids_for_version(&state.db, series_id)
                        .await?
                        .unwrap_or(json!({}));
                let ids: std::collections::HashMap<String, String> =
                    serde_json::from_value(ids_value).unwrap_or_default();
                ids.get("Tvdb").cloned()
            } else {
                provider_ids.get("Tvdb").cloned()
            }
        }
        emby_metadata::provider::MediaType::Person => None,
    };

    let lib_opts = item_library_options(&state.db, item_id).await?;
    let scrape_opts = scrape_options_from_library_options(&lib_opts, &row.r#type);
    let provider_order = remote_image_provider_order(
        &scrape_opts.image_fetcher_order,
        !scrape_opts.image_fetchers_configured,
    );
    let provider_filter = q.provider_name.as_deref();
    let mut images = Vec::new();
    let mut provider_errors = Vec::new();

    for provider_kind in &provider_order {
        if provider_filter.is_some_and(|name| !provider_kind.matches(name)) {
            continue;
        }
        match provider_kind {
            RemoteImageProvider::TheMovieDb => {
                let (Some(key), Some(id)) = (tmdb_key.as_ref(), tmdb_id.as_ref()) else {
                    if tmdb_key.is_none() {
                        provider_errors.push("TheMovieDb API key is not configured".to_owned());
                    } else {
                        tracing::debug!(item_id = %item_id, "Skipping TheMovieDb remote images because the item has no TMDB identifier");
                    }
                    continue;
                };
                let provider = emby_metadata::tmdb::TmdbProvider::with_proxy(
                    key.clone(),
                    5,
                    proxy_url.as_deref(),
                )
                .with_shared_rate_limiter(state.tmdb_semaphore.clone());
                match provider.get_images(id, media_type).await {
                    Ok(found) => images.extend(found),
                    Err(error) => provider_errors.push(format!("TheMovieDb: {error}")),
                }
            }
            RemoteImageProvider::TheTvDb => {
                let (Some(key), Some(id)) = (tvdb_key.as_ref(), tvdb_id.as_ref()) else {
                    if tvdb_key.is_none() {
                        provider_errors.push("TheTVDB API key is not configured".to_owned());
                    } else {
                        tracing::debug!(item_id = %item_id, "Skipping TheTVDB remote images because the item has no TVDB identifier");
                    }
                    continue;
                };
                let provider = emby_metadata::tvdb::TvdbProvider::with_proxy(
                    key.clone(),
                    3,
                    proxy_url.as_deref(),
                )
                .with_shared_rate_limiter(state.tvdb_semaphore.clone())
                .with_shared_token(state.tvdb_token.clone());
                match provider.get_images(id, media_type).await {
                    Ok(found) => images.extend(found),
                    Err(error) => provider_errors.push(format!("TheTVDB: {error}")),
                }
            }
            RemoteImageProvider::FanArt => {
                let fanart_id = match media_type {
                    emby_metadata::provider::MediaType::Movie => tmdb_id.as_ref(),
                    emby_metadata::provider::MediaType::Series
                    | emby_metadata::provider::MediaType::Season
                    | emby_metadata::provider::MediaType::Episode => tvdb_id.as_ref(),
                    emby_metadata::provider::MediaType::Person => None,
                };
                let (Some(key), Some(id)) = (fanart_key.as_ref(), fanart_id) else {
                    if fanart_key.is_none() {
                        provider_errors.push("FanArt API key is not configured".to_owned());
                    } else {
                        tracing::debug!(item_id = %item_id, "Skipping FanArt remote images because the item has no compatible provider identifier");
                    }
                    continue;
                };
                let provider = emby_metadata::fanart::FanartProvider::with_proxy(
                    key.clone(),
                    3,
                    proxy_url.as_deref(),
                )
                .with_shared_rate_limiter(state.fanart_semaphore.clone());
                match provider.get_images(id, media_type).await {
                    Ok(found) => images.extend(found),
                    Err(error) => provider_errors.push(format!("FanArt: {error}")),
                }
            }
        }
    }

    if !provider_errors.is_empty() {
        // The native server renders the remote-image picker even when an
        // upstream provider is temporarily unavailable. Surface the failure
        // in logs but return the successful provider results (or an empty
        // list) instead of turning a browse request into an API 500.
        tracing::warn!(item_id = %item_id, errors = %provider_errors.join("; "), "Remote image provider request failed");
    }

    Ok(remote_images_payload(
        images,
        &q,
        provider_order
            .iter()
            .map(|provider| provider.name())
            .collect(),
    ))
}

pub(super) async fn get_collection_remote_images(
    state: &ApiState,
    collection: &emby_db::models::CollectionRow,
    query: &RemoteImagesQuery,
) -> AppResult<Json<Value>> {
    let provider_ids: std::collections::HashMap<String, String> =
        serde_json::from_value(collection.provider_ids.clone()).unwrap_or_default();
    let Some(tmdb_id) = provider_ids.get("Tmdb") else {
        return Ok(remote_images_payload(Vec::new(), query, vec!["TheMovieDb"]));
    };
    let provider_cfg = metadata_provider_config(state).await;
    let Some(key) = provider_cfg.tmdb_key else {
        return Ok(remote_images_payload(Vec::new(), query, vec!["TheMovieDb"]));
    };
    let provider =
        emby_metadata::tmdb::TmdbProvider::with_proxy(key, 5, provider_cfg.proxy_url.as_deref())
            .with_shared_rate_limiter(state.tmdb_semaphore.clone());
    let images = match provider.get_collection_images(tmdb_id).await {
        Ok(images) => images,
        Err(error) => {
            tracing::warn!(collection_id = %collection.id, error = %error, "Collection remote image provider request failed");
            Vec::new()
        }
    };
    Ok(remote_images_payload(images, query, vec!["TheMovieDb"]))
}

pub(super) fn remote_images_payload(
    images: Vec<emby_metadata::provider::RemoteImageResult>,
    query: &RemoteImagesQuery,
    providers: Vec<&str>,
) -> Json<Value> {
    let image_type_filter = query.image_type.as_deref();
    let matching: Vec<_> = images
        .iter()
        .filter(|img| image_type_filter.map_or(true, |t| img.image_type.eq_ignore_ascii_case(t)))
        .collect();
    let total = matching.len() as i32;
    let filtered: Vec<Value> = matching
        .into_iter()
        .skip(query.start_index.unwrap_or(0).max(0) as usize)
        .take(query.limit.unwrap_or(i32::MAX).max(0) as usize)
        .map(remote_image_info_json)
        .collect();
    Json(json!({
        "Images": filtered,
        "TotalRecordCount": total,
        "Providers": providers,
    }))
}

pub(super) fn remote_image_info_json(img: &emby_metadata::provider::RemoteImageResult) -> Value {
    let mut result = serde_json::Map::new();
    result.insert("ProviderName".into(), json!(img.provider_name));
    result.insert("Url".into(), json!(img.url));
    result.insert("Type".into(), json!(img.image_type));
    result.insert(
        "RatingType".into(),
        json!(if img.provider_name.eq_ignore_ascii_case("FanArt") {
            "Likes"
        } else {
            "Score"
        }),
    );
    if let Some(url) = &img.thumbnail_url {
        result.insert("ThumbnailUrl".into(), json!(url));
    }
    if let Some(width) = img.width {
        result.insert("Width".into(), json!(width));
    }
    if let Some(height) = img.height {
        result.insert("Height".into(), json!(height));
    }
    if let Some(rating) = img.rating {
        result.insert("CommunityRating".into(), json!(rating));
    }
    if let Some(vote_count) = img.vote_count {
        result.insert("VoteCount".into(), json!(vote_count));
    }
    if let Some(language) = &img.language {
        result.insert("Language".into(), json!(language));
        result.insert("DisplayLanguage".into(), json!(language));
    }
    Value::Object(result)
}

pub(super) async fn get_remote_image_providers(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let resource = require_metadata_read_resource(&state, &auth, &id).await?;
    let item_type = resource.item_type();
    let provider_order = match &resource {
        MetadataReadResource::Collection(_) => vec![RemoteImageProvider::TheMovieDb],
        MetadataReadResource::Item(row) => {
            let lib_opts = item_library_options(&state.db, row.id).await?;
            let scrape_opts = scrape_options_from_library_options(&lib_opts, &row.r#type);
            remote_image_provider_order(
                &scrape_opts.image_fetcher_order,
                !scrape_opts.image_fetchers_configured,
            )
        }
    };
    Ok(Json(Value::Array(remote_image_provider_descriptors(
        &provider_order,
        item_type,
    ))))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RemoteImageProvider {
    FanArt,
    TheMovieDb,
    TheTvDb,
}

impl RemoteImageProvider {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::FanArt => "FanArt",
            Self::TheMovieDb => "TheMovieDb",
            Self::TheTvDb => "TheTVDB",
        }
    }

    pub(super) fn matches(self, configured_name: &str) -> bool {
        match self {
            Self::FanArt => fetcher_matches(configured_name, "FanArt"),
            Self::TheMovieDb => fetcher_matches(configured_name, "TheMovieDb"),
            Self::TheTvDb => fetcher_matches(configured_name, "TheTvDb"),
        }
    }
}

pub(super) fn remote_image_provider_order(
    configured_fetchers: &[String],
    use_default_when_empty: bool,
) -> Vec<RemoteImageProvider> {
    if configured_fetchers.is_empty() && use_default_when_empty {
        return vec![
            RemoteImageProvider::FanArt,
            RemoteImageProvider::TheMovieDb,
            RemoteImageProvider::TheTvDb,
        ];
    }

    let mut ordered = Vec::new();
    for fetcher in configured_fetchers {
        let Some(provider) = [
            RemoteImageProvider::FanArt,
            RemoteImageProvider::TheMovieDb,
            RemoteImageProvider::TheTvDb,
        ]
        .into_iter()
        .find(|provider| provider.matches(fetcher)) else {
            continue;
        };
        if !ordered.contains(&provider) {
            ordered.push(provider);
        }
    }
    ordered
}

pub(super) fn remote_image_provider_descriptors(
    providers: &[RemoteImageProvider],
    item_type: &str,
) -> Vec<Value> {
    providers
        .iter()
        .filter_map(|provider| {
            let supported_images = remote_image_supported_types(*provider, item_type)?;
            Some(json!({
                "Name": provider.name(),
                "SupportedImages": supported_images,
            }))
        })
        .collect()
}

pub(super) fn remote_image_supported_types(
    provider: RemoteImageProvider,
    item_type: &str,
) -> Option<&'static [&'static str]> {
    match (provider, item_type) {
        (RemoteImageProvider::FanArt, "Episode") => None,
        (RemoteImageProvider::TheMovieDb | RemoteImageProvider::TheTvDb, "Episode") => {
            Some(&["Primary"])
        }
        (RemoteImageProvider::FanArt, "Season") => {
            Some(&["Backdrop", "Thumb", "Banner", "Primary"])
        }
        (RemoteImageProvider::TheMovieDb, "Season") => Some(&["Primary"]),
        (RemoteImageProvider::TheTvDb, "Season") => Some(&["Primary", "Banner", "Backdrop"]),
        (RemoteImageProvider::FanArt, "Series") => {
            Some(&["Primary", "Thumb", "Art", "Logo", "Backdrop", "Banner"])
        }
        (RemoteImageProvider::TheMovieDb, "Series") => Some(&["Primary", "Backdrop", "Logo"]),
        (RemoteImageProvider::TheTvDb, "Series") => {
            Some(&["Primary", "Banner", "Backdrop", "Logo", "Art"])
        }
        (RemoteImageProvider::FanArt, _) => Some(&[
            "Primary", "Thumb", "Art", "Logo", "Disc", "Banner", "Backdrop",
        ]),
        (RemoteImageProvider::TheMovieDb, _) => Some(&["Primary", "Backdrop", "Logo"]),
        (RemoteImageProvider::TheTvDb, _) => {
            Some(&["Primary", "Banner", "Backdrop", "Logo", "Art"])
        }
    }
}

pub(super) async fn download_remote_image(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(query): Query<DownloadRemoteImageQuery>,
    body: Option<Json<Value>>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let item_id = parse_metadata_download_resource_id(&state, &id).await?;

    let owner_type = if emby_db::repo::items::get_by_id(&state.db, item_id)
        .await?
        .is_some()
    {
        "Item"
    } else if emby_db::repo::collections::get_by_id(&state.db, item_id)
        .await?
        .is_some()
    {
        "Collection"
    } else {
        return Err(metadata_requested_item_not_found_error());
    };

    let body = body.map(|Json(value)| value).unwrap_or_default();
    let url = query
        .image_url
        .or_else(|| {
            body.get("ImageUrl")
                .or_else(|| body.get("Url"))
                .or_else(|| body.get("url"))
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        })
        .or_else(|| query.url)
        .filter(|url| !url.trim().is_empty());
    let Some(url) = url else {
        return Err(AppError::PlainText {
            status: StatusCode::BAD_REQUEST,
            message: "Value cannot be null. (Parameter 'url')".into(),
        });
    };
    let image_type = query
        .image_type
        .or_else(|| {
            body.get("Type")
                .or_else(|| body.get("ImageType"))
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "Primary".to_string());
    let task_state = state.clone();
    let download_key = format!(
        "remote-image:{}:{}:{}:0",
        owner_type,
        item_id,
        image_type.to_ascii_lowercase()
    );
    let Some(download_claim) = state.try_claim_remote_image_download(download_key.clone()) else {
        tracing::debug!(%item_id, image_type, "Remote image download is already queued or running");
        return Ok(StatusCode::NO_CONTENT);
    };

    tokio::spawn(async move {
        let _download_claim = download_claim;
        let result = async {
            // The endpoint acknowledges immediately like Emby.  The worker
            // itself is still bounded and coalesced so repeated clicks cannot
            // issue duplicate upstream downloads or race cache writes.
            let download_lock = task_state
                .remote_image_download_lock(download_key.clone())
                .await;
            let _download_lock_guard = download_lock.lock().await;
            let _download_permit = task_state.acquire_remote_image_download_permit().await?;
            let response = crate::routes::images::send_remote_image_request(
                &task_state,
                reqwest::Method::GET,
                &url,
            )
            .await?;
            if !response.status().is_success() {
                return Err(AppError::InternalError(format!(
                    "Image download returned HTTP {} for '{url}'",
                    response.status()
                )));
            }
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let bytes = crate::routes::images::read_remote_image_bytes(response).await?;
            crate::routes::images::save_image_bytes(
                &task_state,
                owner_type,
                item_id,
                &image_type,
                0,
                &bytes,
                content_type.as_deref(),
            )
            .await
        }
        .await;

        match result {
            Ok(()) => tracing::info!("Downloaded image {image_type} for item {item_id}"),
            Err(error) => tracing::warn!("Failed to download image for {item_id}: {error}"),
        }
    });

    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct DownloadRemoteImageQuery {
    pub(super) image_url: Option<String>,
    #[serde(rename = "Type")]
    pub(super) image_type: Option<String>,
    #[allow(dead_code)]
    pub(super) provider_name: Option<String>,
    #[allow(dead_code)]
    pub(super) url: Option<String>,
}

pub(super) async fn collection_for_metadata_access(
    state: &ApiState,
    auth: &AuthenticatedUser,
    collection_id: Uuid,
) -> AppResult<Option<emby_db::models::CollectionRow>> {
    let collection = emby_db::repo::collections::get_by_id(&state.db, collection_id).await?;
    if let Some(collection) = collection {
        if auth.is_admin || collection.user_id.is_none() || collection.user_id == Some(auth.user_id)
        {
            return Ok(Some(collection));
        }
        return Err(AppError::NotFound(format!(
            "Item {collection_id} not found"
        )));
    }
    Ok(None)
}
