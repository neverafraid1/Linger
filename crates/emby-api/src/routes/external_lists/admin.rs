use super::*;

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct DeleteExternalListQuery {
    #[serde(alias = "deleteTarget", alias = "delete_target")]
    delete_target: Option<bool>,
}

fn parse_external_list_id(raw: &str) -> AppResult<i64> {
    raw.trim()
        .parse::<i64>()
        .ok()
        .filter(|&id| id > 0)
        .ok_or_else(|| AppError::ValidationError(format!("Invalid external list ID: {raw}")))
}

pub(super) fn provider_to_str(provider: ExternalListProviderDto) -> &'static str {
    match provider {
        ExternalListProviderDto::Mdblist => "mdblist",
        ExternalListProviderDto::TmdbList => "tmdb_list",
        ExternalListProviderDto::TraktList => "trakt_list",
    }
}

pub(super) fn provider_from_str(raw: &str) -> ExternalListProviderDto {
    match raw.trim().to_ascii_lowercase().as_str() {
        "tmdb_list" => ExternalListProviderDto::TmdbList,
        "trakt_list" | "trakt" => ExternalListProviderDto::TraktList,
        _ => ExternalListProviderDto::Mdblist,
    }
}

fn output_mode_to_str(mode: ExternalListOutputModeDto) -> &'static str {
    match mode {
        ExternalListOutputModeDto::VirtualLibrary => "virtual_library",
        ExternalListOutputModeDto::Collection => "collection",
    }
}

fn output_mode_from_str(raw: &str) -> ExternalListOutputModeDto {
    match raw.trim().to_ascii_lowercase().as_str() {
        "collection" => ExternalListOutputModeDto::Collection,
        _ => ExternalListOutputModeDto::VirtualLibrary,
    }
}

fn row_to_dto(row: ExternalListRow, overview: Option<String>) -> ExternalListDto {
    ExternalListDto {
        id: row.id.to_string(),
        name: row.name,
        provider: provider_from_str(&row.provider),
        source_url: row.source_url,
        source_list_id: row.source_list_id,
        output_mode: output_mode_from_str(&row.output_mode),
        target_library_id: row.target_library_id.map(|id| id.to_string()),
        target_collection_id: row.target_collection_id.map(|id| id.to_string()),
        overview,
        show_missing_items: row.show_missing_items,
        collection_type: row.collection_type,
        source_library_ids: row
            .source_library_ids
            .iter()
            .map(ToString::to_string)
            .collect(),
        pinned_item_ids: row
            .pinned_item_ids
            .iter()
            .map(ToString::to_string)
            .collect(),
        max_items: row.max_items,
        auto_refresh_hours: row.auto_refresh_hours,
        enabled: row.enabled,
        last_synced_at: row.last_synced_at.map(emby_date),
        last_sync_status: row.last_sync_status,
        last_error: row.last_error,
        total_entries: row.total_entries,
        matched_entries: row.matched_entries,
        created_at: emby_date(row.created_at),
    }
}

async fn row_to_dto_with_overview(
    state: &ApiState,
    row: ExternalListRow,
) -> AppResult<ExternalListDto> {
    let overview = match row.target_collection_id {
        Some(col_id) => emby_db::repo::collections::get_by_id(&state.db, col_id)
            .await?
            .and_then(|col| col.overview),
        None => None,
    };
    Ok(row_to_dto(row, overview))
}

struct ValidatedExternalListInput {
    name: String,
    provider: ExternalListProviderDto,
    source_url: String,
    source_list_id: String,
    show_missing_items: bool,
    collection_type: String,
    source_library_ids: Vec<i64>,
    pinned_item_ids: Vec<i64>,
    max_items: Option<i32>,
    auto_refresh_hours: i32,
    enabled: bool,
}

