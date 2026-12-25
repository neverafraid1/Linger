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

    let mut created_lib_id: Option<i64> = None;
    let mut created_col_id: Option<i64> = None;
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
                created_lib_id = Some(lib_id);
                emby_db::repo::external_lists::set_targets(&state.db, list_id, Some(lib_id), None)
                    .await?;
            }
            ExternalListOutputModeDto::Collection => {
                let col_id =
                    emby_db::repo::collections::insert(&state.db, &input.name, None, false).await?;
                created_col_id = Some(col_id);
                emby_db::repo::external_lists::set_targets(&state.db, list_id, None, Some(col_id))
                    .await?;
            }
        }
        Ok(())
    }
    .await;

    if let Err(error) = target_result {
        let _ = emby_db::repo::external_lists::delete(&state.db, list_id).await;
        if let Some(lib_id) = created_lib_id {
            let _ = emby_db::repo::libraries::delete(&state.db, lib_id).await;
            state.invalidate_media_resource_kind(lib_id);
        }
        if let Some(col_id) = created_col_id {
            let _ = emby_db::repo::collections::delete(&state.db, col_id).await;
            state.invalidate_media_resource_kind(col_id);
        }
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

    let needs_local_resync = existing.output_mode == "collection"
        || existing.pinned_item_ids != input.pinned_item_ids
        || existing.source_library_ids != input.source_library_ids
        || existing.max_items != input.max_items
        || existing.collection_type != input.collection_type;
    if needs_local_resync {
        emby_app::external_lists::refresh_local_matches_and_collection_locked(
            &state.inner,
            list_id,
            &sync_guard,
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
    let _sync_guard = emby_app::external_lists::lock_external_list_sync(list_id).await;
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
    pub genres: Vec<String>,
    pub studios: Vec<String>,
    pub tags: Vec<String>,
    pub exclude_tags: Vec<String>,
    pub min_community_rating: Option<f32>,
    pub ids: Option<Vec<i64>>,
    pub name_starts_with: Option<&'a str>,
    pub name_starts_with_or_greater: Option<&'a str>,
    pub name_less_than: Option<&'a str>,
    pub sort_by: Option<&'a str>,
    pub sort_order: Option<&'a str>,
    pub is_played: Option<bool>,
    pub is_favorite: Option<bool>,
    pub is_resumable: Option<bool>,
    pub is_folder: Option<bool>,
    pub exclude_ids: Vec<i64>,
    pub local_only: bool,
    pub start_index: i64,
    pub limit: Option<i64>,
}

/// Shared authorization check for collection-mode external lists, matching
/// `collections::browse_page` visibility semantics so restricted users with
/// zero visible items / libraries cannot enumerate hidden collection charts.
pub(crate) async fn can_access_external_list_collection(
    state: &ApiState,
    user_id: Uuid,
    is_admin: bool,
    list: &ExternalListRow,
    access: &UserAccessContext,
) -> AppResult<bool> {
    let Some(col_id) = list.target_collection_id else {
        return Ok(false);
    };
    let Some(collection) = emby_db::repo::collections::get_by_id(&state.db, col_id).await? else {
        return Ok(false);
    };
    if is_admin || access.is_admin {
        return Ok(true);
    }
    if collection.user_id.is_some() && collection.user_id != Some(user_id) {
        return Ok(false);
    }
    let visible_physical = resolve_visible_physical_library_ids(state, list, access).await?;
    if visible_physical.is_empty() {
        return Ok(false);
    }
    let page = emby_db::repo::collections::browse_page(
        &state.db,
        &emby_db::repo::collections::CollectionBrowseQuery {
            viewer_user_id: user_id,
            is_admin: false,
            visible_library_ids: &access.visible_library_ids,
            policy: access.visibility_policy(),
            collection_ids: &[col_id],
            requested_item_ids: &[],
            exclude_tokens: &[],
            include_user_data: false,
            is_favorite: None,
            search_term: None,
            enable_chinese_search: false,
            enable_pinyin_sort: false,
            name_starts_with: None,
            name_starts_with_or_greater: None,
            name_less_than: None,
            sort_by: None,
            sort_order: None,
            start_index: 0,
            limit: Some(0),
        },
    )
    .await?;
    Ok(page.total_count > 0)
}

/// Single authoritative ACL gate for external-list virtual item detail reads
/// and proxied poster/backdrop serving.
pub(crate) async fn can_access_external_list_virtual_item(
    state: &ApiState,
    user_id: Uuid,
    is_admin: bool,
    list: &ExternalListRow,
) -> AppResult<bool> {
    if !list.show_missing_items {
        return Ok(false);
    }
    match list.output_mode.as_str() {
        "virtual_library" => {
            let Some(lib_id) = list.target_library_id else {
                return Ok(false);
            };
            can_access_library(state, user_id, lib_id).await
        }
        "collection" => {
            let access = UserAccessContext::load(state, user_id).await?;
            can_access_external_list_collection(state, user_id, is_admin, list, &access).await
        }
        _ => Ok(false),
    }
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

struct ExternalListVisibleSummary {
    total_entries: i64,
    matched_local_targets: Vec<(i64, i64, &'static str)>,
}

/// Lightweight chart evaluation that computes visible count and matched local
/// `(entity_id, version_id, canonical_type)` targets WITHOUT hydrating full
/// `MediaItemRow` JSONB rows.
async fn summarize_external_list_visible_targets(
    state: &ApiState,
    list: &ExternalListRow,
    access: &UserAccessContext,
    check_target_library_acl: bool,
) -> AppResult<ExternalListVisibleSummary> {
    if check_target_library_acl
        && let Some(target_lib_id) = list.target_library_id
        && !access.visible_library_ids.contains(&target_lib_id)
    {
        return Ok(ExternalListVisibleSummary {
            total_entries: 0,
            matched_local_targets: Vec::new(),
        });
    }

    let visible_physical_ids = resolve_visible_physical_library_ids(state, list, access).await?;
    let policy = access.visibility_policy();

    let mut seen_local_ids = HashSet::new();
    let mut seen_entity_ids = HashSet::new();
    let mut matched_local_targets = Vec::new();
    let mut total_entries = 0usize;
    let cap = list.max_items.filter(|&n| n > 0).map(|n| n as usize);

    let pinned_targets = emby_db::repo::external_lists::filter_visible_pinned_targets(
        &state.db,
        &list.pinned_item_ids,
        &visible_physical_ids,
        &list.collection_type,
        policy,
    )
    .await?;
    for target in pinned_targets {
        if cap.is_some_and(|limit| total_entries >= limit) {
            break;
        }
        if seen_entity_ids.insert(target.entity_id) && seen_local_ids.insert(target.version_id) {
            let item_type = canonical_external_media_type(&target.media_type);
            matched_local_targets.push((target.entity_id, target.version_id, item_type));
            total_entries += 1;
        }
    }

    let stubs = emby_db::repo::external_lists::list_item_stubs(&state.db, list.id).await?;
    let matches = if visible_physical_ids.is_empty() || stubs.is_empty() {
        HashMap::new()
    } else {
        emby_db::repo::external_lists::match_items_to_local_targets(
            &state.db,
            list.id,
            &visible_physical_ids,
            policy,
        )
        .await?
    };

    for stub in stubs {
        if cap.is_some_and(|limit| total_entries >= limit) {
            break;
        }
        let item_type = canonical_external_media_type(&stub.media_type);
        if !collection_type_allows(&list.collection_type, item_type) {
            continue;
        }
        if let Some(&target) = matches.get(&stub.id) {
            if seen_entity_ids.insert(target.entity_id) && seen_local_ids.insert(target.version_id)
            {
                matched_local_targets.push((target.entity_id, target.version_id, item_type));
                total_entries += 1;
            }
            continue;
        }
        if list.show_missing_items {
            total_entries += 1;
        }
    }

    Ok(ExternalListVisibleSummary {
        total_entries: total_entries as i64,
        matched_local_targets,
    })
}

pub(crate) async fn external_list_visible_count(
    state: &ApiState,
    list: &ExternalListRow,
    access: &UserAccessContext,
    check_target_library_acl: bool,
) -> AppResult<i64> {
    let summary =
        summarize_external_list_visible_targets(state, list, access, check_target_library_acl)
            .await?;
    Ok(summary.total_entries)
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

/// Returns `(effective_physical_library_ids, matched_local_targets)` where each
/// target is `(entity_id, primary_version_id)`, optionally filtered to
/// `allowed_lowercase_types`. Used by `/Years`, `/Tags`, `/Genres`, `/Studios`,
/// `/Items/Prefixes`, and `/Shows/NextUp` without hydrating full `MediaItemRow`s.
pub(crate) async fn matched_local_targets_for_library(
    state: &ApiState,
    library_id: i64,
    external_list_id: Option<i64>,
    access: &UserAccessContext,
    allowed_lowercase_types: Option<&[String]>,
) -> AppResult<(Vec<i64>, Vec<(i64, i64)>)> {
    let Some(list) = resolve_external_list_for_library(state, library_id, external_list_id).await?
    else {
        return Ok((Vec::new(), Vec::new()));
    };
    let effective_libs = resolve_visible_physical_library_ids(state, &list, access).await?;
    let summary = summarize_external_list_visible_targets(state, &list, access, true).await?;
    let filtered = summary
        .matched_local_targets
        .into_iter()
        .filter(|&(_, _, item_type)| {
            allowed_lowercase_types.is_none_or(|allowed| {
                allowed
                    .iter()
                    .any(|wanted| wanted.eq_ignore_ascii_case(item_type))
            })
        })
        .map(|(entity_id, version_id, _)| (entity_id, version_id))
        .collect();
    Ok((effective_libs, filtered))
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

fn json_array_contains_any_ci(arr_val: &Value, wanted_lower: &[String]) -> bool {
    arr_val.as_array().is_some_and(|arr| {
        arr.iter().any(|entry| {
            let text = entry
                .as_str()
                .or_else(|| entry.get("Name").and_then(Value::as_str))
                .or_else(|| entry.get("name").and_then(Value::as_str))
                .unwrap_or_default()
                .trim()
                .to_lowercase();
            !text.is_empty() && wanted_lower.iter().any(|w| w == &text)
        })
    })
}

fn json_array_contains_all_ci(arr_val: &Value, wanted_lower: &[String]) -> bool {
    let present: HashSet<String> = arr_val
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let text = entry
                .as_str()
                .or_else(|| entry.get("Name").and_then(Value::as_str))
                .or_else(|| entry.get("name").and_then(Value::as_str))?
                .trim()
                .to_lowercase();
            (!text.is_empty()).then_some(text)
        })
        .collect();
    wanted_lower.iter().all(|w| present.contains(w))
}

fn entry_sort_key(entry: &ChartEntry, enable_pinyin_sort: bool) -> String {
    let (name, sort_name) = match entry {
        ChartEntry::Local(row) => (row.name.as_str(), row.sort_name.as_deref()),
        ChartEntry::Virtual(item) => (item.title.as_str(), None),
    };
    if enable_pinyin_sort {
        emby_core::chinese::pinyin_sort_key(name, sort_name)
    } else {
        sort_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(name)
            .to_lowercase()
    }
}

fn entry_matches_prefix_bounds(
    entry: &ChartEntry,
    filters: &ExternalListEvalFilters<'_>,
    enable_pinyin_sort: bool,
) -> bool {
    let (name, sort_name) = match entry {
        ChartEntry::Local(row) => (row.name.as_str(), row.sort_name.as_deref()),
        ChartEntry::Virtual(item) => (item.title.as_str(), None),
    };
    if let Some(prefix) = filters
        .name_starts_with
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let sort_key = entry_sort_key(entry, enable_pinyin_sort);
        let matched = if enable_pinyin_sort && prefix == "#" {
            !sort_key
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphabetic())
        } else {
            let prefix_lower = prefix.to_lowercase();
            let direct = name.to_lowercase().starts_with(&prefix_lower)
                || sort_name
                    .map(|s| s.to_lowercase().starts_with(&prefix_lower))
                    .unwrap_or(false);
            if direct {
                true
            } else if enable_pinyin_sort && !emby_core::chinese::contains_hanzi(prefix) {
                let norm = emby_core::chinese::pinyin_sort_key(prefix, None);
                !norm.is_empty() && sort_key.starts_with(&norm)
            } else {
                false
            }
        };
        if !matched {
            return false;
        }
    }
    if let Some(bound) = filters
        .name_starts_with_or_greater
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let sort_key = entry_sort_key(entry, enable_pinyin_sort);
        let norm_bound = if enable_pinyin_sort {
            let key = emby_core::chinese::pinyin_sort_key(bound, None);
            if key.is_empty() {
                bound.to_lowercase()
            } else {
                key
            }
        } else {
            bound.to_lowercase()
        };
        if sort_key < norm_bound {
            return false;
        }
    }
    if let Some(bound) = filters
        .name_less_than
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let sort_key = entry_sort_key(entry, enable_pinyin_sort);
        let norm_bound = if enable_pinyin_sort {
            let key = emby_core::chinese::pinyin_sort_key(bound, None);
            if key.is_empty() {
                bound.to_lowercase()
            } else {
                key
            }
        } else {
            bound.to_lowercase()
        };
        if sort_key >= norm_bound {
            return false;
        }
    }
    true
}

