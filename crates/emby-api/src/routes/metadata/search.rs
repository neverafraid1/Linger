use super::*;
use emby_app::metadata_scrape::ScrapeRequest;

pub(super) async fn search_remote_handler(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<Value>,
    item_type: &str,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    search_remote(state, body, item_type).await
}

pub(super) async fn search_empty(
    Extension(auth): Extension<AuthenticatedUser>,
    Json(_body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    Ok(Json(json!([])))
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
    if let Err(error) = require_admin(&auth) {
        return error.into_response();
    }
    let url = match q.image_url {
        Some(url) if !url.trim().is_empty() => url,
        _ => return (StatusCode::BAD_REQUEST, "ImageUrl required").into_response(),
    };
    crate::routes::images::proxy_remote_image_response(&state, &url).await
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
            && let Ok(meta) = provider.get_collection_metadata(tmdb_id, Some(&lang)).await
        {
            let result = MetadataSearchResult {
                provider_name: provider.name().into(),
                external_id: tmdb_id.to_string(),
                name: meta.title.unwrap_or_default(),
                original_name: meta.original_title,
                alternate_names: Vec::new(),
                year: meta.year,
                premiere_date: meta.premiere_date,
                overview: meta.overview,
                image_url: meta.primary_image_url,
                provider_ids: meta.provider_ids,
            };
            return Ok(Json(json!([remote_search_result_json(result, "BoxSet")])));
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
            .await?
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
    };

    let mut items = Vec::new();
    let mut successful_provider_requests = 0usize;
    let mut provider_errors: Vec<(&str, AppError)> = Vec::new();
    let sources = provider_cfg.providers.scrape_sources();
    let selected_sources = select_remote_search_sources(
        &sources,
        &scrape_opts.metadata_fetcher_order,
        media_type,
        search_provider_filter,
    );
    for source in selected_sources {
        match search_provider_results(source.provider, &query, item_type).await {
            Ok(results) => {
                successful_provider_requests += 1;
                items.extend(results);
            }
            Err(error) => provider_errors.push((source.name, error)),
        }
    }

    if successful_provider_requests == 0 && !provider_errors.is_empty() {
        return Err(combine_metadata_search_errors(provider_errors));
    }

    Ok(Json(json!(items)))
}

fn is_searchable_source(source_name: &str, media_type: MediaType) -> bool {
    source_name == "TheMovieDb"
        || (source_name == "TheTvDb" && media_type == MediaType::Series)
        || (source_name == "Bangumi"
            && matches!(
                media_type,
                MediaType::Movie | MediaType::Series | MediaType::Season
            ))
}

pub(super) fn select_remote_search_indices(
    source_names: &[&str],
    fetcher_order: &[String],
    media_type: MediaType,
    search_provider_filter: Option<&str>,
) -> Vec<usize> {
    let mut selected = Vec::new();
    for fetcher in fetcher_order {
        let Some((idx, source_name)) =
            source_names.iter().copied().enumerate().find(|&(_, name)| {
                is_searchable_source(name, media_type) && fetcher_matches(fetcher, name)
            })
        else {
            continue;
        };
        if let Some(filter) = search_provider_filter
            && !fetcher_matches(filter, source_name)
            && !fetcher.eq_ignore_ascii_case(filter)
        {
            continue;
        }
        if !selected.contains(&idx) {
            selected.push(idx);
        }
    }

    // Allow admins to explicitly choose Bangumi in manual identification even
    // when the item's library has not enabled Bangumi in its fetcher list.
    if selected.is_empty()
        && let Some(filter) = search_provider_filter
        && fetcher_matches(filter, "Bangumi")
        && let Some(idx) = source_names
            .iter()
            .copied()
            .position(|name| name == "Bangumi" && is_searchable_source(name, media_type))
    {
        selected.push(idx);
    }

    selected
}

fn select_remote_search_sources<'a, 'b>(
    sources: &'a [emby_metadata::scraper::ScrapeSource<'b>],
    fetcher_order: &[String],
    media_type: MediaType,
    search_provider_filter: Option<&str>,
) -> Vec<&'a emby_metadata::scraper::ScrapeSource<'b>> {
    let names: Vec<&str> = sources.iter().map(|source| source.name).collect();
    select_remote_search_indices(&names, fetcher_order, media_type, search_provider_filter)
        .into_iter()
        .filter_map(|idx| sources.get(idx))
        .collect()
}