fn dedup_positive_ids(ids: Vec<i64>, cap: Option<usize>) -> Vec<i64> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in ids {
        if id > 0 && seen.insert(id) {
            out.push(id);
            if cap.is_some_and(|limit| out.len() >= limit) {
                break;
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
async fn validate_external_list_fields(
    state: &ApiState,
    raw_name: &str,
    provider: ExternalListProviderDto,
    raw_source_url: &str,
    raw_source_list_id: &str,
    show_missing_items: bool,
    raw_collection_type: &str,
    raw_source_library_ids: &[String],
    raw_pinned_item_ids: &[String],
    raw_max_items: Option<i32>,
    raw_auto_refresh_hours: i32,
    enabled: bool,
) -> AppResult<ValidatedExternalListInput> {
    let name = raw_name.trim();
    if name.is_empty() {
        return Err(AppError::ValidationError("外部片单名称不能为空".into()));
    }
    let collection_type = {
        let trimmed = raw_collection_type.trim().to_ascii_lowercase();
        if trimmed.is_empty() {
            "mixed".to_owned()
        } else {
            trimmed
        }
    };
    if !VirtualLibraryConfig::is_valid_collection_type(&collection_type) {
        return Err(AppError::ValidationError(
            "CollectionType 仅支持 movies、tvshows 或 mixed".into(),
        ));
    }

    let (source_url, source_list_id) = match provider {
        ExternalListProviderDto::Mdblist => {
            let normalized = emby_app::external_lists::normalize_mdblist_url(raw_source_url)
                .map_err(AppError::ValidationError)?;
            (normalized, raw_source_list_id.trim().to_owned())
        }
        ExternalListProviderDto::TmdbList => {
            let trimmed_id = raw_source_list_id.trim();
            let trimmed_url = raw_source_url.trim();
            if !trimmed_url.is_empty() {
                let _ = emby_app::external_lists::normalize_tmdb_list_id(trimmed_url)
                    .map_err(AppError::ValidationError)?;
            }
            let candidate = if !trimmed_id.is_empty() {
                trimmed_id
            } else {
                trimmed_url
            };
            let normalized_id = emby_app::external_lists::normalize_tmdb_list_id(candidate)
                .map_err(AppError::ValidationError)?;
            let stored_url = format!("https://www.themoviedb.org/list/{normalized_id}");
            (stored_url, normalized_id)
        }
        ExternalListProviderDto::TraktList => {
            let (canonical_url, canonical_id) =
                normalize_trakt_list_source(raw_source_url, raw_source_list_id)
                    .map_err(AppError::ValidationError)?;
            validate_trakt_chart_collection_type(&canonical_id, &collection_type)
                .map_err(AppError::ValidationError)?;
            (canonical_url, canonical_id)
        }
    };

    let source_library_ids = dedup_positive_ids(
        parse_positive_ids(raw_source_library_ids, "SourceLibraryIds")
            .map_err(AppError::ValidationError)?,
        None,
    );
    validate_source_libraries(state, &source_library_ids).await?;

    let pinned_item_ids = dedup_positive_ids(
        parse_positive_ids(raw_pinned_item_ids, "PinnedItemIds")
            .map_err(AppError::ValidationError)?,
        Some(MAX_PINNED_ITEMS),
    );
    let max_items = raw_max_items
        .filter(|&v| v > 0)
        .map(|v| v.clamp(1, MAX_ITEMS_CAP));
    let auto_refresh_hours = raw_auto_refresh_hours.clamp(0, MAX_REFRESH_HOURS);

    Ok(ValidatedExternalListInput {
        name: name.to_owned(),
        provider,
        source_url,
        source_list_id,
        show_missing_items,
        collection_type,
        source_library_ids,
        pinned_item_ids,
        max_items,
        auto_refresh_hours,
        enabled,
    })
}

fn build_backing_virtual_library_config(
    list_id: i64,
    source_library_ids: &[i64],
    pinned_item_ids: &[i64],
    max_items: Option<i32>,
) -> VirtualLibraryConfig {
    VirtualLibraryConfig {
        mode: VirtualLibraryMode::ExternalList,
        external_list_id: Some(list_id),
        source_library_ids: source_library_ids.to_vec(),
        pinned_item_ids: pinned_item_ids.to_vec(),
        max_items: max_items.map(i64::from),
        ..VirtualLibraryConfig::default()
    }
    .normalized()
}

pub(super) async fn list_external_lists(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<ExternalListListResponse>> {
    require_admin(&auth)?;
    let rows = emby_db::repo::external_lists::get_all(&state.db).await?;
    let col_ids: Vec<i64> = rows
        .iter()
        .filter_map(|row| row.target_collection_id)
        .collect();
    let overviews_by_col: HashMap<i64, Option<String>> = if col_ids.is_empty() {
        HashMap::new()
    } else {
        emby_db::repo::collections::get_by_ids(&state.db, &col_ids)
            .await?
            .into_iter()
            .map(|col| (col.id, col.overview))
            .collect()
    };
    let items = rows
        .into_iter()
        .map(|row| {
            let overview = row
                .target_collection_id
                .and_then(|cid| overviews_by_col.get(&cid).cloned().flatten());
            row_to_dto(row, overview)
        })
        .collect();
    Ok(Json(ExternalListListResponse { items }))
}

pub(super) async fn create_external_list(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<CreateExternalListRequest>,
) -> AppResult<Json<ExternalListDto>> {
    require_admin(&auth)?;
    let input = validate_external_list_fields(
        &state,
        &body.name,
        body.provider,
        &body.source_url,
        &body.source_list_id,
        body.show_missing_items,
        &body.collection_type,
        &body.source_library_ids,
        &body.pinned_item_ids,
        body.max_items,
        body.auto_refresh_hours,
        body.enabled,
    )
    .await?;

    let adopt_col_id = if body.output_mode == ExternalListOutputModeDto::Collection {
        parse_optional_adopt_collection_id(body.adopt_collection_id.as_deref())?
    } else {
        None
    };

    let new_list = NewExternalList {
        name: &input.name,
        provider: provider_to_str(input.provider),
        source_url: &input.source_url,
        source_list_id: &input.source_list_id,
        output_mode: output_mode_to_str(body.output_mode),
        target_library_id: None,
        target_collection_id: None,
        show_missing_items: input.show_missing_items,
        collection_type: &input.collection_type,
        source_library_ids: &input.source_library_ids,
        pinned_item_ids: &input.pinned_item_ids,
        max_items: input.max_items,
        auto_refresh_hours: input.auto_refresh_hours,
        enabled: input.enabled,
    };
    let mut created = if body.output_mode == ExternalListOutputModeDto::Collection {
        let (overview, update) = resolve_overview_update(body.overview.as_deref());
        let (list, collection_id) = emby_db::repo::external_lists::insert_with_collection(
            &state.db,
            &new_list,
            adopt_col_id,
            overview,
            update,
        )
        .await?;
        state.cache_media_resource_kind(collection_id, MediaResourceKind::Collection);
        list
    } else {
        let list_id = emby_db::repo::external_lists::insert(&state.db, &new_list)
            .await?
            .id;
        let mut created_lib_id = None;
        let target_result: AppResult<ExternalListRow> = async {
            let vcfg = build_backing_virtual_library_config(
                list_id,
                &input.source_library_ids,
                &input.pinned_item_ids,
                input.max_items,
            );
            let mut options = json!({});
            VirtualLibraryConfig::write_into_library_options(&mut options, &vcfg);
            let lib_id = emby_db::repo::libraries::insert(
                &state.db,
                &input.name,
                &input.collection_type,
                &json!([]),
                &options,
            )
            .await?;
            state.cache_media_resource_kind(lib_id, MediaResourceKind::Library);
            created_lib_id = Some(lib_id);
            emby_db::repo::external_lists::set_targets(&state.db, list_id, Some(lib_id), None).await
        }
        .await;
        match target_result {
            Ok(list) => list,
            Err(error) => {
                let _ = emby_db::repo::external_lists::delete(&state.db, list_id).await;
                if let Some(lib_id) = created_lib_id {
                    let _ = emby_db::repo::libraries::delete(&state.db, lib_id).await;
                    state.invalidate_media_resource_kind(lib_id);
                }
                return Err(error);
            }
        }
    };

    state.invalidate_all_visible_library_ids().await;
    if body.sync_now {
        let list_id = created.id;
        created = match emby_app::external_lists::sync_external_list(&state.inner, list_id).await {
            Ok(outcome) => outcome.list,
            Err(error) => {
                tracing::warn!(list_id, %error, "Initial sync failed, retaining external list");
                emby_db::repo::external_lists::get_by_id(&state.db, list_id)
                    .await?
                    .ok_or_else(|| {
                        AppError::NotFound(format!("External list {list_id} not found"))
                    })?
            }
        };
    }
    Ok(Json(row_to_dto_with_overview(&state, created).await?))
}

pub(super) async fn update_external_list(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id_str): Path<String>,
    Json(body): Json<UpdateExternalListRequest>,
) -> AppResult<Json<ExternalListDto>> {
    require_admin(&auth)?;
    let list_id = parse_external_list_id(&id_str)?;
    let sync_guard = emby_app::external_lists::lock_external_list_sync(list_id).await;
    let existing = emby_db::repo::external_lists::get_by_id(&state.db, list_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("External list {id_str} not found")))?;

    let input = validate_external_list_fields(
        &state,
        &body.name,
        body.provider,
        &body.source_url,
        &body.source_list_id,
        body.show_missing_items,
        &body.collection_type,
        &body.source_library_ids,
        &body.pinned_item_ids,
        body.max_items,
        body.auto_refresh_hours,
        body.enabled,
    )
    .await?;

    let source_changed = provider_to_str(input.provider) != existing.provider
        || input.source_url != existing.source_url
        || input.source_list_id != existing.source_list_id;

    let updated = emby_db::repo::external_lists::update_and_reset_if_source_changed(
        &state.db,
        list_id,
        &UpdateExternalList {
            name: &input.name,
            provider: provider_to_str(input.provider),
            source_url: &input.source_url,
            source_list_id: &input.source_list_id,
            output_mode: &existing.output_mode,
            show_missing_items: input.show_missing_items,
            collection_type: &input.collection_type,
            source_library_ids: &input.source_library_ids,
            pinned_item_ids: &input.pinned_item_ids,
            max_items: input.max_items,
            auto_refresh_hours: input.auto_refresh_hours,
            enabled: input.enabled,
        },
        source_changed,
    )
    .await?
    .ok_or_else(|| AppError::NotFound(format!("External list {id_str} not found")))?;

    if let Some(lib_id) = existing.target_library_id
        && let Some(library) = emby_db::repo::libraries::get_by_id(&state.db, lib_id).await?
    {
        let mut options = if library.options.is_object() {
            library.options
        } else {
            json!({})
        };
        let vcfg = build_backing_virtual_library_config(
            list_id,
            &input.source_library_ids,
            &input.pinned_item_ids,
            input.max_items,
        );
        VirtualLibraryConfig::write_into_library_options(&mut options, &vcfg);
        emby_db::repo::libraries::update_virtual_library(
            &state.db,
            lib_id,
            &input.name,
            &input.collection_type,
            &options,
        )
        .await?;
    }

    if let Some(col_id) = existing.target_collection_id {
        let (overview_val, update_overview) = resolve_overview_update(body.overview.as_deref());
        emby_db::repo::collections::update_manual_metadata(
            &state.db,
            col_id,
            Some(&input.name),
            overview_val,
            update_overview,
            None,
            None,
        )
        .await?;
    }

    // Preserve adopted collection_items (and skip local match recomputation)
    // until the current upstream source has been synchronized at least once.
    let needs_local_resync = updated.last_synced_at.is_some()
        && (updated.output_mode == "collection"
            || existing.pinned_item_ids != input.pinned_item_ids
            || existing.source_library_ids != input.source_library_ids
            || existing.max_items != input.max_items
            || existing.collection_type != input.collection_type);
    let refresh = if needs_local_resync {
        emby_app::external_lists::refresh_local_matches_and_collection_locked(
            &state.inner,
            &updated,
            &sync_guard,
        )
        .await
        .map(|outcome| outcome.list)
    } else {
        Ok(updated)
    };
    state.invalidate_all_visible_library_ids().await;
    Ok(Json(row_to_dto_with_overview(&state, refresh?).await?))
}

pub(super) async fn delete_external_list(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id_str): Path<String>,
    Query(q): Query<DeleteExternalListQuery>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let list_id = parse_external_list_id(&id_str)?;
    let _sync_guard = emby_app::external_lists::lock_external_list_sync(list_id).await;
    let delete_target = q.delete_target.unwrap_or(true);
    let deleted = emby_db::repo::external_lists::delete_with_collection_target(
        &state.db,
        list_id,
        delete_target,
    )
    .await?
    .ok_or_else(|| AppError::NotFound(format!("External list {id_str} not found")))?;

    if delete_target && let Some(lib_id) = deleted.target_library_id {
        let removed_images = emby_db::repo::libraries::delete(&state.db, lib_id).await?;
        state.invalidate_media_resource_kind(lib_id);
        crate::routes::images::remove_unreferenced_image_paths(&state, &removed_images).await;
    }
    if let Some(col_id) = deleted.removed_collection_id {
        state.invalidate_media_resource_kind(col_id);
        crate::routes::images::remove_unreferenced_image_paths(
            &state,
            &deleted.removed_collection_images,
        )
        .await;
    }

    state.invalidate_all_visible_library_ids().await;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn sync_external_list_handler(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id_str): Path<String>,
) -> AppResult<Json<ExternalListSyncResponse>> {
    require_admin(&auth)?;
    let list_id = parse_external_list_id(&id_str)?;
    let outcome = emby_app::external_lists::sync_external_list(&state.inner, list_id)
        .await
        .map_err(|error| match error {
            AppError::NotFound(_) => {
                AppError::NotFound(format!("External list {id_str} not found"))
            }
            other => other,
        })?;
    Ok(Json(ExternalListSyncResponse {
        list: row_to_dto_with_overview(&state, outcome.list).await?,
        total_entries: outcome.total_entries,
        matched_entries: outcome.matched_entries,
        synced_collection_items: outcome.synced_collection_items,
    }))
}

pub(super) fn trakt_builtin_presets() -> Vec<ExternalListPresetDto> {
    vec![
        ExternalListPresetDto {
            id: "trakt_trending_movies".to_owned(),
            name: "Trakt 全球实时热门电影".to_owned(),
            description: "Trakt 社区当前全球实时热播电影榜单".to_owned(),
            provider: ExternalListProviderDto::TraktList,
            source_url: "https://trakt.tv/movies/trending".to_owned(),
            source_list_id: "movies/trending".to_owned(),
            collection_type: "movies".to_owned(),
            show_missing_items: true,
        },
        ExternalListPresetDto {
            id: "trakt_trending_shows".to_owned(),
            name: "Trakt 全球实时热门剧集".to_owned(),
            description: "Trakt 社区当前全球实时追看剧集榜单".to_owned(),
            provider: ExternalListProviderDto::TraktList,
            source_url: "https://trakt.tv/shows/trending".to_owned(),
            source_list_id: "shows/trending".to_owned(),
            collection_type: "tvshows".to_owned(),
            show_missing_items: true,
        },
    ]
}

pub(super) async fn get_external_list_presets(
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<ExternalListPresetsResponse>> {
    require_admin(&auth)?;
    let mut items: Vec<ExternalListPresetDto> = emby_app::external_lists::builtin_presets()
        .into_iter()
        .map(|preset| ExternalListPresetDto {
            id: preset.id.to_owned(),
            name: preset.name.to_owned(),
            description: preset.description.to_owned(),
            provider: provider_from_str(preset.provider),
            source_url: preset.source_url.to_owned(),
            source_list_id: preset.source_list_id.to_owned(),
            collection_type: preset.collection_type.to_owned(),
            show_missing_items: preset.show_missing_items,
        })
        .collect();
    items.extend(trakt_builtin_presets());
    Ok(Json(ExternalListPresetsResponse { items }))
}
