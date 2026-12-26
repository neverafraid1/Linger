use super::*;

pub(super) async fn get_next_up(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<BrowseQuery>,
) -> AppResult<impl IntoResponse> {
    let limit = q.limit.unwrap_or(i64::MAX);
    let start = q.start_index.unwrap_or(0);
    let series_id = q
        .series_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty());
    if let Some(series_id) = series_id
        && !is_well_formed_media_id(series_id)
    {
        return Err(emby_guid_format_error());
    }

    let user_id = next_up_user_id(&state, &auth, q.user_id.as_deref()).await?;

    // A resolved Series narrows Next Up to that show's remaining episodes;
    // omitting SeriesId (or supplying another well-formed ID) returns the
    // global one-per-series Next Up feed.
    let selected_series_id = match series_id.and_then(parse_media_id) {
        Some(item_id) => {
            match emby_db::repo::items::get_by_id_projected(&state.db, item_id, true).await? {
                Some(item) if item.r#type == "Series" => Some(item_id),
                _ => None,
            }
        }
        None => None,
    };

    let access = UserAccessContext::load(&state, user_id).await?;
    let (effective_library_ids, allowed_series_ids) = if let Some(parent_id) = q
        .parent_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        validate_recommendation_parent_id(parent_id)?;
        if let Some(resolved) = parse_media_id(parent_id) {
            if let Some(vscope) =
                crate::routes::virtual_libraries::resolve_virtual_library_matched_scope(
                    &state,
                    Some(resolved),
                    &access,
                    user_id,
                    Some(vec!["series".into()]),
                )
                .await?
            {
                (
                    vscope.effective_library_ids,
                    Some(vscope.matched_version_ids),
                )
            } else if access.visible_library_ids.contains(&resolved) {
                (vec![resolved], None)
            } else if emby_db::repo::libraries::get_by_id(&state.db, resolved)
                .await?
                .is_some()
            {
                (Vec::new(), None)
            } else {
                (access.visible_library_ids.clone(), None)
            }
        } else {
            (access.visible_library_ids.clone(), None)
        }
    } else {
        (access.visible_library_ids.clone(), None)
    };
    if effective_library_ids.is_empty()
        || allowed_series_ids.as_ref().is_some_and(Vec::is_empty)
        || (selected_series_id.is_some()
            && allowed_series_ids
                .as_ref()
                .is_some_and(|allowed| !allowed.contains(&selected_series_id.unwrap_or_default())))
    {
        return Ok(Json(empty_items_value()));
    }
    let rating_limit = access.parental_rating_limit;
    let tag_policy = access.tag_visibility_policy.as_ref();
    // Next Up performs a per-user watched-history aggregation twice (for the
    // page and its total). The result is invalidated with that user's media
    // cache whenever play state or visibility changes, so short shared Redis
    // caching removes repeated home-screen polls without serving stale state.
    let cache_key = if state.redis.is_some() {
        let cache_key_data = serde_json::to_vec(&json!({
            "Query": &q,
            "SelectedSeriesId": selected_series_id,
            "Libraries": crate::state::hash_sorted_id_list(&effective_library_ids),
            "AllowedSeries": allowed_series_ids.as_deref().map(crate::state::hash_sorted_id_list),
            "RatingLimit": rating_limit,
            "TagPolicy": tag_policy.map(|policy| (policy.inclusive, &policy.tags)),
        }))
        .map_err(|error| {
            AppError::InternalError(format!("Cannot encode Next Up cache key: {error}"))
        })?;
        format!(
            "next-up:{user_id}:{}",
            hex::encode(sha2::Sha256::digest(cache_key_data))
        )
    } else {
        String::new()
    };
    let value = state
        .get_or_compute_user_media_read_json(
            user_id,
            &cache_key,
            Duration::from_secs(30),
            || async {
                let options = q.list_options(ItemProjection::Suggestions, false);
                let lite = options.can_use_lite_projection();
                let (next_up_rows, total) = match selected_series_id {
                    Some(series_id) => {
                        next_up_episode_rows_projected(
                            &state,
                            user_id,
                            &effective_library_ids,
                            tag_policy,
                            series_id,
                            rating_limit,
                            start,
                            limit,
                            q.enable_total_record_count != Some(false),
                            lite,
                        )
                        .await?
                    }
                    None => {
                        next_up_global_scoped_episode_rows_projected(
                            &state,
                            user_id,
                            &effective_library_ids,
                            allowed_series_ids.as_deref(),
                            tag_policy,
                            rating_limit,
                            start,
                            limit,
                            q.enable_total_record_count != Some(false),
                            lite,
                        )
                        .await?
                    }
                };
                let items = options
                    .finalize_rows(&state, next_up_rows, user_id, None, &access, None)
                    .await?;
                Ok(json!({
                    "Items": items,
                    "TotalRecordCount": total
                }))
            },
        )
        .await?;
    Ok(Json(value))
}