pub(super) fn combine_metadata_search_errors(mut errors: Vec<(&str, AppError)>) -> AppError {
    if errors.len() == 1
        && let Some((_, error)) = errors.pop()
    {
        return error;
    }
    let summary = errors
        .into_iter()
        .map(|(name, error)| format!("{name}: {error}"))
        .collect::<Vec<_>>()
        .join("; ");
    AppError::BadGateway(format!("所有元数据搜索源均失败：{summary}"))
}

pub(super) async fn search_provider_results(
    provider: &dyn MetadataProvider,
    query: &emby_metadata::provider::MetadataSearchQuery,
    item_type: &str,
) -> AppResult<Vec<Value>> {
    let results = provider.search(query).await?;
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
            let Some(id) = source.get(key).and_then(|v| {
                v.as_i64()
                    .filter(|id| *id > 0 && !matches!(id, 1..=3))
                    .or_else(|| v.as_str().and_then(parse_media_id))
            }) else {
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
        || provider_name == "Bangumi"
            && matches!(
                configured_name.to_ascii_lowercase().as_str(),
                "bangumi" | "bgm" | "bgm.tv"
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

pub(super) type ManualProviderIds = std::collections::BTreeMap<&'static str, String>;

fn normalize_manual_id(provider: &str, id: &str) -> AppResult<String> {
    let invalid = || AppError::ValidationError(format!("Invalid {provider} ID"));
    if provider != "Imdb" {
        return emby_metadata::merge::is_numeric_provider_id(id)
            .then(|| id.trim_start_matches('0').to_owned())
            .ok_or_else(invalid);
    }
    let normalized = id.to_ascii_lowercase();
    let digits = normalized.strip_prefix("tt").ok_or_else(invalid)?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid());
    }
    Ok(normalized)
}

/// Only direct identities trusted by the canonical resolver can authorize a
/// reset. Auxiliary keys such as TmdbSeries cannot identify an item alone.
pub(super) fn normalize_manual_identification_provider_ids(
    provider_ids: &Value,
) -> AppResult<ManualProviderIds> {
    let ids = provider_ids
        .as_object()
        .ok_or_else(|| AppError::ValidationError("ProviderIds must be an object".into()))?;
    let mut normalized = ManualProviderIds::new();
    for (key, value) in ids {
        let id = value
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                AppError::ValidationError("ProviderIds values must be non-empty strings".into())
            })?;
        let Some(provider) = [
            "Tmdb",
            "Tvdb",
            "Imdb",
            "Bangumi",
            "TmdbCollection",
            "TmdbSeries",
            "TvdbSeries",
            "TvdbPerson",
            "Douban",
        ]
        .into_iter()
        .find(|name| key.trim().eq_ignore_ascii_case(name)) else {
            continue;
        };
        let id = normalize_manual_id(provider, id)?;
        if !matches!(
            provider,
            "Tmdb" | "Tvdb" | "Imdb" | "Bangumi" | "TmdbCollection"
        ) {
            continue;
        }
        if normalized.insert(provider, id).is_some() {
            return Err(AppError::ValidationError(format!(
                "Duplicate {provider} ID"
            )));
        }
    }
    if normalized.is_empty() {
        return Err(AppError::ValidationError(
            "ProviderIds must include a supported direct ID".into(),
        ));
    }
    Ok(normalized)
}

/// The collection fetcher uses Tmdb on disk. A collection ID cannot
/// authorize an item reset, even when the client supplies a valid number.
pub(super) fn manual_ids_for_target(
    mut ids: ManualProviderIds,
    collection: bool,
) -> AppResult<ManualProviderIds> {
    let collection_id = ids.remove("TmdbCollection");
    if !collection {
        return (!ids.is_empty()).then_some(ids).ok_or_else(|| {
            AppError::ValidationError("A Tmdb, Tvdb, Imdb or Bangumi item ID is required".into())
        });
    }
    match (ids.get("Tmdb"), collection_id) {
        (Some(id), Some(alias)) if *id != alias => Err(AppError::ValidationError(
            "Conflicting collection IDs".into(),
        )),
        (Some(_), _) => Ok(ids),
        (None, Some(id)) => {
            ids.insert("Tmdb", id);
            Ok(ids)
        }
        (None, None) => Err(AppError::ValidationError(
            "A Tmdb collection ID is required".into(),
        )),
    }
}

