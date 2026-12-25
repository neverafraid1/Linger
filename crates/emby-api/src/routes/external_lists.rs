//! Admin CRUD, sync, presets, and Emby full-chart evaluation for external lists
//! (`/Linlang/ExternalLists/*`, virtual library full-chart rendering, and smart
//! collection BoxSet rendering).

use std::collections::{HashMap, HashSet};

use axum::{
    Json, Router,
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post, put},
};
use emby_core::{
    error::{AppError, AppResult},
    virtual_library::{VirtualLibraryConfig, VirtualLibraryMode},
};
use emby_db::{
    models::{ExternalListItemRow, ExternalListRow, MediaItemRow},
    repo::external_lists::{NewExternalList, UpdateExternalList},
};
use emby_dto::admin::{
    CreateExternalListRequest, ExternalListDto, ExternalListListResponse,
    ExternalListOutputModeDto, ExternalListPresetDto, ExternalListPresetsResponse,
    ExternalListProviderDto, ExternalListSyncResponse, UpdateExternalListRequest,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::middleware::auth::AuthenticatedUser;
use crate::routes::access::{UserAccessContext, can_access_library, require_admin};
use crate::routes::items::{
    ItemListOptions, apply_image_options_to_values, default_user_data_json, finalize_inline_rows,
};
use crate::routes::library::{emby_date, stable_tag};
use crate::routes::virtual_libraries::{parse_positive_ids, validate_source_libraries};
use crate::state::ApiState;

const MAX_PINNED_ITEMS: usize = 100;
const MAX_ITEMS_CAP: i32 = 500;
const MAX_REFRESH_HOURS: i32 = 720;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route(
            "/Linlang/ExternalLists",
            get(list_external_lists).post(create_external_list),
        )
        .route(
            "/Linlang/ExternalLists/Presets",
            get(get_external_list_presets),
        )
        .route(
            "/Linlang/ExternalLists/{id}",
            put(update_external_list).delete(delete_external_list),
        )
        .route(
            "/Linlang/ExternalLists/{id}/Sync",
            post(sync_external_list_handler),
        )
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct DeleteExternalListQuery {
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

fn provider_to_str(provider: ExternalListProviderDto) -> &'static str {
    match provider {
        ExternalListProviderDto::Mdblist => "mdblist",
        ExternalListProviderDto::TmdbList => "tmdb_list",
    }
}

fn provider_from_str(raw: &str) -> ExternalListProviderDto {
    match raw.trim().to_ascii_lowercase().as_str() {
        "tmdb_list" => ExternalListProviderDto::TmdbList,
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

fn row_to_dto(row: ExternalListRow) -> ExternalListDto {
    ExternalListDto {
        id: row.id.to_string(),
        name: row.name,
        provider: provider_from_str(&row.provider),
        source_url: row.source_url,
        source_list_id: row.source_list_id,
        output_mode: output_mode_from_str(&row.output_mode),
        target_library_id: row.target_library_id.map(|id| id.to_string()),
        target_collection_id: row.target_collection_id.map(|id| id.to_string()),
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
            let candidate = if !trimmed_id.is_empty() {
                trimmed_id
            } else {
                trimmed_url
            };
            let normalized_id = emby_app::external_lists::normalize_tmdb_list_id(candidate)
                .map_err(AppError::ValidationError)?;
            let stored_url = if !trimmed_url.is_empty() {
                trimmed_url.to_owned()
            } else {
                format!("https://www.themoviedb.org/list/{normalized_id}")
            };
            (stored_url, normalized_id)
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

async fn list_external_lists(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<ExternalListListResponse>> {
    require_admin(&auth)?;
    let rows = emby_db::repo::external_lists::get_all(&state.db).await?;
    let items = rows.into_iter().map(row_to_dto).collect();
    Ok(Json(ExternalListListResponse { items }))
}

async fn create_external_list(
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

    let inserted = emby_db::repo::external_lists::insert(
        &state.db,
        &NewExternalList {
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
        },
    )
    .await?;
    let list_id = inserted.id;

    let target_result: AppResult<()> = async {
        match body.output_mode {
            ExternalListOutputModeDto::VirtualLibrary => {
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
                emby_db::repo::external_lists::set_targets(&state.db, list_id, Some(lib_id), None)
                    .await?;
            }
            ExternalListOutputModeDto::Collection => {
                let col_id =
                    emby_db::repo::collections::insert(&state.db, &input.name, None, false).await?;
                emby_db::repo::external_lists::set_targets(&state.db, list_id, None, Some(col_id))
                    .await?;
            }
        }
        Ok(())
    }
    .await;

    if let Err(error) = target_result {
        let _ = emby_db::repo::external_lists::delete(&state.db, list_id).await;
        return Err(error);
    }

    state.invalidate_all_visible_library_ids().await;
    state.invalidate_media_read_cache().await;

    if body.sync_now
        && let Err(error) =
            emby_app::external_lists::sync_external_list(&state.inner, list_id).await
    {
        tracing::warn!(
            list_id,
            %error,
            "Initial external list sync failed after creation; list retained with error state"
        );
    }
    if body.sync_now {
        state.invalidate_media_read_cache().await;
    }

    let created = emby_db::repo::external_lists::get_by_id(&state.db, list_id)
        .await?
        .ok_or_else(|| {
            AppError::InternalError("Created external list could not be reloaded".into())
        })?;
    Ok(Json(row_to_dto(created)))
}

async fn update_external_list(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id_str): Path<String>,
    Json(body): Json<UpdateExternalListRequest>,
) -> AppResult<Json<ExternalListDto>> {
    require_admin(&auth)?;
    let list_id = parse_external_list_id(&id_str)?;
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

    emby_db::repo::external_lists::update(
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
    )
    .await?;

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
        emby_db::repo::collections::update_manual_metadata(
            &state.db,
            col_id,
            Some(&input.name),
            None,
            false,
            None,
            None,
        )
        .await?;
    }

    state.invalidate_all_visible_library_ids().await;
    state.invalidate_media_read_cache().await;

    let reloaded = emby_db::repo::external_lists::get_by_id(&state.db, list_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("External list {id_str} not found")))?;
    Ok(Json(row_to_dto(reloaded)))
}

async fn delete_external_list(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id_str): Path<String>,
    Query(q): Query<DeleteExternalListQuery>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let list_id = parse_external_list_id(&id_str)?;
    let existing = emby_db::repo::external_lists::get_by_id(&state.db, list_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("External list {id_str} not found")))?;

    emby_db::repo::external_lists::delete(&state.db, list_id).await?;

    if q.delete_target.unwrap_or(true) {
        if let Some(lib_id) = existing.target_library_id {
            let removed_images = emby_db::repo::libraries::delete(&state.db, lib_id).await?;
            state.invalidate_media_resource_kind(lib_id);
            crate::routes::images::remove_unreferenced_image_paths(&state, &removed_images).await;
        }
        if let Some(col_id) = existing.target_collection_id {
            let removed_images = emby_db::repo::collections::delete(&state.db, col_id).await?;
            state.invalidate_media_resource_kind(col_id);
            crate::routes::images::remove_unreferenced_image_paths(&state, &removed_images).await;
        }
    }

    state.invalidate_all_visible_library_ids().await;
    state.invalidate_media_read_cache().await;
    Ok(StatusCode::NO_CONTENT)
}

async fn sync_external_list_handler(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id_str): Path<String>,
) -> AppResult<Json<ExternalListSyncResponse>> {
    require_admin(&auth)?;
    let list_id = parse_external_list_id(&id_str)?;
    if emby_db::repo::external_lists::get_by_id(&state.db, list_id)
        .await?
        .is_none()
    {
        return Err(AppError::NotFound(format!(
            "External list {id_str} not found"
        )));
    }
    let outcome = emby_app::external_lists::sync_external_list(&state.inner, list_id).await?;
    state.invalidate_media_read_cache().await;
    let list = emby_db::repo::external_lists::get_by_id(&state.db, list_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("External list {id_str} not found")))?;
    Ok(Json(ExternalListSyncResponse {
        list: row_to_dto(list),
        total_entries: outcome.total_entries,
        matched_entries: outcome.matched_entries,
        synced_collection_items: outcome.synced_collection_items,
    }))
}