async fn next_up_user_id(
    state: &ApiState,
    auth: &AuthenticatedUser,
    requested: Option<&str>,
) -> AppResult<Uuid> {
    // An authenticated user's token is authoritative when UserId is omitted.
    // Yamby uses this form even for administrators; requiring the redundant
    // query value turns a valid home/show request into a 500.
    let Some(requested) = requested.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(auth.user_id);
    };
    if !auth.is_admin {
        return Ok(auth.user_id);
    }
    let user_id = Uuid::parse_str(requested).map_err(|_| emby_guid_format_error())?;
    if emby_db::repo::users::get_by_id(&state.db, user_id)
        .await?
        .is_none()
    {
        return Err(emby_object_ref_error());
    }
    Ok(user_id)
}

pub(super) async fn get_missing_episodes(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<BrowseQuery>,
) -> AppResult<Json<Value>> {
    virtual_episode_response(&state, &auth, &q, VirtualEpisodeKind::Missing).await
}

pub(super) async fn get_upcoming(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<BrowseQuery>,
) -> AppResult<Json<Value>> {
    virtual_episode_response(&state, &auth, &q, VirtualEpisodeKind::Upcoming).await
}

async fn virtual_episode_response(
    state: &ApiState,
    auth: &AuthenticatedUser,
    q: &BrowseQuery,
    kind: VirtualEpisodeKind,
) -> AppResult<Json<Value>> {
    let user_id = user_id_from_query(auth, q.user_id.as_deref())?;
    let access = UserAccessContext::load(state, user_id).await?;
    let series_id = if let Some(parent_id) = q
        .parent_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if !is_well_formed_media_id(parent_id) {
            return Err(emby_guid_format_error());
        }
        let series_row = require_show_series(state, parent_id).await?;
        require_item_row_access_with_context(state, &access, &series_row).await?;
        Some(series_row.id)
    } else {
        None
    };
    // Missing and Upcoming always use aired order, independent of browse sorting.
    let page = emby_db::repo::episode_catalog::virtual_episode_page(
        &state.db,
        &access.visible_library_ids,
        access.visibility_policy(),
        series_id,
        kind,
        q.start_index.unwrap_or(0),
        q.limit,
    )
    .await?;
    let items = page
        .items
        .into_iter()
        .map(|entry| virtual_episode_dto(state, entry))
        .collect();

    Ok(Json(json!({
        "Items": project_virtual_episode_items(items),
        "TotalRecordCount": page.total_count
    })))
}

fn virtual_episode_dto(state: &ApiState, row: VirtualEpisode) -> BaseItemDto {
    let entry = row.episode;
    let image_tags: HashMap<String, String> =
        serde_json::from_value(row.series_image_tags).unwrap_or_default();
    let series_primary_image_tag = image_tags.get("Primary").cloned();
    let series_thumb_image_tag = image_tags.get("Thumb").cloned();
    BaseItemDto {
        name: entry.name,
        server_id: Some(state.config.server_id.clone()),
        overview: entry.overview,
        premiere_date: entry.premiere_date.map(crate::routes::library::emby_date),
        production_year: entry.production_year,
        index_number: Some(entry.episode_number),
        parent_index_number: Some(entry.season_number),
        provider_ids: Some(HashMap::new()),
        item_type: Some("Episode".into()),
        series_name: Some(row.series_name),
        series_id: Some(entry.series_id.to_string()),
        series_primary_image_tag,
        parent_thumb_item_id: series_thumb_image_tag
            .as_ref()
            .map(|_| entry.series_id.to_string()),
        parent_thumb_image_tag: series_thumb_image_tag,
        location_type: Some(LocationType::Virtual),
        ..Default::default()
    }
}

