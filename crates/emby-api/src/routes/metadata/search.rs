use super::*;

pub(super) async fn search_movie(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    search_remote(state, body, "Movie").await
}

pub(super) async fn search_series(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    search_remote(state, body, "Series").await
}

pub(super) async fn search_empty(
    Extension(_auth): Extension<AuthenticatedUser>,
    Json(_body): Json<Value>,
) -> impl IntoResponse {
    Json(json!([]))
}

pub(super) async fn search_person(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    search_remote(state, body, "Person").await
}

pub(super) async fn search_box_set(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    search_remote(state, body, "BoxSet").await
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct RemoteSearchImageQuery {
    pub(super) image_url: Option<String>,
    #[allow(dead_code)]
    pub(super) provider_name: Option<String>,
}

pub(super) async fn get_remote_search_image(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<RemoteSearchImageQuery>,
) -> Response {
    if !auth.is_admin {
        return AppError::Forbidden("Admin access required".into()).into_response();
    }
    let url = match q.image_url {
        Some(url) if !url.trim().is_empty() => url,
        _ => return (StatusCode::BAD_REQUEST, "ImageUrl required").into_response(),
    };
    let _download_permit = match state.acquire_remote_image_download_permit().await {
        Ok(permit) => permit,
        Err(error) => return error.into_response(),
    };
    match crate::routes::images::send_remote_image_request(&state, reqwest::Method::GET, &url).await
    {
        Ok(resp) => {
            if !resp.status().is_success() {
                return (resp.status(), "Remote image request failed").into_response();
            }
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("image/jpeg")
                .to_string();
            let bytes = match crate::routes::images::read_remote_image_bytes(resp).await {
                Ok(bytes) => bytes,
                Err(error) => return error.into_response(),
            };
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CONTENT_LENGTH, bytes.len().to_string())
                .body(Body::from(bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(error @ AppError::ValidationError(_)) => error.into_response(),
        Err(error) => {
            tracing::warn!(url = %url, %error, "Failed to fetch remote search image");
            (StatusCode::BAD_GATEWAY, "Failed to fetch remote image").into_response()
        }
    }
}

pub(super) async fn search_remote(
    state: ApiState,
    body: Value,
    item_type: &str,
) -> AppResult<Json<Value>> {
    let search_info = body.get("SearchInfo").or_else(|| body.get("searchInfo"));
    let name = search_info
        .and_then(|s| s.get("Name").or_else(|| s.get("name")))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let year = search_info
        .and_then(|s| s.get("Year").or_else(|| s.get("year")))
        .and_then(|v| v.as_i64())
        .and_then(|year| i32::try_from(year).ok());

    if name.is_empty() {
        return Ok(Json(json!([])));
    }

    if item_type.eq_ignore_ascii_case("BoxSet") {
        let provider_cfg = metadata_provider_config(&state).await;
        let Some(key) = provider_cfg.tmdb_key else {
            return Ok(Json(json!([])));
        };
        let provider = emby_metadata::tmdb::TmdbProvider::with_proxy(
            key,
            5,
            provider_cfg.proxy_url.as_deref(),
        )
        .with_shared_rate_limiter(state.tmdb_semaphore.clone())
        .with_language(
            provider_cfg
                .preferred_language
                .unwrap_or_else(|| "zh-CN".into()),
        );
        let query = emby_metadata::provider::MetadataSearchQuery {
            name,
            year,
            ..Default::default()
        };
        let items = provider
            .search_collection(&query)
            .await
            .map_err(|error| AppError::InternalError(error.to_string()))?
            .into_iter()
            .map(|result| remote_search_result_json(result, "BoxSet"))
            .collect::<Vec<_>>();
        return Ok(Json(json!(items)));
    }

    let media_type = media_type_from_item_type(item_type);
    let provider_cfg = metadata_provider_config(&state).await;
    let lib_opts = search_library_options(&state, search_info, item_type).await?;
    let scrape_opts = scrape_options_from_library_options(&lib_opts, item_type);

    let query = emby_metadata::provider::MetadataSearchQuery {
        name,
        year,
        media_type: Some(media_type),
        ..Default::default()
    };

    let mut items = Vec::new();
    let mut successful_provider_requests = 0usize;
    let mut provider_errors = Vec::new();
    for fetcher in &scrape_opts.metadata_fetcher_order {
        if fetcher_matches(fetcher, "TheMovieDb") {
            if let Some(key) = provider_cfg.tmdb_key.as_ref() {
                let provider = emby_metadata::tmdb::TmdbProvider::with_proxy(
                    key.clone(),
                    5,
                    provider_cfg.proxy_url.as_deref(),
                )
                .with_shared_rate_limiter(state.tmdb_semaphore.clone());
                match search_provider_results(&provider, &query, item_type).await {
                    Ok(results) => {
                        successful_provider_requests += 1;
                        items.extend(results);
                    }
                    Err(error) => provider_errors.push(format!("TheMovieDb: {error}")),
                }
            }
        } else if fetcher_matches(fetcher, "TheTvDb") && media_type == MediaType::Series {
            if let Some(key) = provider_cfg.tvdb_key.as_ref() {
                let provider = emby_metadata::tvdb::TvdbProvider::with_proxy(
                    key.clone(),
                    3,
                    provider_cfg.proxy_url.as_deref(),
                )
                .with_shared_rate_limiter(state.tvdb_semaphore.clone())
                .with_shared_token(state.tvdb_token.clone());
                match search_provider_results(&provider, &query, item_type).await {
                    Ok(results) => {
                        successful_provider_requests += 1;
                        items.extend(results);
                    }
                    Err(error) => provider_errors.push(format!("TheTvDb: {error}")),
                }
            }
        }
    }

    if successful_provider_requests == 0 && !provider_errors.is_empty() {
        return Err(AppError::InternalError(format!(
            "All metadata search providers failed: {}",
            provider_errors.join("; ")
        )));
    }

    Ok(Json(json!(items)))
}

pub(super) async fn search_provider_results(
    provider: &dyn MetadataProvider,
    query: &emby_metadata::provider::MetadataSearchQuery,
    item_type: &str,
) -> AppResult<Vec<Value>> {
    let results = provider
        .search(query)
        .await
        .map_err(|error| AppError::InternalError(error.to_string()))?;
    Ok(results
        .into_iter()
        .map(|result| remote_search_result_json(result, item_type))
        .collect())
}

pub(super) fn remote_search_result_json(result: MetadataSearchResult, item_type: &str) -> Value {
    let mut item = json!({
        "Name": result.name,
        "ImageUrl": result.image_url,
        "SearchProviderName": result.provider_name,
        "Artists": [],
        "ProviderIds": result.provider_ids,
    });
    if !matches!(item_type, "Person" | "BoxSet")
        && let Some(overview) = result.overview
    {
        item["Overview"] = json!(overview);
    }
    if !matches!(item_type, "Person" | "BoxSet") {
        item["ProductionYear"] = json!(result.year);
        item["PremiereDate"] = json!(result.premiere_date);
    }
    item
}

pub(super) async fn search_library_options(
    state: &ApiState,
    search_info: Option<&Value>,
    item_type: &str,
) -> AppResult<serde_json::Value> {
    for key in ["ItemId", "itemId", "Id", "id", "ParentId", "parentId"] {
        let Some(id) = search_info
            .and_then(|s| s.get(key))
            .and_then(|v| v.as_str())
            .and_then(|s| Uuid::parse_str(s).ok())
        else {
            continue;
        };
        if let Some(row) = emby_db::repo::items::get_by_id(&state.db, id).await? {
            return item_library_options(&state.db, row.id).await;
        }
    }

    Ok(json!({
        "TypeOptions": [{
            "Type": item_type,
            "MetadataFetchers": ["TheMovieDb"],
            "MetadataFetcherOrder": [],
            "ImageFetchers": ["TheMovieDb"],
            "ImageFetcherOrder": [],
            "ImageOptions": []
        }],
        "DisabledLocalMetadataReaders": [],
        "MetadataSavers": []
    }))
}

pub(super) fn fetcher_matches(configured_name: &str, provider_name: &str) -> bool {
    provider_name.eq_ignore_ascii_case(configured_name)
        || provider_name == "TheMovieDb" && configured_name.eq_ignore_ascii_case("TheMovieDb")
        || provider_name == "TheTvDb"
            && matches!(
                configured_name.to_ascii_lowercase().as_str(),
                "thetvdb" | "the tvdb"
            )
        || provider_name == "FanArt"
            && matches!(
                configured_name.to_ascii_lowercase().as_str(),
                "fanart" | "fanart.tv" | "fanarttv"
            )
}

pub(super) fn configured_source_priority(
    provider_name: &str,
    fetcher_order: &[String],
    fallback_priority: u32,
) -> u32 {
    fetcher_order
        .iter()
        .position(|fetcher| fetcher_matches(fetcher, provider_name))
        .and_then(|index| u32::try_from(index).ok())
        // Local NFO and user edits reserve priorities 0 and 1.
        .map(|index| index.saturating_add(2))
        .unwrap_or(fallback_priority)
}

pub(super) async fn apply_search_result(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<ApplySearchQuery>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let mut item_id = parse_metadata_apply_resource_id(&state, &id).await?;

    if emby_db::repo::collections::get_by_id(&state.db, item_id)
        .await?
        .is_some()
    {
        apply_collection_search_result(state, item_id, body, q.replace_all_images).await?;
        return Ok(StatusCode::NO_CONTENT);
    }

    let row = emby_db::repo::items::get_by_id(&state.db, item_id)
        .await?
        .ok_or_else(metadata_object_reference_error)?;

    let mut provider_ids = body
        .get("ProviderIds")
        .or_else(|| body.get("providerIds"))
        .cloned()
        .unwrap_or(json!({}));
    if body
        .get("SearchResultType")
        .or_else(|| body.get("searchResultType"))
        .and_then(Value::as_str)
        .is_some_and(|value| value.eq_ignore_ascii_case("Series"))
    {
        provider_ids = series_search_ids_for_child(&row, &provider_ids);
    }
    if provider_ids
        .as_object()
        .map(|o| !o.is_empty())
        .unwrap_or(false)
    {
        item_id = emby_db::repo::items::update_metadata(
            &state.db,
            item_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(provider_ids.clone()),
                ..Default::default()
            },
        )
        .await?;
    }
    // Applying a search result can update provider IDs before the background
    // scrape fills the remaining metadata.
    state.invalidate_media_read_cache().await;

    let provider_cfg = metadata_provider_config(&state).await;
    let cache_dir = state.config.cache_dir.clone();
    let pool = state.db.clone();
    let cache_state = state.clone();
    let item_type = row.r#type.clone();
    let media_path = row.path.as_deref().map(PathBuf::from);
    let selected_name = body
        .get("Name")
        .or_else(|| body.get("name"))
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| row.name.clone());
    let selected_year = body
        .get("ProductionYear")
        .or_else(|| body.get("Year"))
        .and_then(|v| v.as_i64())
        .and_then(|year| i32::try_from(year).ok())
        .or(row.production_year);
    let lib_opts = item_library_options(&state.db, item_id).await?;
    let metadata_lang = metadata_language(&lib_opts, &provider_cfg);
    let mut scrape_opts = scrape_options_from_library_options(&lib_opts, &item_type);
    scrape_opts.read_local_metadata = false;
    let Some(refresh_claim) = state.try_claim_metadata_refresh(item_id) else {
        tracing::debug!(%item_id, "Metadata search result is already being applied");
        return Ok(StatusCode::NO_CONTENT);
    };

    tokio::spawn(async move {
        let _refresh_claim = refresh_claim;
        let _refresh_permit = match cache_state.acquire_metadata_refresh_permit().await {
            Ok(permit) => permit,
            Err(error) => {
                tracing::warn!(%item_id, %error, "Apply search result queue unavailable");
                return;
            }
        };
        let tmdb_provider = provider_cfg.tmdb_key.as_ref().map(|key| {
            emby_metadata::tmdb::TmdbProvider::with_proxy(
                key.clone(),
                5,
                provider_cfg.proxy_url.as_deref(),
            )
            .with_shared_rate_limiter(provider_cfg.tmdb_semaphore.clone())
            .with_language(&metadata_lang)
        });
        let tvdb_provider = provider_cfg.tvdb_key.as_ref().map(|key| {
            emby_metadata::tvdb::TvdbProvider::with_proxy(
                key.clone(),
                3,
                provider_cfg.proxy_url.as_deref(),
            )
            .with_shared_rate_limiter(provider_cfg.tvdb_semaphore.clone())
            .with_shared_token(provider_cfg.tvdb_token.clone())
        });
        let fanart_provider = provider_cfg.fanart_key.as_ref().map(|key| {
            emby_metadata::fanart::FanartProvider::with_proxy(
                key.clone(),
                3,
                provider_cfg.proxy_url.as_deref(),
            )
            .with_shared_rate_limiter(provider_cfg.fanart_semaphore.clone())
        });

        let mut sources = Vec::new();
        if let Some(provider) = tmdb_provider.as_ref() {
            sources.push(emby_metadata::scraper::ScrapeSource {
                name: provider.name(),
                priority: configured_source_priority(
                    provider.name(),
                    &scrape_opts.metadata_fetcher_order,
                    provider.priority(),
                ),
                provider,
            });
        }
        if let Some(provider) = tvdb_provider.as_ref() {
            sources.push(emby_metadata::scraper::ScrapeSource {
                name: provider.name(),
                priority: configured_source_priority(
                    provider.name(),
                    &scrape_opts.metadata_fetcher_order,
                    provider.priority(),
                ),
                provider,
            });
        }
        if let Some(provider) = fanart_provider.as_ref() {
            sources.push(emby_metadata::scraper::ScrapeSource {
                name: provider.name(),
                priority: configured_source_priority(
                    provider.name(),
                    &scrape_opts.metadata_fetcher_order,
                    provider.priority(),
                ),
                provider,
            });
        }

        let mpath = media_path;
        let (nfo_path, _image_paths) = match companion_metadata_files(mpath.as_deref()).await {
            Ok(files) => files,
            Err(error) => {
                tracing::warn!("Apply search result cannot inspect local metadata: {error}");
                return;
            }
        };
        let image_paths: Vec<PathBuf> = Vec::new();

        if let Err(e) = emby_metadata::scraper::scrape_item_full(
            &pool,
            item_id,
            &selected_name,
            selected_year,
            &item_type,
            &sources,
            mpath.as_deref(),
            nfo_path.as_deref(),
            &image_paths,
            None,
            None,
            None,
            &[],
            &cache_dir,
            Some(&metadata_lang),
            provider_cfg.proxy_url.as_deref(),
            &scrape_opts,
        )
        .await
        {
            tracing::warn!("Apply search result failed: {e}");
        } else {
            cache_state.invalidate_media_read_cache().await;
        }
    });

    Ok(StatusCode::NO_CONTENT)
}

/// Emby searches for a season/episode through the Series provider endpoint,
/// then applies the selected show identity to the child coordinates. Keep the
/// series IDs out of the child's canonical identity: providers receive a
/// hierarchy key and replace it with the actual season/episode IDs after the
/// scrape succeeds.
pub(super) fn series_search_ids_for_child(
    row: &emby_db::models::MediaItemRow,
    provider_ids: &Value,
) -> Value {
    series_search_ids_for_child_fields(
        &row.r#type,
        row.parent_index_number,
        row.index_number,
        provider_ids,
    )
}

pub(super) fn series_search_ids_for_child_fields(
    item_type: &str,
    parent_index_number: Option<i32>,
    index_number: Option<i32>,
    provider_ids: &Value,
) -> Value {
    let suffix = match item_type {
        "Season" => index_number.map(|season| format!(":{season}")),
        "Episode" => parent_index_number
            .zip(index_number)
            .map(|(season, episode)| format!(":{season}:{episode}")),
        _ => None,
    };
    let Some(suffix) = suffix else {
        return provider_ids.clone();
    };
    let Some(ids) = provider_ids.as_object() else {
        return json!({});
    };

    let mut child_ids = serde_json::Map::new();
    for provider in ["Tmdb", "Tvdb"] {
        if let Some(id) = ids
            .get(provider)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            child_ids.insert(provider.into(), json!(format!("{id}{suffix}")));
            if provider == "Tmdb" {
                child_ids.insert("TmdbSeries".into(), json!(id));
            }
        }
    }
    Value::Object(child_ids)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct ApplySearchQuery {
    pub(super) replace_all_images: Option<bool>,
}

pub(super) async fn apply_collection_search_result(
    state: ApiState,
    collection_id: Uuid,
    body: Value,
    replace_all_images: Option<bool>,
) -> AppResult<()> {
    let provider_ids = body
        .get("ProviderIds")
        .or_else(|| body.get("providerIds"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let tmdb_id = provider_ids
        .get("Tmdb")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    emby_db::repo::collections::update_remote_metadata(
        &state.db,
        collection_id,
        None,
        provider_ids,
    )
    .await?;
    state.invalidate_media_read_cache().await;

    let Some(tmdb_id) = tmdb_id else {
        return Ok(());
    };
    let provider_cfg = metadata_provider_config(&state).await;
    let Some(key) = provider_cfg.tmdb_key else {
        return Ok(());
    };
    let metadata_language = provider_cfg
        .preferred_language
        .clone()
        .unwrap_or_else(|| "zh-CN".into());
    let Some(refresh_claim) = state.try_claim_metadata_refresh(collection_id) else {
        tracing::debug!(%collection_id, "Collection metadata refresh is already queued or running");
        return Ok(());
    };

    tokio::spawn(async move {
        let _refresh_claim = refresh_claim;
        let _refresh_permit = match state.acquire_metadata_refresh_permit().await {
            Ok(permit) => permit,
            Err(error) => {
                tracing::warn!(%collection_id, %error, "Collection metadata refresh queue unavailable");
                return;
            }
        };
        let provider = emby_metadata::tmdb::TmdbProvider::with_proxy(
            key,
            5,
            provider_cfg.proxy_url.as_deref(),
        )
        .with_shared_rate_limiter(state.tmdb_semaphore.clone())
        .with_language(metadata_language.clone());

        let result = async {
            let metadata = provider
                .get_collection_metadata(&tmdb_id, Some(&metadata_language))
                .await?;
            let overview = metadata.overview.as_deref();
            let provider_ids = serde_json::to_value(metadata.provider_ids)
                .map_err(|error| AppError::InternalError(error.to_string()))?;
            emby_db::repo::collections::update_remote_metadata(
                &state.db,
                collection_id,
                overview,
                provider_ids,
            )
            .await?;

            if replace_all_images.unwrap_or(false) {
                clear_collection_images(&state, collection_id).await?;
            }
            let images = provider.get_collection_images(&tmdb_id).await?;
            let mut saved_primary = false;
            let mut saved_backdrop = false;
            for image in images {
                let save_image = match image.image_type.as_str() {
                    "Primary" if !saved_primary => {
                        saved_primary = true;
                        true
                    }
                    "Backdrop" if !saved_backdrop => {
                        saved_backdrop = true;
                        true
                    }
                    _ => false,
                };
                if !save_image {
                    continue;
                }
                let download_lock = state
                    .remote_image_download_lock(format!(
                        "remote-image:Collection:{}:{}:0",
                        collection_id,
                        image.image_type.to_ascii_lowercase()
                    ))
                    .await;
                let _download_lock_guard = download_lock.lock().await;
                let _download_permit = state.acquire_remote_image_download_permit().await?;
                let response = crate::routes::images::send_remote_image_request(
                    &state,
                    reqwest::Method::GET,
                    &image.url,
                )
                .await?;
                if !response.status().is_success() {
                    return Err(AppError::InternalError(format!(
                        "Collection image download returned HTTP {}",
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
                    &state,
                    "Collection",
                    collection_id,
                    &image.image_type,
                    0,
                    &bytes,
                    content_type.as_deref(),
                )
                .await?;
            }
            Ok::<(), AppError>(())
        }
        .await;

        if let Err(error) = result {
            tracing::warn!(collection_id = %collection_id, "Apply collection search result failed: {error}");
        } else {
            state.invalidate_media_read_cache().await;
        }
    });

    Ok(())
}

pub(super) async fn clear_collection_images(
    state: &ApiState,
    collection_id: Uuid,
) -> AppResult<()> {
    let paths =
        emby_db::repo::images::delete_all_owner_images(&state.db, "Collection", collection_id)
            .await?;
    crate::routes::images::remove_unreferenced_image_paths(state, &paths).await;
    Ok(())
}