async fn get_external_list_presets(
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<ExternalListPresetsResponse>> {
    require_admin(&auth)?;
    let items = emby_app::external_lists::builtin_presets()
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
    Ok(Json(ExternalListPresetsResponse { items }))
}

// ── Shared Full-Chart Evaluation & Virtual Item Rendering Helpers ─────────────

#[derive(Debug, Clone, Default)]
pub(crate) struct ExternalListEvalFilters<'a> {
    pub include_item_types: Vec<String>,
    pub exclude_item_types: Vec<String>,
    pub search_term: Option<&'a str>,
    pub years: Option<Vec<i32>>,
    pub is_played: Option<bool>,
    pub is_favorite: Option<bool>,
    pub is_folder: Option<bool>,
    pub exclude_ids: Vec<i64>,
    pub start_index: i64,
    pub limit: Option<i64>,
}

enum ChartEntry {
    Local(Box<MediaItemRow>),
    Virtual(Box<ExternalListItemRow>),
}

pub(crate) fn external_item_primary_image_tag(item_id: i64, poster_url: &str) -> String {
    stable_tag(&format!("ext-poster:{item_id}:{poster_url}"))
}

pub(crate) fn external_item_backdrop_image_tag(item_id: i64, backdrop_url: &str) -> String {
    stable_tag(&format!("ext-backdrop:{item_id}:{backdrop_url}"))
}