/// Missing and upcoming episodes deliberately have no local item ID. Emby
/// projects them into this compact virtual shape rather than a normal episode
/// DTO with file, image, and playback fields.
fn project_virtual_episode_items(items: Vec<BaseItemDto>) -> Vec<Value> {
    const KEYS: [&str; 15] = [
        "Name",
        "ServerId",
        "PremiereDate",
        "Overview",
        "ProductionYear",
        "IndexNumber",
        "ParentIndexNumber",
        "ProviderIds",
        "Type",
        "SeriesName",
        "SeriesId",
        "SeriesPrimaryImageTag",
        "ParentThumbItemId",
        "ParentThumbImageTag",
        "LocationType",
    ];

    items
        .into_iter()
        .map(|item| {
            let mut object = match serde_json::to_value(item) {
                Ok(Value::Object(object)) => object,
                _ => Map::new(),
            };
            object.retain(|key, _| KEYS.contains(&key.as_str()));
            object.entry("ProviderIds").or_insert_with(|| json!({}));
            Value::Object(object)
        })
        .collect()
}

pub(super) async fn get_seasons(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<BrowseQuery>,
) -> AppResult<impl IntoResponse> {
    let series_row = require_show_series(&state, &id).await?;
    let series_id = series_row.id;
    let user_id = user_id_from_query(&auth, q.user_id.as_deref())?;
    let access = UserAccessContext::load(&state, user_id).await?;
    require_item_row_access_with_context(&state, &access, &series_row).await?;
    let id_filter = show_id_filter(&q)?;
    let (sort_by, sort_order) = show_sort_options(&q);
    let SearchSortFlags {
        enable_chinese_search,
        enable_pinyin_sort,
    } = state.search_sort_flags().await;
    let mut query = ItemQuery {
        series_id: Some(series_id),
        item_type: Some("Season".into()),
        sort_by: Some(sort_by),
        sort_order: Some(sort_order),
        enable_chinese_search,
        enable_pinyin_sort,
        ids: id_filter.ids.clone(),
        exclude_ids: id_filter.exclude_ids.clone(),
        start_index: show_id_filter_start_index(&q, &id_filter),
        limit: show_id_filter_limit(&q, &id_filter),
        skip_total_count: q.enable_total_record_count == Some(false),
        collapse_media_versions: true,
        ..Default::default()
    };
    access.apply_to_item_query(&mut query);
    apply_show_item_filters(&q, &mut query, user_id);
    let list_options = q.list_options(ItemProjection::ShowBrowse, true);
    query.lite_projection = list_options.can_use_lite_projection();
    let result = emby_db::repo::items::query_items(&state.db, &query).await?;
    let rows = apply_show_id_filter_pagination(result.items, &q, &id_filter);
    let items = list_options
        .finalize_rows(&state, rows, user_id, Some(&series_row), &access, None)
        .await?;
    let total = browse_total_record_count(&q, result.total_count as i32);
    Ok(Json(json!({
        "Items": items,
        "TotalRecordCount": total
    })))
}

fn episode_window_anchors(q: &BrowseQuery) -> (Option<i64>, Option<i64>) {
    let start_item_id = q
        .start_item_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(parse_media_id);
    let adjacent_to_id = if start_item_id.is_none() {
        q.adjacent_to
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .and_then(parse_media_id)
    } else {
        None
    };
    (start_item_id, adjacent_to_id)
}

const SHOW_EPISODES_CACHE_TTL: Duration = Duration::from_secs(60);
const SHOW_EPISODES_LOCAL_CACHE_MAX_BYTES: usize = 512 * 1024;