struct StaticFilterContext<'a> {
    filters: &'a ExternalListEvalFilters<'a>,
    search_needle: Option<String>,
    enable_chinese: bool,
    enable_pinyin_sort: bool,
    lowered_genres: Vec<String>,
    lowered_studios: Vec<String>,
    lowered_tags: Vec<String>,
    lowered_exclude_tags: Vec<String>,
}

fn entry_matches_static_filters(entry: &ChartEntry, ctx: &StaticFilterContext<'_>) -> bool {
    let filters = ctx.filters;
    if filters.local_only && matches!(entry, ChartEntry::Virtual(_)) {
        return false;
    }
    let (id, item_type, is_folder, year, rating) = match entry {
        ChartEntry::Local(row) => (
            row.id,
            row.r#type.as_str(),
            row.is_folder,
            row.production_year,
            row.community_rating,
        ),
        ChartEntry::Virtual(item) => {
            let kind = canonical_external_media_type(&item.media_type);
            (
                item.id,
                kind,
                kind == "Series",
                item.production_year,
                item.community_rating,
            )
        }
    };
    if let Some(ref wanted_ids) = filters.ids
        && !wanted_ids.contains(&id)
    {
        return false;
    }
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
    if let Some(min_rating) = filters.min_community_rating
        && !rating.is_some_and(|r| r >= min_rating)
    {
        return false;
    }
    if !ctx.lowered_genres.is_empty() {
        let genres_val = match entry {
            ChartEntry::Local(row) => &row.genres,
            ChartEntry::Virtual(item) => &item.genres,
        };
        if !json_array_contains_any_ci(genres_val, &ctx.lowered_genres) {
            return false;
        }
    }
    if !ctx.lowered_studios.is_empty() {
        match entry {
            ChartEntry::Local(row) => {
                if !json_array_contains_any_ci(&row.studios, &ctx.lowered_studios) {
                    return false;
                }
            }
            ChartEntry::Virtual(_) => return false,
        }
    }
    if !ctx.lowered_tags.is_empty() {
        match entry {
            ChartEntry::Local(row) => {
                if !json_array_contains_all_ci(&row.tags, &ctx.lowered_tags) {
                    return false;
                }
            }
            ChartEntry::Virtual(_) => return false,
        }
    }
    if !ctx.lowered_exclude_tags.is_empty()
        && let ChartEntry::Local(row) = entry
        && json_array_contains_any_ci(&row.tags, &ctx.lowered_exclude_tags)
    {
        return false;
    }
    if !entry_matches_prefix_bounds(entry, filters, ctx.enable_pinyin_sort) {
        return false;
    }
    ctx.search_needle
        .as_deref()
        .is_none_or(|needle| entry_matches_search(entry, needle, ctx.enable_chinese))
}