fn canonical_external_media_type(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "series" | "show" | "tv" | "tvshow" | "tvshows" => "Series",
        _ => "Movie",
    }
}

fn collection_type_allows(collection_type: &str, item_type: &str) -> bool {
    match collection_type.trim().to_ascii_lowercase().as_str() {
        "movies" => item_type.eq_ignore_ascii_case("Movie"),
        "tvshows" => item_type.eq_ignore_ascii_case("Series"),
        _ => true,
    }
}

fn row_matches_tag_policy(row: &MediaItemRow, access: &UserAccessContext) -> bool {
    let Some(policy) = access.tag_visibility_policy.as_ref() else {
        return true;
    };
    let policy_tags: HashSet<String> = policy
        .tags
        .iter()
        .map(|tag| tag.trim().to_lowercase())
        .filter(|tag| !tag.is_empty())
        .collect();
    if policy_tags.is_empty() {
        return true;
    }
    let has_match = row.tags.as_array().is_some_and(|tags| {
        tags.iter().any(|entry| {
            let text = entry
                .as_str()
                .or_else(|| entry.get("Name").and_then(Value::as_str))
                .or_else(|| entry.get("name").and_then(Value::as_str))
                .unwrap_or_default()
                .trim()
                .to_lowercase();
            !text.is_empty() && policy_tags.contains(&text)
        })
    });
    if policy.inclusive {
        has_match
    } else {
        !has_match
    }
}

fn row_matches_user_visibility(
    row: &MediaItemRow,
    visible_physical: &HashSet<i64>,
    access: &UserAccessContext,
) -> bool {
    visible_physical.contains(&row.library_id)
        && emby_db::repo::items::matches_parental_rating_limit(
            row.official_rating.as_deref(),
            access.parental_rating_limit,
        )
        && row_matches_tag_policy(row, access)
}

async fn resolve_visible_physical_library_ids(
    state: &ApiState,
    list: &ExternalListRow,
    access: &UserAccessContext,
) -> AppResult<Vec<i64>> {
    let visible_set: HashSet<i64> = access.visible_library_ids.iter().copied().collect();
    if visible_set.is_empty() {
        return Ok(Vec::new());
    }
    let all_libs = emby_db::repo::libraries::get_all(&state.db).await?;
    let visible_physical: HashSet<i64> = all_libs
        .into_iter()
        .filter(|lib| !lib.is_virtual() && visible_set.contains(&lib.id))
        .map(|lib| lib.id)
        .collect();
    let mut effective: Vec<i64> = if list.source_library_ids.is_empty() {
        visible_physical.into_iter().collect()
    } else {
        list.source_library_ids
            .iter()
            .copied()
            .filter(|id| visible_physical.contains(id))
            .collect()
    };
    effective.sort_unstable();
    effective.dedup();
    Ok(effective)
}