pub(super) async fn apply_search_result(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<ApplySearchQuery>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let item_id = parse_metadata_apply_resource_id(&id)?;
    let provider_ids = normalize_manual_identification_provider_ids(
        body.get("ProviderIds")
            .or_else(|| body.get("providerIds"))
            .unwrap_or(&Value::Null),
    )?;

    let Some(refresh_claim) = state.try_claim_metadata_refresh(item_id) else {
        return Ok(StatusCode::CONFLICT);
    };
    let collection = emby_db::repo::collections::get_by_id(&state.db, item_id).await?;
    let provider_ids = manual_ids_for_target(provider_ids, collection.is_some())?;
    match collection {
        Some(collection) if collection.is_locked => return Ok(StatusCode::NO_CONTENT),
        Some(mut collection) => {
            collection.provider_ids = json!(provider_ids);
            emby_db::repo::collections::update_manual_metadata(
                &state.db,
                item_id,
                None,
                None,
                false,
                Some(&collection.provider_ids),
                None,
            )
            .await?;
            state.invalidate_media_read_cache().await;
            refresh_collection(
                state,
                collection,
                q.replace_all_images.unwrap_or(false),
                refresh_claim,
            )
            .await;
            return Ok(StatusCode::NO_CONTENT);
        }
        None => {}
    }

    let row = emby_db::repo::items::get_by_id(&state.db, item_id)
        .await?
        .ok_or_else(emby_object_ref_error)?;
    if row.is_locked() {
        return Ok(StatusCode::NO_CONTENT);
    }
    let selected_is_bangumi = is_bangumi_search_result(&body, &provider_ids);
    let provider_ids = if body
        .get("SearchResultType")
        .or_else(|| body.get("searchResultType"))
        .and_then(Value::as_str)
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("Series"))
    {
        series_search_ids_for_child(&row, &provider_ids)?
    } else {
        json!(provider_ids)
    };
    // This transaction also resets unlocked descendants and the episode
    // catalog for a series. Only validated identities may reach it.
    let Some((item_id, descendants)) =
        emby_db::repo::items::apply_manual_identification(&state.db, item_id, &provider_ids)
            .await?
    else {
        return Ok(StatusCode::NO_CONTENT);
    };
    // Applying a search result can merge/split entities or update provider IDs
    // before the background scrape fills the remaining metadata.
    let _ = emby_db::repo::items::refresh_library_item_counts(&state.db, row.library_id).await;
    state.invalidate_media_read_cache().await;
    if matches!(row.r#type.as_str(), "Movie" | "Episode") {
        state
            .inner
            .emit_scrobble_library_items(row.library_id, vec![item_id]);
    }

    let pool = state.db.clone();
    let cache_state = state.clone();
    let library_id = row.library_id;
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
    let (lib_opts, mut provider_cfg) = refresh_library_config(&state, row.library_id).await?;
    provider_cfg.providers = provider_cfg.providers.without_response_cache();
    let mut scrape_opts = scrape_options_from_library_options(&lib_opts, &item_type);
    scrape_opts.read_local_metadata = false;
    scrape_opts
        .library_name
        .clone_from(&provider_cfg.library_name);
    scrape_opts.replace_metadata = true;
    scrape_opts.replace_images = q.replace_all_images.unwrap_or(false);
    if selected_is_bangumi {
        include_bangumi_in_scrape_options(&mut scrape_opts, &item_type);
    }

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
        let result = ScrapeRequest {
            item_id,
            name: &selected_name,
            year: selected_year,
            item_type: &item_type,
            sources: &sources,
            media_path: media_path.as_deref(),
            nfo_path: None,
            image_paths: &[],
            language: &provider_cfg.language,
            proxy_url: provider_cfg.proxy_url.as_deref(),
            options: &scrape_opts,
        }
        .manual(&cache_state)
        .await;
        match result {
            Err(e) => {
                tracing::warn!("Apply search result failed: {e}");
                broadcast_refresh_failure(&cache_state, item_id, &e);
            }
            Ok(()) => {
                // When re-identifying a Series, propagate the new identity down
                // to its Seasons and Episodes so their titles, overviews, and
                // artwork match the newly identified show.
                let mut updated_ids = vec![item_id.to_string()];
                let mut scrobble_ids = Vec::new();
                if matches!(item_type.as_str(), "Movie" | "Episode") {
                    scrobble_ids.push(item_id);
                }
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
                    child_opts
                        .library_name
                        .clone_from(&provider_cfg.library_name);
                    child_opts.read_local_metadata = false;
                    child_opts.replace_metadata = true;
                    child_opts.replace_images = scrape_opts.replace_images;
                    if selected_is_bangumi {
                        include_bangumi_in_scrape_options(&mut child_opts, &child.r#type);
                    }
                    let child_sources = provider_cfg.sources(&child_opts);
                    let request = ScrapeRequest {
                        item_id: child.id,
                        name: &child.name,
                        year: child.production_year,
                        item_type: &child.r#type,
                        sources: &child_sources,
                        media_path: child.path.as_deref().map(FsPath::new),
                        nfo_path: None,
                        image_paths: &[],
                        language: &provider_cfg.language,
                        proxy_url: provider_cfg.proxy_url.as_deref(),
                        options: &child_opts,
                    };
                    match request.manual(&cache_state).await {
                        Ok(()) => {
                            updated_ids.push(child.id.to_string());
                            if matches!(child.r#type.as_str(), "Movie" | "Episode") {
                                scrobble_ids.push(child.id);
                            }
                        }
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
                if !scrobble_ids.is_empty() {
                    cache_state
                        .inner
                        .emit_scrobble_library_items(library_id, scrobble_ids);
                }
                broadcast_refresh_success(&cache_state, item_id, &updated_ids);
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
    provider_ids: &ManualProviderIds,
) -> AppResult<Value> {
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
    provider_ids: &ManualProviderIds,
) -> AppResult<Value> {
    let suffix = match (item_type, parent_index_number, index_number) {
        ("Season", _, Some(season)) if season >= 0 => format!(":{season}"),
        ("Episode", Some(season), Some(episode)) if season >= 0 && episode > 0 => {
            format!(":{season}:{episode}")
        }
        ("Season", _, _) => {
            return Err(AppError::ValidationError(
                "A season number is required to apply a series search result to a season".into(),
            ));
        }
        ("Episode", _, _) => {
            return Err(AppError::ValidationError(
                "Season and episode numbers are required to apply a series search result".into(),
            ));
        }
        _ => return Ok(json!(provider_ids)),
    };

    let mut child_ids = serde_json::Map::new();
    if let Some(id) = provider_ids.get("Tmdb") {
        child_ids.insert("Tmdb".into(), json!(format!("{id}{suffix}")));
        child_ids.insert("TmdbSeries".into(), json!(id));
    }
    if let Some(id) = provider_ids.get("Tvdb") {
        child_ids.insert("Tvdb".into(), json!(format!("{id}{suffix}")));
    }
    if let Some(id) = provider_ids.get("Bangumi") {
        child_ids.insert("Bangumi".into(), json!(format!("{id}{suffix}")));
    }
    if child_ids.is_empty() {
        return Err(AppError::ValidationError(
            "A Tmdb, Tvdb or Bangumi series ID is required for a season or episode".into(),
        ));
    }
    Ok(Value::Object(child_ids))
}

pub(super) fn is_bangumi_search_result(body: &Value, provider_ids: &ManualProviderIds) -> bool {
    provider_ids.contains_key("Bangumi")
        || body
            .get("SearchProviderName")
            .or_else(|| body.get("searchProviderName"))
            .and_then(Value::as_str)
            .is_some_and(|name| fetcher_matches(name, "Bangumi"))
}

pub(super) fn include_bangumi_in_scrape_options(
    opts: &mut emby_metadata::scraper::ScrapeOptions,
    item_type: &str,
) {
    if !opts
        .metadata_fetcher_order
        .iter()
        .any(|name| fetcher_matches(name, "Bangumi"))
    {
        opts.metadata_fetcher_order.insert(0, "Bangumi".to_string());
        opts.metadata_fetchers_configured = true;
    }
    if !item_type.eq_ignore_ascii_case("Episode")
        && !opts
            .image_fetcher_order
            .iter()
            .any(|name| fetcher_matches(name, "Bangumi"))
    {
        opts.image_fetcher_order.insert(0, "Bangumi".to_string());
        opts.image_fetchers_configured = true;
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct ApplySearchQuery {
    pub(super) replace_all_images: Option<bool>,
}
