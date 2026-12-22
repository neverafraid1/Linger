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
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let year = search_info
        .and_then(|s| s.get("Year").or_else(|| s.get("year")))
        .and_then(|v| v.as_i64())
        .and_then(|year| i32::try_from(year).ok());
    let provider_ids: std::collections::HashMap<String, String> = search_info
        .and_then(|s| s.get("ProviderIds").or_else(|| s.get("providerIds")))
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| {
                    let val = v.as_str()?.trim();
                    (!val.is_empty()).then(|| (k.clone(), val.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    let search_provider_filter = body
        .get("SearchProviderName")
        .or_else(|| body.get("searchProviderName"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());

    if name.is_empty() && provider_ids.is_empty() {
        return Ok(Json(json!([])));
    }

    if item_type.eq_ignore_ascii_case("BoxSet") {
        let cfg = metadata_provider_config(&state, &Value::Null).await;
        let Some(provider) = cfg.providers.tmdb else {
            return Ok(Json(json!([])));
        };
        let lang = cfg.language;
        if let Some(tmdb_id) = provider_ids
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("tmdb"))
            .map(|(_, v)| v.as_str())
        {
            if let Ok(meta) = provider.get_collection_metadata(tmdb_id, Some(&lang)).await {
                let result = MetadataSearchResult {
                    provider_name: provider.name().into(),
                    external_id: tmdb_id.to_string(),
                    name: meta.title.unwrap_or_default(),
                    original_name: meta.original_title,
                    year: meta.year,
                    premiere_date: meta.premiere_date,
                    overview: meta.overview,
                    image_url: meta.primary_image_url,
                    provider_ids: meta.provider_ids,
                };
                return Ok(Json(json!([remote_search_result_json(result, "BoxSet")])));
            }
        }
        if name.is_empty() {
            return Ok(Json(json!([])));
        }
        let query = emby_metadata::provider::MetadataSearchQuery {
            name,
            year,
            provider_ids,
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
    let lib_opts = search_library_options(&state, &body, search_info, item_type).await?;
    let provider_cfg = metadata_provider_config(&state, &lib_opts).await;
    let scrape_opts = scrape_options_from_library_options(&lib_opts, item_type);

    let query = emby_metadata::provider::MetadataSearchQuery {
        name,
        year,
        media_type: Some(media_type),
        language: Some(provider_cfg.language.clone()),
        include_adult: scrape_opts.enable_adult_metadata,
        provider_ids,
        ..Default::default()
    };

    let mut items = Vec::new();
    let mut successful_provider_requests = 0usize;
    let mut provider_errors = Vec::new();
    let sources = provider_cfg.providers.scrape_sources();
    for fetcher in &scrape_opts.metadata_fetcher_order {
        if let Some(filter) = search_provider_filter
            && !fetcher_matches(fetcher, filter)
            && !fetcher.eq_ignore_ascii_case(filter)
        {
            continue;
        }
        let Some(source) = sources.iter().find(|source| {
            (source.name == "TheMovieDb"
                || source.name == "TheTvDb" && media_type == MediaType::Series)
                && fetcher_matches(fetcher, source.name)
        }) else {
            continue;
        };
        match search_provider_results(source.provider, &query, item_type).await {
            Ok(results) => {
                successful_provider_requests += 1;
                items.extend(results);
            }
            Err(error) => provider_errors.push(format!("{}: {error}", source.name)),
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
    body: &Value,
    search_info: Option<&Value>,
    item_type: &str,
) -> AppResult<serde_json::Value> {
    for source in [Some(body), search_info].into_iter().flatten() {
        for key in ["ItemId", "itemId", "Id", "id", "ParentId", "parentId"] {
            let Some(raw_id) = source.get(key).and_then(|v| v.as_str()).map(str::trim) else {
                continue;
            };
            if raw_id.is_empty() {
                continue;
            }
            let resolved = crate::middleware::public_ids::resolve_media_resource_id_cached(
                &state.inner,
                raw_id,
            )
            .await?;
            let Some(id) = resolved else {
                continue;
            };
            if let Some(row) = emby_db::repo::items::get_by_id(&state.db, id).await? {
                return item_library_options(&state.db, row.id).await;
            }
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

    let Some(refresh_claim) = state.try_claim_metadata_refresh(item_id) else {
        return Ok(StatusCode::CONFLICT);
    };
    let mut provider_ids = body
        .get("ProviderIds")
        .or_else(|| body.get("providerIds"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    if let Some(mut collection) = emby_db::repo::collections::get_by_id(&state.db, item_id).await? {
        if !collection.is_locked && provider_ids.as_object().is_some_and(|ids| !ids.is_empty()) {
            emby_db::repo::collections::update_manual_metadata(
                &state.db,
                item_id,
                None,
                None,
                false,
                Some(&provider_ids),
                None,
            )
            .await?;
            state.invalidate_media_read_cache().await;
            collection.provider_ids = provider_ids;
            refresh_collection(
                state,
                collection,
                q.replace_all_images.unwrap_or(false),
                refresh_claim,
            )
            .await;
        }
        return Ok(StatusCode::NO_CONTENT);
    }

    let row = emby_db::repo::items::get_by_id(&state.db, item_id)
        .await?
        .ok_or_else(metadata_object_reference_error)?;
    if row.is_locked() {
        return Ok(StatusCode::NO_CONTENT);
    }
    if body
        .get("SearchResultType")
        .or_else(|| body.get("searchResultType"))
        .and_then(Value::as_str)
        .is_some_and(|value| value.eq_ignore_ascii_case("Series"))
    {
        provider_ids = series_search_ids_for_child(&row, &provider_ids);
    }
    // Binding a Series can redirect it to another hierarchy. Never enumerate
    // children through the merged ID when resetting or scraping this selection.
    let mut descendants = if row.r#type == "Series" {
        emby_db::repo::items::get_recursive_refresh_version_ids(&state.db, item_id, "Series")
            .await?
            .into_iter()
            .filter_map(|(id, _)| (id != item_id).then_some(id))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    if provider_ids.as_object().is_some_and(|ids| !ids.is_empty()) {
        if !emby_db::repo::items::reset_provider_identity_for_version(&state.db, item_id).await? {
            return Ok(StatusCode::NO_CONTENT);
        }
        item_id = emby_db::repo::items::update_metadata(
            &state.db,
            item_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(provider_ids),
                ..Default::default()
            },
        )
        .await?;
        let mut unlocked = Vec::with_capacity(descendants.len());
        for child_id in descendants {
            if emby_db::repo::items::reset_provider_identity_for_version(&state.db, child_id)
                .await?
            {
                unlocked.push(child_id);
            }
        }
        descendants = unlocked;
    }
    // Applying a search result can update provider IDs before the background
    // scrape fills the remaining metadata.
    state.invalidate_media_read_cache().await;

    let cache_dir = state.config.cache_dir.clone();
    let pool = state.db.clone();
    let cache_state = state.clone();
    let public_id = row.public_id;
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
    let provider_cfg = metadata_provider_config(&state, &lib_opts).await;
    let mut scrape_opts = scrape_options_from_library_options(&lib_opts, &item_type);
    scrape_opts.read_local_metadata = false;
    scrape_opts.replace_metadata = true;
    scrape_opts.replace_images = q.replace_all_images.unwrap_or(false);
    let metadata_scrape_gate = Arc::clone(&state.metadata_scrape_gate);

    tokio::spawn(async move {
        let _refresh_claim = refresh_claim;
        let _refresh_permit = match cache_state.acquire_metadata_refresh_permit().await {
            Ok(permit) => permit,
            Err(error) => {
                tracing::warn!(%item_id, %error, "Apply search result queue unavailable");
                return;
            }
        };
        let sources = provider_cfg.sources(&scrape_opts);
        let _scrape_permit = metadata_scrape_gate.acquire().await;
        let result = emby_metadata::scraper::scrape_item_full(
            &pool,
            item_id,
            &selected_name,
            selected_year,
            &item_type,
            &sources,
            media_path.as_deref(),
            None,
            &[],
            &cache_dir,
            Some(&provider_cfg.language),
            provider_cfg.proxy_url.as_deref(),
            &scrape_opts,
        )
        .await;
        match result {
            Err(e) => {
                tracing::warn!("Apply search result failed: {e}");
                cache_state.broadcast_admin_ws(WsMessage {
                    message_type: "MetadataRefreshCompleted".into(),
                    data: json!({
                        "ItemId": item_id.to_string(),
                        "PublicId": public_id.to_string(),
                        "Status": "Failed",
                        "Error": e.to_string(),
                    }),
                    message_id: Uuid::new_v4().to_string(),
                });
            }
            Ok(_) => {
                // When re-identifying a Series, propagate the new identity down
                // to its Seasons and Episodes so their titles, overviews, and
                // artwork match the newly identified show.
                let mut updated_public_ids = vec![public_id.to_string()];
                for child_id in descendants {
                    let Ok(Some(child)) = emby_db::repo::items::get_by_id(&pool, child_id).await
                    else {
                        continue;
                    };
                    if child.is_locked() {
                        continue;
                    }
                    let mut child_opts =
                        scrape_options_from_library_options(&lib_opts, &child.r#type);
                    child_opts.read_local_metadata = false;
                    child_opts.replace_metadata = true;
                    child_opts.replace_images = scrape_opts.replace_images;
                    let child_sources = provider_cfg.sources(&child_opts);
                    match emby_metadata::scraper::scrape_item_full(
                        &pool,
                        child.id,
                        &child.name,
                        child.production_year,
                        &child.r#type,
                        &child_sources,
                        child.path.as_deref().map(FsPath::new),
                        None,
                        &[],
                        &cache_dir,
                        Some(&provider_cfg.language),
                        provider_cfg.proxy_url.as_deref(),
                        &child_opts,
                    )
                    .await
                    {
                        Ok(_) => updated_public_ids.push(child.public_id.to_string()),
                        Err(err) => {
                            tracing::warn!(
                                series_id = %item_id,
                                child_id = %child.id,
                                child_type = %child.r#type,
                                "Failed to refresh descendant after series identify: {err}"
                            );
                        }
                    }
                }
                cache_state.invalidate_media_read_cache().await;
                cache_state.broadcast_ws(WsMessage {
                    message_type: "LibraryChanged".into(),
                    data: json!({
                        "ItemsAdded": [],
                        "ItemsRemoved": [],
                        "ItemsUpdated": updated_public_ids,
                        "FoldersAddedTo": [],
                        "FoldersRemovedFrom": [],
                        "IsEmpty": false,
                    }),
                    message_id: Uuid::new_v4().to_string(),
                });
                cache_state.broadcast_admin_ws(WsMessage {
                    message_type: "MetadataRefreshCompleted".into(),
                    data: json!({
                        "ItemId": item_id.to_string(),
                        "PublicId": public_id.to_string(),
                        "Status": "Completed",
                    }),
                    message_id: Uuid::new_v4().to_string(),
                });
            }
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