async fn collect_pinned_entries(
    state: &ApiState,
    list: &ExternalListRow,
    visible_physical_ids: &[i64],
    visible_physical_set: &HashSet<i64>,
    access: &UserAccessContext,
    seen_local_ids: &mut HashSet<i64>,
    seen_entity_ids: &mut HashSet<i64>,
) -> AppResult<Vec<ChartEntry>> {
    if list.pinned_item_ids.is_empty() || visible_physical_ids.is_empty() {
        return Ok(Vec::new());
    }
    let pinned_rows = emby_db::repo::items::get_by_ids(&state.db, &list.pinned_item_ids).await?;
    let mut pinned_by_id: HashMap<i64, MediaItemRow> = pinned_rows
        .into_iter()
        .filter(|row| {
            row_matches_user_visibility(row, visible_physical_set, access)
                && collection_type_allows(&list.collection_type, &row.r#type)
        })
        .map(|row| (row.id, row))
        .collect();
    let mut out = Vec::new();
    for pinned_id in &list.pinned_item_ids {
        if let Some(row) = pinned_by_id.remove(pinned_id)
            && seen_entity_ids.insert(row.entity_id)
            && seen_local_ids.insert(row.id)
        {
            out.push(ChartEntry::Local(Box::new(row)));
        }
    }
    Ok(out)
}

async fn assemble_chart_entries(
    state: &ApiState,
    list: &ExternalListRow,
    access: &UserAccessContext,
    check_target_library_acl: bool,
) -> AppResult<Vec<ChartEntry>> {
    if check_target_library_acl
        && let Some(target_lib_id) = list.target_library_id
        && !access.visible_library_ids.contains(&target_lib_id)
    {
        return Ok(Vec::new());
    }

    let visible_physical_ids = resolve_visible_physical_library_ids(state, list, access).await?;
    let visible_physical_set: HashSet<i64> = visible_physical_ids.iter().copied().collect();

    let mut seen_local_ids = HashSet::new();
    let mut seen_entity_ids = HashSet::new();
    let mut entries = collect_pinned_entries(
        state,
        list,
        &visible_physical_ids,
        &visible_physical_set,
        access,
        &mut seen_local_ids,
        &mut seen_entity_ids,
    )
    .await?;

    let items = emby_db::repo::external_lists::list_items(&state.db, list.id).await?;
    let matches = if visible_physical_ids.is_empty() || items.is_empty() {
        HashMap::new()
    } else {
        emby_db::repo::external_lists::match_items_to_local_versions(
            &state.db,
            list.id,
            &visible_physical_ids,
            access.visibility_policy(),
        )
        .await?
    };

    let mut matched_version_ids: Vec<i64> = matches.values().copied().collect();
    matched_version_ids.sort_unstable();
    matched_version_ids.dedup();
    let local_by_id: HashMap<i64, MediaItemRow> = if matched_version_ids.is_empty() {
        HashMap::new()
    } else {
        emby_db::repo::items::get_by_ids(&state.db, &matched_version_ids)
            .await?
            .into_iter()
            .filter(|row| row_matches_user_visibility(row, &visible_physical_set, access))
            .map(|row| (row.id, row))
            .collect()
    };

    for item in items {
        let item_type = canonical_external_media_type(&item.media_type);
        if !collection_type_allows(&list.collection_type, item_type) {
            continue;
        }
        if let Some(row) = matches
            .get(&item.id)
            .and_then(|version_id| local_by_id.get(version_id))
        {
            if seen_entity_ids.insert(row.entity_id) && seen_local_ids.insert(row.id) {
                entries.push(ChartEntry::Local(Box::new(row.clone())));
            }
            continue;
        }
        if list.show_missing_items {
            entries.push(ChartEntry::Virtual(Box::new(item)));
        }
    }

    if let Some(cap) = list.max_items.filter(|&n| n > 0) {
        entries.truncate(cap as usize);
    }
    Ok(entries)
}

pub(crate) async fn resolve_external_list_for_library(
    state: &ApiState,
    library_id: i64,
    external_list_id: Option<i64>,
) -> AppResult<Option<ExternalListRow>> {
    if let Some(list_id) = external_list_id
        && let Some(row) = emby_db::repo::external_lists::get_by_id(&state.db, list_id).await?
    {
        return Ok(Some(row));
    }
    emby_db::repo::external_lists::get_by_target_library_id(&state.db, library_id).await
}

pub(crate) async fn external_list_visible_count(
    state: &ApiState,
    list: &ExternalListRow,
    access: &UserAccessContext,
    check_target_library_acl: bool,
) -> AppResult<i64> {
    let entries = assemble_chart_entries(state, list, access, check_target_library_acl).await?;
    Ok(entries.len() as i64)
}

pub(crate) async fn external_list_visible_count_for_library(
    state: &ApiState,
    library_id: i64,
    external_list_id: Option<i64>,
    access: &UserAccessContext,
) -> AppResult<i64> {
    let Some(list) = resolve_external_list_for_library(state, library_id, external_list_id).await?
    else {
        return Ok(0);
    };
    external_list_visible_count(state, &list, access, true).await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn evaluate_external_list_for_library(
    state: &ApiState,
    library_id: i64,
    external_list_id: Option<i64>,
    access: &UserAccessContext,
    user_id: Uuid,
    filters: &ExternalListEvalFilters<'_>,
    options: ItemListOptions<'_>,
) -> AppResult<(Vec<Value>, i32)> {
    let Some(list) = resolve_external_list_for_library(state, library_id, external_list_id).await?
    else {
        return Ok((Vec::new(), 0));
    };
    evaluate_external_list_page(state, &list, access, user_id, filters, options, true).await
}

fn entry_matches_search(entry: &ChartEntry, needle_lower: &str, enable_chinese: bool) -> bool {
    let (name, original_title): (&str, Option<&str>) = match entry {
        ChartEntry::Local(row) => (row.name.as_str(), row.original_title.as_deref()),
        ChartEntry::Virtual(item) => (item.title.as_str(), item.original_title.as_deref()),
    };
    if name.to_lowercase().contains(needle_lower)
        || original_title.is_some_and(|orig| orig.to_lowercase().contains(needle_lower))
    {
        return true;
    }
    enable_chinese
        && emby_core::chinese::matches_chinese_search(&[Some(name), original_title], needle_lower)
}

fn entry_matches_static_filters(
    entry: &ChartEntry,
    filters: &ExternalListEvalFilters<'_>,
    search_needle: Option<&str>,
    enable_chinese: bool,
) -> bool {
    let (id, item_type, is_folder, year) = match entry {
        ChartEntry::Local(row) => (
            row.id,
            row.r#type.as_str(),
            row.is_folder,
            row.production_year,
        ),
        ChartEntry::Virtual(item) => {
            let kind = canonical_external_media_type(&item.media_type);
            (item.id, kind, kind == "Series", item.production_year)
        }
    };
    if filters.exclude_ids.contains(&id) {
        return false;
    }
    if !filters.include_item_types.is_empty()
        && !filters
            .include_item_types
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(item_type))
    {
        return false;
    }
    if filters
        .exclude_item_types
        .iter()
        .any(|excluded| excluded.eq_ignore_ascii_case(item_type))
    {
        return false;
    }
    if filters.is_folder.is_some_and(|wanted| is_folder != wanted) {
        return false;
    }
    if filters
        .years
        .as_deref()
        .is_some_and(|years| !years.is_empty() && !year.is_some_and(|y| years.contains(&y)))
    {
        return false;
    }
    search_needle.is_none_or(|needle| entry_matches_search(entry, needle, enable_chinese))
}

async fn filter_entries_by_user_state(
    state: &ApiState,
    user_id: Uuid,
    filters: &ExternalListEvalFilters<'_>,
    entries: &mut Vec<ChartEntry>,
) -> AppResult<()> {
    if filters.is_played.is_none() && filters.is_favorite.is_none() {
        return Ok(());
    }
    let mut local_ids: Vec<i64> = entries
        .iter()
        .filter_map(|entry| match entry {
            ChartEntry::Local(row) => Some(row.id),
            ChartEntry::Virtual(_) => None,
        })
        .collect();
    local_ids.sort_unstable();
    local_ids.dedup();
    let user_data = if local_ids.is_empty() {
        HashMap::new()
    } else {
        emby_db::repo::playstate::get_for_user_and_ids(&state.db, user_id, &local_ids).await?
    };
    entries.retain(|entry| {
        let (played, is_favorite) = match entry {
            ChartEntry::Local(row) => user_data
                .get(&row.id)
                .map(|ud| (ud.played, ud.is_favorite))
                .unwrap_or((false, false)),
            ChartEntry::Virtual(_) => (false, false),
        };
        filters.is_played.is_none_or(|wanted| played == wanted)
            && filters
                .is_favorite
                .is_none_or(|wanted| is_favorite == wanted)
    });
    Ok(())
}

async fn project_chart_page(
    state: &ApiState,
    user_id: Uuid,
    page_entries: Vec<ChartEntry>,
    options: ItemListOptions<'_>,
) -> AppResult<Vec<Value>> {
    let mut local_indices = Vec::new();
    let mut local_rows = Vec::new();
    for (idx, entry) in page_entries.iter().enumerate() {
        if let ChartEntry::Local(row) = entry {
            local_indices.push(idx);
            local_rows.push(row.as_ref().clone());
        }
    }

    let projected_locals = if local_rows.is_empty() {
        Vec::new()
    } else {
        finalize_inline_rows(state, local_rows, user_id, options).await?
    };

    let mut slots: Vec<Option<Value>> = vec![None; page_entries.len()];
    for (slot_idx, value) in local_indices.into_iter().zip(projected_locals) {
        slots[slot_idx] = Some(value);
    }

    let server_id = state.config.server_id.as_str();
    let include_user_data = options.enable_user_data != Some(false);
    for (slot_idx, entry) in page_entries.into_iter().enumerate() {
        if let ChartEntry::Virtual(item) = entry {
            let mut value =
                build_virtual_external_item_json(server_id, &item, false, include_user_data);
            apply_image_options_to_values(
                std::slice::from_mut(&mut value),
                options.enable_images,
                options.enable_image_types,
                options.image_type_limit,
            );
            slots[slot_idx] = Some(value);
        }
    }

    Ok(slots.into_iter().flatten().collect())
}

pub(crate) async fn evaluate_external_list_page(
    state: &ApiState,
    list: &ExternalListRow,
    access: &UserAccessContext,
    user_id: Uuid,
    filters: &ExternalListEvalFilters<'_>,
    options: ItemListOptions<'_>,
    check_target_library_acl: bool,
) -> AppResult<(Vec<Value>, i32)> {
    let mut entries = assemble_chart_entries(state, list, access, check_target_library_acl).await?;
    if entries.is_empty() {
        return Ok((Vec::new(), 0));
    }

    let search_needle = filters
        .search_term
        .map(str::trim)
        .filter(|term| !term.is_empty())
        .map(str::to_lowercase);
    let enable_chinese = if search_needle.is_some() {
        state.search_sort_flags().await.enable_chinese_search
    } else {
        false
    };

    entries.retain(|entry| {
        entry_matches_static_filters(entry, filters, search_needle.as_deref(), enable_chinese)
    });
    filter_entries_by_user_state(state, user_id, filters, &mut entries).await?;

    let total = i32::try_from(entries.len()).unwrap_or(i32::MAX);
    let start = filters.start_index.max(0) as usize;
    let take = filters
        .limit
        .map(|limit| limit.max(0) as usize)
        .unwrap_or_else(|| entries.len().saturating_sub(start));
    let page_entries: Vec<ChartEntry> = entries.into_iter().skip(start).take(take).collect();
    if page_entries.is_empty() {
        return Ok((Vec::new(), total));
    }

    let items = project_chart_page(state, user_id, page_entries, options).await?;
    Ok((items, total))
}

fn extract_genre_strings(genres: &Value) -> Vec<String> {
    genres
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|value| {
                    value
                        .as_str()
                        .or_else(|| value.get("Name").and_then(Value::as_str))
                        .or_else(|| value.get("name").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn build_virtual_external_item_json(
    server_id: &str,
    item: &ExternalListItemRow,
    is_detail: bool,
    include_user_data: bool,
) -> Value {
    let media_type = canonical_external_media_type(&item.media_type);
    let is_folder = media_type == "Series";
    let mut provider_ids = Map::new();
    let mut external_urls = Vec::new();
    if let Some(tmdb) = item
        .tmdb_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        provider_ids.insert("Tmdb".into(), Value::String(tmdb.to_owned()));
        let tmdb_path = if media_type == "Series" {
            "tv"
        } else {
            "movie"
        };
        external_urls.push(json!({
            "Name": "TheMovieDb",
            "Url": format!("https://www.themoviedb.org/{tmdb_path}/{tmdb}"),
        }));
    }
    if let Some(imdb) = item
        .imdb_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        provider_ids.insert("Imdb".into(), Value::String(imdb.to_owned()));
        external_urls.push(json!({
            "Name": "IMDb",
            "Url": format!("https://www.imdb.com/title/{imdb}"),
        }));
    }

    let mut image_tags = Map::new();
    let has_poster = if let Some(poster) = item
        .poster_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        image_tags.insert(
            "Primary".into(),
            Value::String(external_item_primary_image_tag(item.id, poster)),
        );
        true
    } else {
        false
    };

    let backdrop_tags: Vec<Value> = item
        .backdrop_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|backdrop| Value::String(external_item_backdrop_image_tag(item.id, backdrop)))
        .into_iter()
        .collect();

    let genres = extract_genre_strings(&item.genres);

    let mut obj = Map::new();
    obj.insert("Name".into(), json!(item.title));
    if let Some(orig) = item
        .original_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        obj.insert("OriginalTitle".into(), json!(orig));
    }
    obj.insert("ServerId".into(), json!(server_id));
    obj.insert("Id".into(), json!(item.id.to_string()));
    obj.insert("Type".into(), json!(media_type));
    obj.insert("IsFolder".into(), json!(is_folder));
    obj.insert("LocationType".into(), json!("Virtual"));
    if media_type == "Movie" {
        obj.insert("MediaType".into(), json!("Video"));
    }
    obj.insert("MediaSources".into(), json!([]));
    obj.insert("CanDownload".into(), json!(false));
    obj.insert("CanDelete".into(), json!(false));
    obj.insert("PlayAccess".into(), json!("None"));
    obj.insert("ProviderIds".into(), Value::Object(provider_ids));
    if let Some(year) = item.production_year {
        obj.insert("ProductionYear".into(), json!(year));
    }
    if let Some(rating) = item.community_rating {
        obj.insert("CommunityRating".into(), json!(rating));
    }
    if let Some(overview) = item
        .overview
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        obj.insert("Overview".into(), json!(overview));
    }
    obj.insert("Genres".into(), json!(genres));
    obj.insert("ImageTags".into(), Value::Object(image_tags));
    obj.insert("BackdropImageTags".into(), Value::Array(backdrop_tags));
    if has_poster {
        obj.insert("PrimaryImageAspectRatio".into(), json!(2.0 / 3.0));
    }
    if include_user_data {
        obj.insert("UserData".into(), default_user_data_json());
    }

    if is_detail {
        attach_virtual_detail_fields(&mut obj, item, &genres, external_urls);
    }

    Value::Object(obj)
}