#[derive(Default, Clone, Copy)]
struct EntryUserState {
    played: bool,
    is_favorite: bool,
    is_resumable: bool,
    play_count: i32,
    last_played_ts: Option<i64>,
}

async fn load_entries_user_state(
    state: &ApiState,
    user_id: Uuid,
    access: &UserAccessContext,
    entries: &[ChartEntry],
) -> AppResult<HashMap<i64, EntryUserState>> {
    let mut local_ids: Vec<i64> = Vec::new();
    let mut series_ids: Vec<i64> = Vec::new();
    for entry in entries {
        if let ChartEntry::Local(row) = entry {
            local_ids.push(row.id);
            if row.r#type == "Series" {
                series_ids.push(row.id);
            }
        }
    }
    local_ids.sort_unstable();
    local_ids.dedup();
    series_ids.sort_unstable();
    series_ids.dedup();

    let user_data = if local_ids.is_empty() {
        HashMap::new()
    } else {
        emby_db::repo::playstate::get_for_user_and_ids(&state.db, user_id, &local_ids).await?
    };
    let tv_counts = if series_ids.is_empty() {
        HashMap::new()
    } else {
        emby_db::repo::items::get_tv_folder_counts(
            &state.db,
            &series_ids,
            &[],
            user_id,
            access.visibility_policy(),
        )
        .await?
    };

    let mut out = HashMap::with_capacity(local_ids.len());
    for entry in entries {
        let ChartEntry::Local(row) = entry else {
            continue;
        };
        let ud = user_data.get(&row.id);
        // For Series, derive played state from policy-visible child episodes,
        // matching `push_played_filter` in `emby-db/src/repo/items/query.rs`.
        let played = if row.r#type == "Series" {
            tv_counts
                .get(&row.id)
                .is_some_and(|c| c.series_episode_count > 0 && c.unplayed_item_count == 0)
        } else {
            ud.is_some_and(|d| d.played)
        };
        let is_favorite = ud.is_some_and(|d| d.is_favorite);
        let is_resumable =
            ud.is_some_and(|d| d.playback_position_ticks > 0 && !d.played && !d.hide_from_resume);
        let play_count = ud.map(|d| d.play_count).unwrap_or(0);
        let last_played_ts = ud
            .and_then(|d| d.last_played_date)
            .map(|dt| dt.timestamp_nanos_opt().unwrap_or_default());
        out.insert(
            row.id,
            EntryUserState {
                played,
                is_favorite,
                is_resumable,
                play_count,
                last_played_ts,
            },
        );
    }
    Ok(out)
}