pub(super) fn show_episodes_cache_key(
    user_id: Uuid,
    path_item_id: i64,
    q: &BrowseQuery,
    enable_pinyin_sort: bool,
    access: &UserAccessContext,
) -> Option<String> {
    if q.search_term.is_some()
        || q.parent_id
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        || has_nonempty_csv_value(q.ids.as_deref())
        || has_nonempty_csv_value(q.exclude_item_ids.as_deref())
        || q.filters
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        || q.is_played.is_some()
        || q.is_favorite.is_some()
        || q.has_overview.is_some()
        || q.has_subtitles.is_some()
        || q.is_special_season.is_some()
    {
        return None;
    }
    let (sort_by, sort_order) = show_sort_options(q);
    let (start_item_id, adjacent_to_id) = episode_window_anchors(q);
    let scope = catalog_cache_key_fragment(access, Some(path_item_id), false, None);
    let key_payload = serde_json::to_vec(&json!({
        "PathItemId": path_item_id,
        "SeasonId": q.season_id.as_deref().map(str::trim).filter(|v| !v.is_empty()),
        "Season": q.season.as_deref().map(str::trim).filter(|v| !v.is_empty()),
        "SortBy": sort_by,
        "SortOrder": sort_order,
        "EnablePinyinSort": enable_pinyin_sort,
        "StartIndex": q.start_index.unwrap_or(0).max(0),
        "Limit": q.limit,
        "Fields": q.fields.as_deref().map(str::trim).filter(|v| !v.is_empty()),
        "EnableImages": q.enable_images,
        "EnableImageTypes": q.enable_image_types.as_deref(),
        "ImageTypeLimit": q.image_type_limit,
        "EnableUserData": q.enable_user_data,
        "EnableTotalRecordCount": q.enable_total_record_count,
        "StartItemId": start_item_id,
        "AdjacentTo": adjacent_to_id,
        "CanDownload": access.can_download,
        "Scope": scope,
    }))
    .ok()?;
    Some(format!(
        "show-episodes:{user_id}:{path_item_id}:{}",
        hex::encode(sha2::Sha256::digest(key_payload))
    ))
}

pub(super) async fn get_episodes(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<BrowseQuery>,
) -> AppResult<Response> {
    let Some(path_item_id) = parse_media_id(&id) else {
        return Err(requested_show_item_not_found());
    };
    let user_id = user_id_from_query(&auth, q.user_id.as_deref())?;
    let user_cache_epoch = state.user_media_read_cache_epoch(user_id);
    let sort_flags = state.search_sort_flags().await;
    let access = UserAccessContext::load(&state, user_id).await?;
    let cache_key = show_episodes_cache_key(
        user_id,
        path_item_id,
        &q,
        sort_flags.enable_pinyin_sort,
        &access,
    );
    let Some(cache_key) = cache_key else {
        let value = compute_show_episodes(&state, user_id, &id, &q, &access, sort_flags).await?;
        return Ok(Json(value).into_response());
    };
    state
        .user_media_response(
            user_id,
            None,
            &cache_key,
            &cache_key,
            user_cache_epoch,
            SHOW_EPISODES_CACHE_TTL,
            SHOW_EPISODES_LOCAL_CACHE_MAX_BYTES,
            || compute_show_episodes(&state, user_id, &id, &q, &access, sort_flags),
        )
        .await
}