fn attach_virtual_detail_fields(
    obj: &mut Map<String, Value>,
    item: &ExternalListItemRow,
    genres: &[String],
    external_urls: Vec<Value>,
) {
    let genre_items: Vec<Value> = genres
        .iter()
        .map(|name| {
            json!({
                "Name": name,
                "Id": stable_tag(&format!("genre:{name}")),
            })
        })
        .collect();
    obj.insert(
        "Etag".into(),
        json!(stable_tag(&format!(
            "ext-item:{}:{}",
            item.id, item.updated_at
        ))),
    );
    obj.insert("DateCreated".into(), json!(emby_date(item.updated_at)));
    obj.insert("DateModified".into(), json!(emby_date(item.updated_at)));
    obj.insert("SortName".into(), json!(item.title));
    obj.insert("ForcedSortName".into(), json!(item.title));
    obj.insert("ExternalUrls".into(), Value::Array(external_urls));
    obj.insert("GenreItems".into(), Value::Array(genre_items));
    obj.insert("MediaStreams".into(), json!([]));
    obj.insert("People".into(), json!([]));
    obj.insert("Studios".into(), json!([]));
    obj.insert("Tags".into(), json!([]));
    obj.insert("TagItems".into(), json!([]));
    obj.insert("Taglines".into(), json!([]));
    obj.insert("RemoteTrailers".into(), json!([]));
    obj.insert("Chapters".into(), json!([]));
    obj.insert("ProductionLocations".into(), json!([]));
    obj.insert("LockedFields".into(), json!([]));
    obj.insert("LockData".into(), json!(false));
    obj.insert("SupportsSync".into(), json!(false));
    obj.insert("LocalTrailerCount".into(), json!(0));
    obj.insert("PartCount".into(), json!(0));
    obj.insert("DisplayPreferencesId".into(), json!(item.id.to_string()));
    obj.insert("PresentationUniqueKey".into(), json!(item.id.to_string()));
}

pub(crate) async fn virtual_item_detail_json(
    state: &ApiState,
    user_id: Uuid,
    item_id: i64,
) -> AppResult<Option<Value>> {
    let Some((item, list)) =
        emby_db::repo::external_lists::get_item_by_id(&state.db, item_id).await?
    else {
        return Ok(None);
    };
    if let Some(target_lib_id) = list.target_library_id
        && !can_access_library(state, user_id, target_lib_id).await?
    {
        return Ok(None);
    }
    Ok(Some(build_virtual_external_item_json(
        &state.config.server_id,
        &item,
        true,
        true,
    )))
}