fn filter_entries_by_user_state(
    filters: &ExternalListEvalFilters<'_>,
    user_states: &HashMap<i64, EntryUserState>,
    entries: &mut Vec<ChartEntry>,
) {
    if filters.is_played.is_none()
        && filters.is_favorite.is_none()
        && filters.is_resumable.is_none()
    {
        return;
    }
    entries.retain(|entry| {
        let st = match entry {
            ChartEntry::Local(row) => user_states.get(&row.id).copied().unwrap_or_default(),
            ChartEntry::Virtual(_) => EntryUserState::default(),
        };
        filters.is_played.is_none_or(|wanted| st.played == wanted)
            && filters
                .is_favorite
                .is_none_or(|wanted| st.is_favorite == wanted)
            && filters
                .is_resumable
                .is_none_or(|wanted| st.is_resumable == wanted)
    });
}

fn cmp_opt_nulls_last<T: Ord>(a: Option<T>, b: Option<T>, descending: bool) -> std::cmp::Ordering {
    match (a, b) {
        (Some(x), Some(y)) => {
            if descending {
                y.cmp(&x)
            } else {
                x.cmp(&y)
            }
        }
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

fn cmp_opt_f32_nulls_last(a: Option<f32>, b: Option<f32>, descending: bool) -> std::cmp::Ordering {
    match (a.filter(|v| v.is_finite()), b.filter(|v| v.is_finite())) {
        (Some(x), Some(y)) => {
            let ord = x.total_cmp(&y);
            if descending { ord.reverse() } else { ord }
        }
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

struct IndexedChartEntry {
    orig_idx: usize,
    sort_key: String,
    rand_key: u64,
    entry: ChartEntry,
}

fn entry_premiere_ts(entry: &ChartEntry) -> Option<i64> {
    match entry {
        ChartEntry::Local(r) => r.premiere_date.map(|d| d.timestamp()),
        ChartEntry::Virtual(v) => v
            .production_year
            .and_then(|y| chrono::NaiveDate::from_ymd_opt(y, 1, 1))
            .and_then(|d| d.and_hms_opt(0, 0, 0))
            .map(|dt| dt.and_utc().timestamp()),
    }
}

fn entry_user_state<'a>(
    entry: &ChartEntry,
    user_states: &'a HashMap<i64, EntryUserState>,
) -> Option<&'a EntryUserState> {
    match entry {
        ChartEntry::Local(r) => user_states.get(&r.id),
        ChartEntry::Virtual(_) => None,
    }
}

fn apply_direction(ord: std::cmp::Ordering, desc: bool) -> std::cmp::Ordering {
    if desc { ord.reverse() } else { ord }
}

fn compare_chart_entry_sort_key(
    key: emby_db::repo::items::SortKey,
    desc: bool,
    a: &IndexedChartEntry,
    b: &IndexedChartEntry,
    user_states: &HashMap<i64, EntryUserState>,
) -> std::cmp::Ordering {
    use emby_db::repo::items::SortKey;

    match key {
        SortKey::SortName | SortKey::SeriesSortName | SortKey::SeriesPresentation => {
            apply_direction(a.sort_key.cmp(&b.sort_key), desc)
        }
        SortKey::Name => {
            let name = |entry: &ChartEntry| match entry {
                ChartEntry::Local(r) => r.name.to_lowercase(),
                ChartEntry::Virtual(v) => v.title.to_lowercase(),
            };
            apply_direction(name(&a.entry).cmp(&name(&b.entry)), desc)
        }
        SortKey::ProductionYear => {
            let year = |entry: &ChartEntry| match entry {
                ChartEntry::Local(r) => r.production_year,
                ChartEntry::Virtual(v) => v.production_year,
            };
            cmp_opt_nulls_last(year(&a.entry), year(&b.entry), desc)
        }
        SortKey::CommunityRating | SortKey::CriticRating => {
            let rating = |entry: &ChartEntry| match entry {
                ChartEntry::Local(r) => r.community_rating,
                ChartEntry::Virtual(v) => v.community_rating,
            };
            cmp_opt_f32_nulls_last(rating(&a.entry), rating(&b.entry), desc)
        }
        SortKey::PremiereDate => cmp_opt_nulls_last(
            entry_premiere_ts(&a.entry),
            entry_premiere_ts(&b.entry),
            desc,
        ),
        SortKey::DateCreated | SortKey::DateLastContentAdded => {
            let created = |entry: &ChartEntry| match entry {
                ChartEntry::Local(r) => r.date_created.timestamp_nanos_opt(),
                ChartEntry::Virtual(v) => v.updated_at.timestamp_nanos_opt(),
            };
            cmp_opt_nulls_last(created(&a.entry), created(&b.entry), desc)
        }
        SortKey::DateModified => {
            let modified = |entry: &ChartEntry| match entry {
                ChartEntry::Local(r) => r.date_modified.and_then(|d| d.timestamp_nanos_opt()),
                ChartEntry::Virtual(v) => v.updated_at.timestamp_nanos_opt(),
            };
            cmp_opt_nulls_last(modified(&a.entry), modified(&b.entry), desc)
        }
        SortKey::Runtime => {
            let runtime = |entry: &ChartEntry| match entry {
                ChartEntry::Local(r) => r.media_source_run_time_ticks.or(r.run_time_ticks),
                ChartEntry::Virtual(_) => None,
            };
            cmp_opt_nulls_last(runtime(&a.entry), runtime(&b.entry), desc)
        }
        SortKey::OfficialRating => {
            let rating = |entry: &ChartEntry| match entry {
                ChartEntry::Local(r) => Some(emby_db::repo::items::parental_rating_value(
                    r.official_rating.as_deref(),
                )),
                ChartEntry::Virtual(_) => None,
            };
            cmp_opt_nulls_last(rating(&a.entry), rating(&b.entry), desc)
        }
        SortKey::IsFolder => {
            let folder = |entry: &ChartEntry| match entry {
                ChartEntry::Local(r) => r.is_folder,
                ChartEntry::Virtual(v) => canonical_external_media_type(&v.media_type) == "Series",
            };
            apply_direction(folder(&a.entry).cmp(&folder(&b.entry)), desc)
        }
        SortKey::IndexNumber => {
            let idx = |entry: &ChartEntry| match entry {
                ChartEntry::Local(r) => r.index_number,
                ChartEntry::Virtual(v) => Some(v.position),
            };
            cmp_opt_nulls_last(idx(&a.entry), idx(&b.entry), desc)
        }
        SortKey::ParentIndexNumber => {
            let pidx = |entry: &ChartEntry| match entry {
                ChartEntry::Local(r) => r.parent_index_number,
                ChartEntry::Virtual(_) => None,
            };
            cmp_opt_nulls_last(pidx(&a.entry), pidx(&b.entry), desc)
        }
        SortKey::DatePlayed => cmp_opt_nulls_last(
            entry_user_state(&a.entry, user_states).and_then(|s| s.last_played_ts),
            entry_user_state(&b.entry, user_states).and_then(|s| s.last_played_ts),
            desc,
        ),
        SortKey::PlayCount => {
            let ca = entry_user_state(&a.entry, user_states).map_or(0, |s| s.play_count);
            let cb = entry_user_state(&b.entry, user_states).map_or(0, |s| s.play_count);
            apply_direction(ca.cmp(&cb), desc)
        }
        SortKey::IsPlayed => {
            let pa = entry_user_state(&a.entry, user_states).is_some_and(|s| s.played);
            let pb = entry_user_state(&b.entry, user_states).is_some_and(|s| s.played);
            apply_direction(pa.cmp(&pb), desc)
        }
        SortKey::IsFavoriteOrLiked => {
            let fa = entry_user_state(&a.entry, user_states).is_some_and(|s| s.is_favorite);
            let fb = entry_user_state(&b.entry, user_states).is_some_and(|s| s.is_favorite);
            apply_direction(fa.cmp(&fb), desc)
        }
        SortKey::Random => a.rand_key.cmp(&b.rand_key),
    }
}

fn sort_chart_entries(
    entries: &mut Vec<ChartEntry>,
    sort_spec: &emby_db::repo::items::SortSpec,
    user_states: &HashMap<i64, EntryUserState>,
    enable_pinyin_sort: bool,
) {
    let mut indexed: Vec<IndexedChartEntry> = entries
        .drain(..)
        .enumerate()
        .map(|(orig_idx, entry)| {
            let sort_key = entry_sort_key(&entry, enable_pinyin_sort);
            let rand_key = if sort_spec.has_random() {
                let id = match &entry {
                    ChartEntry::Local(r) => r.id,
                    ChartEntry::Virtual(v) => v.id,
                };
                // Mix per-request timestamp nanos + id for non-trivial shuffle without external RNG dep
                let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default() as u64;
                (id as u64)
                    .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                    .wrapping_add(nanos ^ (orig_idx as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9))
            } else {
                0
            };
            IndexedChartEntry {
                orig_idx,
                sort_key,
                rand_key,
                entry,
            }
        })
        .collect();

    indexed.sort_by(|a, b| {
        for clause in &sort_spec.clauses {
            let ord = compare_chart_entry_sort_key(
                clause.key,
                clause.direction.is_descending(),
                a,
                b,
                user_states,
            );
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        a.orig_idx.cmp(&b.orig_idx)
    });

    entries.extend(indexed.into_iter().map(|item| item.entry));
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
    let has_explicit_sort = filters.sort_by.is_some_and(|s| !s.trim().is_empty());
    let needs_flags = search_needle.is_some()
        || has_explicit_sort
        || filters.name_starts_with.is_some()
        || filters.name_starts_with_or_greater.is_some()
        || filters.name_less_than.is_some();
    let (enable_chinese, enable_pinyin_sort) = if needs_flags {
        let flags = state.search_sort_flags().await;
        (flags.enable_chinese_search, flags.enable_pinyin_sort)
    } else {
        (false, false)
    };

    let lowered_genres: Vec<String> = filters
        .genres
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let lowered_studios: Vec<String> = filters
        .studios
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let lowered_tags: Vec<String> = filters
        .tags
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let lowered_exclude_tags: Vec<String> = filters
        .exclude_tags
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let filter_ctx = StaticFilterContext {
        filters,
        search_needle,
        enable_chinese,
        enable_pinyin_sort,
        lowered_genres,
        lowered_studios,
        lowered_tags,
        lowered_exclude_tags,
    };
    entries.retain(|entry| entry_matches_static_filters(entry, &filter_ctx));

    let explicit_sort_spec = has_explicit_sort
        .then(|| emby_db::repo::items::SortSpec::parse(filters.sort_by, filters.sort_order));
    let needs_user_state = filters.is_played.is_some()
        || filters.is_favorite.is_some()
        || filters.is_resumable.is_some()
        || explicit_sort_spec
            .as_ref()
            .is_some_and(|spec| spec.needs_user_data());
    let user_states = if needs_user_state {
        load_entries_user_state(state, user_id, access, &entries).await?
    } else {
        HashMap::new()
    };
    filter_entries_by_user_state(filters, &user_states, &mut entries);

    if let Some(ref sort_spec) = explicit_sort_spec {
        sort_chart_entries(&mut entries, sort_spec, &user_states, enable_pinyin_sort);
    }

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
                "Id": emby_app::item_dto::stable_numeric_id(&format!("genre:{name}")),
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
    is_admin: bool,
    item_id: i64,
) -> AppResult<Option<Value>> {
    let Some((item, list)) =
        emby_db::repo::external_lists::get_item_by_id(&state.db, item_id).await?
    else {
        return Ok(None);
    };
    if !can_access_external_list_virtual_item(state, user_id, is_admin, &list).await? {
        return Ok(None);
    }
    Ok(Some(build_virtual_external_item_json(
        &state.config.server_id,
        &item,
        true,
        true,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_detail_genre_items_emit_numeric_i64_ids_matching_name_long_id_pair() {
        let item = ExternalListItemRow {
            id: 900_001,
            list_id: 7,
            position: 1,
            media_type: "Movie".into(),
            title: "Inception".into(),
            original_title: None,
            production_year: Some(2010),
            overview: Some("Dream heist".into()),
            community_rating: Some(8.8),
            tmdb_id: Some("27205".into()),
            imdb_id: Some("tt1375666".into()),
            poster_url: None,
            backdrop_url: None,
            genres: json!(["Sci-Fi", "Action"]),
            updated_at: chrono::Utc::now(),
        };

        let detail = build_virtual_external_item_json("srv-1", &item, true, true);
        let genre_items = detail["GenreItems"]
            .as_array()
            .expect("GenreItems must be an array");
        assert_eq!(genre_items.len(), 2);
        assert_eq!(genre_items[0]["Name"], json!("Sci-Fi"));
        assert_eq!(
            genre_items[0]["Id"].as_i64(),
            Some(emby_app::item_dto::stable_numeric_id("genre:Sci-Fi"))
        );
        assert_eq!(genre_items[1]["Name"], json!("Action"));
        assert_eq!(
            genre_items[1]["Id"].as_i64(),
            Some(emby_app::item_dto::stable_numeric_id("genre:Action"))
        );
    }
}