async fn compute_show_episodes(
    state: &ApiState,
    user_id: Uuid,
    id: &str,
    q: &BrowseQuery,
    access: &UserAccessContext,
    sort_flags: SearchSortFlags,
) -> AppResult<Value> {
    let lite_parent = access.tag_visibility_policy.is_none();
    let mut show_target = require_show_episodes_target(state, id, lite_parent).await?;
    let preloaded_series = match show_target.access_item_row.take() {
        Some(item) => item,
        None => emby_db::repo::items::get_by_id_projected(
            &state.db,
            show_target.access_item_id,
            lite_parent,
        )
        .await?
        .ok_or_else(|| {
            AppError::NotFound(format!("Item {} not found", show_target.access_item_id))
        })?,
    };
    require_item_row_access_with_context(state, access, &preloaded_series).await?;
    if let Some(parent_id) = q
        .parent_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        // The generic BaseItemsRequest parser validates ParentId here, but
        // TvShowsService does not use it to replace the series path scope.
        validate_recommendation_parent_id(parent_id)?;
    }
    let id_filter = show_id_filter(q)?;
    let (start_item_id, adjacent_to_id) = episode_window_anchors(q);
    let manual_episode_window = start_item_id.is_some() || adjacent_to_id.is_some();
    let start_item_entity_id = match start_item_id {
        Some(target) => emby_db::repo::items::entity_id_for_version(&state.db, target).await?,
        None => None,
    };
    let adjacent_to_entity_id = match adjacent_to_id {
        Some(target) => emby_db::repo::items::entity_id_for_version(&state.db, target).await?,
        None => None,
    };
    let (sort_by, sort_order) = show_sort_options(q);
    let mut query = ItemQuery {
        item_type: Some("Episode".into()),
        sort_by: Some(sort_by),
        sort_order: Some(sort_order),
        enable_chinese_search: sort_flags.enable_chinese_search,
        enable_pinyin_sort: sort_flags.enable_pinyin_sort,
        ids: id_filter.ids.clone(),
        exclude_ids: id_filter.exclude_ids.clone(),
        start_index: if manual_episode_window {
            0
        } else {
            show_id_filter_start_index(q, &id_filter)
        },
        limit: if manual_episode_window {
            None
        } else {
            show_id_filter_limit(q, &id_filter)
        },
        skip_total_count: q.enable_total_record_count == Some(false),
        collapse_media_versions: true,
        ..Default::default()
    };
    access.apply_to_item_query(&mut query);
    apply_show_item_filters(q, &mut query, user_id);
    let requested_season_id = if let Some(season_id) = q
        .season_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        // A supplied SeasonId takes precedence over the series path and may
        // intentionally point to a season from another accessible show.
        Some(require_show_season_id(state, season_id, access).await?)
    } else {
        None
    };
    let requested_season_number =
        if requested_season_id.is_none() && show_target.season_id.is_none() {
            parse_show_season_number(q.season.as_deref())?
        } else {
            None
        };
    let (series_id, season_id, parent_index_number) =
        episode_query_scope(&show_target, requested_season_id, requested_season_number);
    query.series_id = series_id;
    query.season_id = season_id;
    query.parent_index_number = parent_index_number;

    let list_options = q.list_options(ItemProjection::ShowBrowse, false);
    query.lite_projection = list_options.can_use_episode_lite_projection();
    let result = if query.lite_projection
        && emby_db::repo::items::can_use_episode_browse_fast_path(&query)
    {
        emby_db::repo::items::query_episodes_lite(&state.db, &query).await?
    } else {
        emby_db::repo::items::query_items(&state.db, &query).await?
    };
    let mut total_count = result.total_count as i32;
    let rows = if manual_episode_window {
        let mut all_rows = result.items;
        if id_filter.requires_manual_pagination() {
            crate::routes::items::sort_media_rows_by_requested_ids(
                &mut all_rows,
                &id_filter.requested_order,
            );
        }
        let take = q.limit.unwrap_or(i64::MAX).max(0) as usize;
        if let Some(target) = start_item_id {
            if let Some(pos) = all_rows.iter().position(|row| {
                row.id == target || start_item_entity_id.is_some_and(|eid| row.entity_id == eid)
            }) {
                let remaining = all_rows.split_off(pos);
                total_count = remaining.len() as i32;
                let start = q.start_index.unwrap_or(0).max(0) as usize;
                remaining.into_iter().skip(start).take(take).collect()
            } else {
                let start = q.start_index.unwrap_or(0).max(0) as usize;
                all_rows.into_iter().skip(start).take(take).collect()
            }
        } else if let Some(target) = adjacent_to_id {
            total_count = all_rows.len() as i32;
            if let Some(pos) = all_rows.iter().position(|row| {
                row.id == target || adjacent_to_entity_id.is_some_and(|eid| row.entity_id == eid)
            }) {
                let window_start = pos.saturating_sub(1);
                all_rows.into_iter().skip(window_start).take(take).collect()
            } else {
                let start = q.start_index.unwrap_or(0).max(0) as usize;
                all_rows.into_iter().skip(start).take(take).collect()
            }
        } else {
            all_rows
        }
    } else {
        apply_show_id_filter_pagination(result.items, q, &id_filter)
    };
    let items = list_options
        .finalize_rows(state, rows, user_id, Some(&preloaded_series), access, None)
        .await?;
    let total = browse_total_record_count(q, total_count);
    Ok(json!({
        "Items": items,
        "TotalRecordCount": total
    }))
}

pub(super) struct ShowEpisodesTarget {
    pub(super) series_id: i64,
    pub(super) season_id: Option<i64>,
    pub(super) access_item_id: i64,
    pub(super) access_item_row: Option<MediaItemRow>,
}

async fn require_show_episodes_target(
    state: &ApiState,
    id: &str,
    lite: bool,
) -> AppResult<ShowEpisodesTarget> {
    let Some(item_id) = parse_media_id(id) else {
        return Err(requested_show_item_not_found());
    };
    let Some(item) = emby_db::repo::items::get_by_id_projected(&state.db, item_id, lite).await?
    else {
        return Err(requested_show_item_not_found());
    };
    match item.r#type.as_str() {
        "Series" => Ok(ShowEpisodesTarget {
            series_id: item.id,
            season_id: None,
            access_item_id: item.id,
            access_item_row: Some(item),
        }),
        "Season" => {
            let Some(series_id) = item.series_id else {
                return Err(requested_show_item_not_found());
            };
            Ok(ShowEpisodesTarget {
                series_id,
                season_id: Some(item.id),
                access_item_id: series_id,
                access_item_row: None,
            })
        }
        _ => Err(requested_show_item_not_found()),
    }
}

pub(super) fn episode_query_scope(
    target: &ShowEpisodesTarget,
    requested_season_id: Option<i64>,
    requested_season_number: Option<i32>,
) -> (Option<i64>, Option<i64>, Option<i32>) {
    if let Some(season_id) = requested_season_id {
        (None, Some(season_id), None)
    } else if let Some(season_id) = target.season_id {
        (None, Some(season_id), None)
    } else {
        (Some(target.series_id), None, requested_season_number)
    }
}

async fn require_show_series(state: &ApiState, id: &str) -> AppResult<MediaItemRow> {
    let Some(item_id) = parse_media_id(id) else {
        return Err(requested_show_item_not_found());
    };
    match emby_db::repo::items::get_by_id(&state.db, item_id).await? {
        Some(item) if item.r#type == "Series" => Ok(item),
        Some(_) | None => Err(requested_show_item_not_found()),
    }
}

async fn require_show_season_id(
    state: &ApiState,
    id: &str,
    access: &UserAccessContext,
) -> AppResult<i64> {
    if !is_well_formed_media_id(id) {
        return Err(emby_guid_format_error());
    }
    let Some(item_id) = parse_media_id(id) else {
        return Err(requested_show_item_not_found());
    };
    match emby_db::repo::items::get_by_id_projected(&state.db, item_id, true).await? {
        Some(item)
            if item.r#type == "Season" && access.visible_library_ids.contains(&item.library_id) =>
        {
            Ok(item_id)
        }
        Some(_) | None => Err(requested_show_item_not_found()),
    }
}

pub(super) fn requested_show_item_not_found() -> AppError {
    AppError::PlainText {
        status: StatusCode::NOT_FOUND,
        message: "找不到所请求的项目。可能已从服务器中删除了。".into(),
    }
}

pub(super) fn parse_show_season_number(value: Option<&str>) -> AppResult<Option<i32>> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    value.parse::<i32>().map(Some).map_err(|error| {
        let message = match error.kind() {
            std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => {
                "Value was either too large or too small for an Int32.".into()
            }
            _ => format!("The input string '{value}' was not in a correct format."),
        };
        AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message,
        }
    })
}

pub(super) fn browse_total_record_count(query: &BrowseQuery, total: i32) -> i32 {
    if query.enable_total_record_count == Some(false) {
        0
    } else {
        total
    }
}

pub(super) fn browse_requested_is_played(query: &BrowseQuery) -> Option<bool> {
    played_filter(query.is_played, query.filters.as_deref())
}

pub(super) fn browse_requested_is_favorite(query: &BrowseQuery) -> Option<bool> {
    favorite_filter(query.is_favorite, query.filters.as_deref())
}

fn apply_show_item_filters(query: &BrowseQuery, item_query: &mut ItemQuery, user_id: Uuid) {
    let is_played = browse_requested_is_played(query);
    let is_favorite = browse_requested_is_favorite(query);
    item_query.name_contains = query.search_term.clone();
    item_query.is_played = is_played;
    item_query.is_favorite = is_favorite;
    item_query.has_overview = query.has_overview;
    item_query.has_subtitles = query.has_subtitles;
    item_query.is_special_season = query.is_special_season;
    if is_played.is_some() || is_favorite.is_some() {
        item_query.user_id = Some(user_id);
    }
}

pub(super) fn show_sort_options(query: &BrowseQuery) -> (String, String) {
    let fields: Vec<String> = query
        .sort_by
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|field| !field.is_empty())
        .map(|field| field.to_ascii_lowercase())
        .collect();
    let sort_by = if fields.iter().any(|field| field == "parentindexnumber") {
        Some("ParentIndexNumber")
    } else if fields.iter().any(|field| field == "indexnumber") {
        Some("IndexNumber")
    } else if fields.iter().any(|field| field == "datecreated") {
        Some("DateCreated")
    } else if fields.iter().any(|field| field == "premieredate") {
        Some("PremiereDate")
    } else if fields.iter().any(|field| field == "productionyear") {
        Some("ProductionYear")
    } else if fields.iter().any(|field| field == "communityrating") {
        Some("CommunityRating")
    } else if fields.iter().any(|field| field == "runtime") {
        Some("Runtime")
    } else {
        None
    };
    match sort_by {
        Some(sort_by) => (
            sort_by.into(),
            query
                .sort_order
                .clone()
                .filter(|order| !order.trim().is_empty())
                .unwrap_or_else(|| "Ascending".into()),
        ),
        // TvShowsService keeps its natural episode order for unsupported sort
        // names (for example SortName); merely sending SortOrder does not
        // reverse that default order.  Across a Series, that natural order
        // must include the season number before the episode number: clients
        // use this full response as their playback queue.
        None => ("ParentIndexNumber".into(), "Ascending".into()),
    }
}

#[derive(Default)]
struct ShowIdFilter {
    pub(super) ids: Option<Vec<i64>>,
    pub(super) exclude_ids: Option<Vec<i64>>,
    pub(super) requested_order: Vec<i64>,
}

impl ShowIdFilter {
    fn requires_manual_pagination(&self) -> bool {
        !self.requested_order.is_empty()
    }
}

fn show_id_filter(query: &BrowseQuery) -> AppResult<ShowIdFilter> {
    let requested_order = parse_show_item_ids(query.ids.as_deref())?;
    let excluded = parse_show_item_ids(query.exclude_item_ids.as_deref())?;
    let ids_supplied = has_nonempty_csv_value(query.ids.as_deref());
    let excluded_supplied = has_nonempty_csv_value(query.exclude_item_ids.as_deref());
    Ok(ShowIdFilter {
        // An explicit but unknown numeric Id must match nothing rather than
        // silently falling back to the unfiltered show scope.
        ids: ids_supplied.then(|| {
            if requested_order.is_empty() {
                vec![NONEXISTENT_MEDIA_ID]
            } else {
                requested_order.clone()
            }
        }),
        exclude_ids: excluded_supplied.then_some(excluded),
        requested_order,
    })
}

fn parse_show_item_ids(value: Option<&str>) -> AppResult<Vec<i64>> {
    let mut ids = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for value in value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if !is_well_formed_media_id(value) {
            return Err(emby_guid_format_error());
        }
        if let Some(id) = parse_media_id(value)
            && seen.insert(id)
        {
            ids.push(id);
        }
    }
    Ok(ids)
}

fn has_nonempty_csv_value(value: Option<&str>) -> bool {
    value
        .unwrap_or_default()
        .split(',')
        .any(|value| !value.trim().is_empty())
}

fn show_id_filter_start_index(query: &BrowseQuery, filter: &ShowIdFilter) -> i64 {
    if filter.requires_manual_pagination() {
        0
    } else {
        query.start_index.unwrap_or(0)
    }
}

fn show_id_filter_limit(query: &BrowseQuery, filter: &ShowIdFilter) -> Option<i64> {
    if filter.requires_manual_pagination() {
        None
    } else {
        query.limit
    }
}

fn apply_show_id_filter_pagination(
    mut rows: Vec<emby_db::models::MediaItemRow>,
    query: &BrowseQuery,
    filter: &ShowIdFilter,
) -> Vec<emby_db::models::MediaItemRow> {
    if !filter.requires_manual_pagination() {
        return rows;
    }
    crate::routes::items::sort_media_rows_by_requested_ids(&mut rows, &filter.requested_order);
    let start = query.start_index.unwrap_or(0).max(0) as usize;
    let take = query.limit.unwrap_or(i64::MAX).max(0) as usize;
    rows.into_iter().skip(start).take(take).collect()
}
