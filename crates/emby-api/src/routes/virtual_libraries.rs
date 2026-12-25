//! Admin CRUD, preview, templates, and shared query evaluation for dynamic
//! virtual smart libraries (`/Linlang/VirtualLibraries/*`).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use axum::{
    Json, Router,
    extract::{Extension, Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post, put},
};
use emby_core::{
    concurrency::KeyedAsyncLocks,
    error::{AppError, AppResult},
    state::MediaResourceKind,
    virtual_library::{
        VirtualHdrFilter, VirtualLibraryConfig, VirtualLibraryMode, VirtualRandomPickEvery,
        VirtualResolutionFilter, VirtualWatchedFilter, builtin_templates,
    },
};
use emby_db::{
    models::{LibraryRow, SmartCollectionRow},
    repo::items::{ItemQuery, VirtualLibraryQuery},
};
use emby_dto::admin::{
    SmartCollectionSyncResponse, UpsertVirtualLibraryRequest, VirtualHdrFilterDto,
    VirtualLibraryConfigDto, VirtualLibraryDto, VirtualLibraryListResponse, VirtualLibraryModeDto,
    VirtualLibraryPreviewItem, VirtualLibraryPreviewRequest, VirtualLibraryPreviewResponse,
    VirtualLibraryTemplateDto, VirtualLibraryTemplatesResponse, VirtualOutputModeDto,
    VirtualRandomPickEveryDto, VirtualResolutionFilterDto, VirtualWatchedFilterDto,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::middleware::auth::AuthenticatedUser;
use crate::resource_ids::{parse_media_id, parse_optional_parent_id};
use crate::routes::access::{UserAccessContext, require_admin};
use crate::routes::images::library_primary_image_tags;
use crate::routes::library::emby_date;
use crate::state::ApiState;

const TICKS_PER_MINUTE: i64 = 600_000_000;
const UHD_4K_MIN_WIDTH: i32 = 3800;
const HD_MIN_WIDTH: i32 = 1280;
const DEFAULT_PREVIEW_LIMIT: i64 = 24;
const MAX_PREVIEW_LIMIT: i64 = 100;
const DEFAULT_SMART_COLLECTION_MAX_ITEMS: i64 = 200;
const MAX_SMART_COLLECTION_MAX_ITEMS: i64 = 500;
const SMART_COLLECTION_GLOBAL_RULE_ERROR: &str = "智能合集（BoxSet）为全局共享合集，不支持绑定单用户观看状态或猜你喜欢模式；请改用「虚拟媒体库」或将观看状态设为「不限」";

static SMART_COLLECTION_SYNC_LOCKS: OnceLock<KeyedAsyncLocks<i64>> = OnceLock::new();

async fn lock_smart_collection_sync(collection_id: i64) -> tokio::sync::OwnedMutexGuard<()> {
    SMART_COLLECTION_SYNC_LOCKS
        .get_or_init(KeyedAsyncLocks::default)
        .lock_for(collection_id)
        .lock_owned()
        .await
}

pub fn router() -> Router<ApiState> {
    Router::new()
        .route(
            "/Linlang/VirtualLibraries",
            get(list_virtual_libraries).post(create_virtual_library),
        )
        .route(
            "/Linlang/VirtualLibraries/Preview",
            post(preview_virtual_library),
        )
        .route(
            "/Linlang/VirtualLibraries/Templates",
            get(get_virtual_library_templates),
        )
        .route(
            "/Linlang/VirtualLibraries/{id}",
            put(update_virtual_library).delete(delete_virtual_library),
        )
        .route(
            "/Linlang/VirtualLibraries/{id}/Sync",
            post(sync_smart_collection_handler),
        )
}

pub(crate) fn config_to_dto(config: &VirtualLibraryConfig) -> VirtualLibraryConfigDto {
    VirtualLibraryConfigDto {
        mode: match config.mode {
            VirtualLibraryMode::Rules => VirtualLibraryModeDto::Rules,
            VirtualLibraryMode::TasteRecommend => VirtualLibraryModeDto::TasteRecommend,
            VirtualLibraryMode::ExternalList => VirtualLibraryModeDto::ExternalList,
        },
        source_library_ids: config
            .source_library_ids
            .iter()
            .map(ToString::to_string)
            .collect(),
        genres: config.genres.clone(),
        exclude_genres: config.exclude_genres.clone(),
        tags: config.tags.clone(),
        exclude_tags: config.exclude_tags.clone(),
        min_year: config.min_year,
        max_year: config.max_year,
        min_community_rating: config.min_community_rating,
        max_community_rating: config.max_community_rating,
        min_runtime_minutes: config.min_runtime_minutes,
        max_runtime_minutes: config.max_runtime_minutes,
        production_locations: config.production_locations.clone(),
        studios: config.studios.clone(),
        people: config.people.clone(),
        resolution: match config.resolution {
            VirtualResolutionFilter::Any => VirtualResolutionFilterDto::Any,
            VirtualResolutionFilter::Uhd4k => VirtualResolutionFilterDto::Uhd4k,
            VirtualResolutionFilter::Hd => VirtualResolutionFilterDto::Hd,
        },
        hdr_mode: match config.hdr_mode {
            VirtualHdrFilter::Any => VirtualHdrFilterDto::Any,
            VirtualHdrFilter::Hdr => VirtualHdrFilterDto::Hdr,
            VirtualHdrFilter::DolbyVision => VirtualHdrFilterDto::DolbyVision,
            VirtualHdrFilter::Hdr10 => VirtualHdrFilterDto::Hdr10,
        },
        added_within_days: config.added_within_days,
        watched_filter: match config.watched_filter {
            VirtualWatchedFilter::Any => VirtualWatchedFilterDto::Any,
            VirtualWatchedFilter::Unplayed => VirtualWatchedFilterDto::Unplayed,
            VirtualWatchedFilter::Played => VirtualWatchedFilterDto::Played,
            VirtualWatchedFilter::Favorite => VirtualWatchedFilterDto::Favorite,
        },
        taste_seed_days: config.taste_seed_days,
        default_sort_by: config.default_sort_by.clone(),
        default_sort_order: config.default_sort_order.clone(),
        random_pick_every: match config.random_pick_every {
            VirtualRandomPickEvery::None => VirtualRandomPickEveryDto::None,
            VirtualRandomPickEvery::Day => VirtualRandomPickEveryDto::Day,
            VirtualRandomPickEvery::Week => VirtualRandomPickEveryDto::Week,
        },
        max_items: config.max_items,
        pinned_item_ids: config
            .pinned_item_ids
            .iter()
            .map(ToString::to_string)
            .collect(),
        external_list_id: config.external_list_id.map(|id| id.to_string()),
    }
}

pub(crate) fn parse_positive_ids(values: &[String], field_name: &str) -> Result<Vec<i64>, String> {
    let mut ids = Vec::with_capacity(values.len());
    for raw in values {
        let trimmed = raw.trim();
        let id = trimmed
            .parse::<i64>()
            .ok()
            .filter(|&id| id > 0)
            .ok_or_else(|| {
                format!("Invalid {field_name} ID '{raw}': must be a positive integer")
            })?;
        ids.push(id);
    }
    Ok(ids)
}

pub(crate) fn dto_to_config(dto: &VirtualLibraryConfigDto) -> Result<VirtualLibraryConfig, String> {
    let source_library_ids = parse_positive_ids(&dto.source_library_ids, "SourceLibraryIds")?;
    let pinned_item_ids = parse_positive_ids(&dto.pinned_item_ids, "PinnedItemIds")?;
    let external_list_id = dto
        .external_list_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|raw| {
            raw.parse::<i64>().ok().filter(|&id| id > 0).ok_or_else(|| {
                format!("Invalid ExternalListId '{raw}': must be a positive integer")
            })
        })
        .transpose()?;
    Ok(VirtualLibraryConfig {
        mode: match dto.mode {
            VirtualLibraryModeDto::Rules => VirtualLibraryMode::Rules,
            VirtualLibraryModeDto::TasteRecommend => VirtualLibraryMode::TasteRecommend,
            VirtualLibraryModeDto::ExternalList => VirtualLibraryMode::ExternalList,
        },
        source_library_ids,
        genres: dto.genres.clone(),
        exclude_genres: dto.exclude_genres.clone(),
        tags: dto.tags.clone(),
        exclude_tags: dto.exclude_tags.clone(),
        min_year: dto.min_year,
        max_year: dto.max_year,
        min_community_rating: dto.min_community_rating,
        max_community_rating: dto.max_community_rating,
        min_runtime_minutes: dto.min_runtime_minutes,
        max_runtime_minutes: dto.max_runtime_minutes,
        production_locations: dto.production_locations.clone(),
        studios: dto.studios.clone(),
        people: dto.people.clone(),
        resolution: match dto.resolution {
            VirtualResolutionFilterDto::Any => VirtualResolutionFilter::Any,
            VirtualResolutionFilterDto::Uhd4k => VirtualResolutionFilter::Uhd4k,
            VirtualResolutionFilterDto::Hd => VirtualResolutionFilter::Hd,
        },
        hdr_mode: match dto.hdr_mode {
            VirtualHdrFilterDto::Any => VirtualHdrFilter::Any,
            VirtualHdrFilterDto::Hdr => VirtualHdrFilter::Hdr,
            VirtualHdrFilterDto::DolbyVision => VirtualHdrFilter::DolbyVision,
            VirtualHdrFilterDto::Hdr10 => VirtualHdrFilter::Hdr10,
        },
        added_within_days: dto.added_within_days,
        watched_filter: match dto.watched_filter {
            VirtualWatchedFilterDto::Any => VirtualWatchedFilter::Any,
            VirtualWatchedFilterDto::Unplayed => VirtualWatchedFilter::Unplayed,
            VirtualWatchedFilterDto::Played => VirtualWatchedFilter::Played,
            VirtualWatchedFilterDto::Favorite => VirtualWatchedFilter::Favorite,
        },
        taste_seed_days: dto.taste_seed_days,
        default_sort_by: dto.default_sort_by.clone(),
        default_sort_order: dto.default_sort_order.clone(),
        random_pick_every: match dto.random_pick_every {
            VirtualRandomPickEveryDto::None => VirtualRandomPickEvery::None,
            VirtualRandomPickEveryDto::Day => VirtualRandomPickEvery::Day,
            VirtualRandomPickEveryDto::Week => VirtualRandomPickEvery::Week,
        },
        max_items: dto.max_items,
        pinned_item_ids,
        external_list_id,
    }
    .normalized())
}

fn build_virtual_library_dto(
    lib: &LibraryRow,
    primary_image_tag: Option<String>,
) -> Option<VirtualLibraryDto> {
    let config = lib.virtual_library_config()?;
    if config.mode == VirtualLibraryMode::ExternalList {
        return None;
    }
    Some(VirtualLibraryDto {
        id: lib.id.to_string(),
        name: lib.name.clone(),
        collection_type: lib.r#type.clone(),
        output_mode: VirtualOutputModeDto::VirtualLibrary,
        primary_image_tag,
        created_at: emby_date(lib.created_at),
        matched_count: None,
        last_synced_at: None,
        config: config_to_dto(&config),
    })
}

fn parse_smart_collection_config(raw: &Value) -> VirtualLibraryConfig {
    serde_json::from_value::<VirtualLibraryConfig>(raw.clone())
        .unwrap_or_default()
        .normalized()
}

fn build_smart_collection_dto(
    row: &SmartCollectionRow,
    primary_image_tag: Option<String>,
) -> VirtualLibraryDto {
    let config = parse_smart_collection_config(&row.config);
    VirtualLibraryDto {
        id: row.collection_id.to_string(),
        name: row.name.clone(),
        collection_type: row.collection_type.clone(),
        output_mode: VirtualOutputModeDto::Collection,
        primary_image_tag,
        created_at: emby_date(row.created_at),
        matched_count: Some(row.matched_count),
        last_synced_at: row.last_synced_at.map(emby_date),
        config: config_to_dto(&config),
    }
}

async fn collection_primary_image_tags(
    state: &ApiState,
    collection_ids: &[i64],
) -> AppResult<HashMap<i64, String>> {
    if collection_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = emby_db::repo::images::list_owner_primary_tags(
        &state.db,
        "Collection",
        collection_ids,
        true,
    )
    .await?;
    Ok(rows.into_iter().collect())
}

pub(crate) async fn validate_source_libraries(
    state: &ApiState,
    source_ids: &[i64],
) -> AppResult<()> {
    if source_ids.is_empty() {
        return Ok(());
    }
    let libraries = emby_db::repo::libraries::get_all(&state.db).await?;
    let by_id: HashMap<i64, &LibraryRow> = libraries.iter().map(|lib| (lib.id, lib)).collect();
    for &source_id in source_ids {
        let Some(target) = by_id.get(&source_id) else {
            return Err(AppError::ValidationError(format!(
                "来源媒体库 {source_id} 不存在"
            )));
        };
        if target.is_virtual() {
            return Err(AppError::ValidationError(format!(
                "来源媒体库不能引用虚拟媒体库 ({source_id})"
            )));
        }
    }
    Ok(())
}

fn validate_upsert_fields(
    raw_name: &str,
    raw_collection_type: &str,
    raw_config: &VirtualLibraryConfigDto,
) -> AppResult<(String, String, VirtualLibraryConfig)> {
    let name = raw_name.trim();
    if name.is_empty() {
        return Err(AppError::ValidationError("虚拟媒体库名称不能为空".into()));
    }
    let collection_type = raw_collection_type.trim().to_ascii_lowercase();
    if !VirtualLibraryConfig::is_valid_collection_type(&collection_type) {
        return Err(AppError::ValidationError(
            "CollectionType 仅支持 movies、tvshows 或 mixed".into(),
        ));
    }
    let config = dto_to_config(raw_config).map_err(AppError::ValidationError)?;
    Ok((name.to_owned(), collection_type, config))
}

fn validate_output_mode_config(
    output_mode: VirtualOutputModeDto,
    config: &VirtualLibraryConfig,
) -> AppResult<()> {
    if config.mode == VirtualLibraryMode::ExternalList {
        return Err(AppError::ValidationError(
            "外部榜单驱动的虚拟媒体库请通过 /Linlang/ExternalLists 接口创建与管理".into(),
        ));
    }
    if output_mode == VirtualOutputModeDto::Collection
        && (config.mode == VirtualLibraryMode::TasteRecommend
            || config.watched_filter != VirtualWatchedFilter::Any)
    {
        return Err(AppError::ValidationError(
            SMART_COLLECTION_GLOBAL_RULE_ERROR.into(),
        ));
    }
    Ok(())
}

enum ExistingRuleTarget {
    VirtualLibrary(LibraryRow),
    SmartCollection(SmartCollectionRow),
}

async fn load_existing_rule_target(
    state: &ApiState,
    raw_id: &str,
) -> AppResult<ExistingRuleTarget> {
    let target_id = parse_media_id(raw_id)
        .ok_or_else(|| AppError::ValidationError("Invalid virtual library ID".into()))?;
    if let Some(library) = emby_db::repo::libraries::get_by_id(&state.db, target_id).await? {
        if !library.is_virtual() {
            return Err(AppError::ValidationError("目标媒体库不是虚拟媒体库".into()));
        }
        return Ok(ExistingRuleTarget::VirtualLibrary(library));
    }
    if let Some(smart_col) =
        emby_db::repo::smart_collections::get_by_collection_id(&state.db, target_id).await?
    {
        return Ok(ExistingRuleTarget::SmartCollection(smart_col));
    }
    Err(AppError::NotFound(format!(
        "Virtual library or smart collection {raw_id} not found"
    )))
}

fn physical_library_matches_collection_type(lib_type: &str, collection_type: &str) -> bool {
    let normalized_lib = lib_type.trim().to_ascii_lowercase();
    if matches!(normalized_lib.as_str(), "music" | "playlists" | "boxsets") {
        return false;
    }
    match collection_type.trim().to_ascii_lowercase().as_str() {
        "movies" => normalized_lib != "tvshows",
        "tvshows" => normalized_lib != "movies",
        _ => true,
    }
}

async fn resolve_smart_collection_physical_library_ids(
    state: &emby_core::state::AppState,
    collection_type: &str,
    config: &VirtualLibraryConfig,
) -> AppResult<Vec<i64>> {
    let all_libs = emby_db::repo::libraries::get_all(&state.db).await?;
    let mut effective: Vec<i64> = if config.source_library_ids.is_empty() {
        all_libs
            .into_iter()
            .filter(|lib| {
                !lib.is_virtual()
                    && physical_library_matches_collection_type(&lib.r#type, collection_type)
            })
            .map(|lib| lib.id)
            .collect()
    } else {
        let physical_set: HashSet<i64> = all_libs
            .into_iter()
            .filter(|lib| !lib.is_virtual())
            .map(|lib| lib.id)
            .collect();
        config
            .source_library_ids
            .iter()
            .copied()
            .filter(|id| physical_set.contains(id))
            .collect()
    };
    effective.sort_unstable();
    effective.dedup();
    Ok(effective)
}

async fn sync_smart_collection_members_locked(
    state: &emby_core::state::AppState,
    collection_id: i64,
    collection_type: &str,
    config: &VirtualLibraryConfig,
    _guard: &tokio::sync::OwnedMutexGuard<()>,
) -> AppResult<i32> {
    let effective_source_ids =
        resolve_smart_collection_physical_library_ids(state, collection_type, config).await?;
    let ordered_version_ids: Vec<i64> = if effective_source_ids.is_empty() {
        Vec::new()
    } else {
        let effective_max_items = config
            .max_items
            .unwrap_or(DEFAULT_SMART_COLLECTION_MAX_ITEMS)
            .clamp(1, MAX_SMART_COLLECTION_MAX_ITEMS);
        let mut eval_config = config.clone();
        eval_config.mode = VirtualLibraryMode::Rules;
        eval_config.watched_filter = VirtualWatchedFilter::Any;
        eval_config.source_library_ids = effective_source_ids.clone();
        eval_config.max_items = Some(effective_max_items);

        let unrestricted_access = UserAccessContext {
            is_admin: true,
            can_download: true,
            visible_library_ids: effective_source_ids,
            parental_rating_limit: None,
            tag_visibility_policy: None,
        };
        let mut query = ItemQuery {
            user_id: None,
            start_index: 0,
            limit: Some(effective_max_items),
            collapse_media_versions: true,
            skip_total_count: true,
            ..Default::default()
        };
        apply_virtual_library_config_to_item_query(
            state,
            collection_id,
            collection_type,
            &eval_config,
            &unrestricted_access,
            None,
            &mut query,
            false,
            false,
        )
        .await?;
        let result = emby_db::repo::items::query_items(&state.db, &query).await?;
        result.items.into_iter().map(|row| row.id).collect()
    };

    let synced = emby_db::repo::collections::replace_items_ordered(
        &state.db,
        collection_id,
        &ordered_version_ids,
    )
    .await?;
    let matched_count = i32::try_from(synced).unwrap_or(i32::MAX);
    emby_db::repo::smart_collections::update_sync_stats(
        &state.db,
        collection_id,
        matched_count,
        chrono::Utc::now(),
    )
    .await?;
    state.invalidate_media_read_cache().await;
    Ok(matched_count)
}

async fn create_virtual_library_target(
    state: &ApiState,
    name: &str,
    collection_type: &str,
    config: &VirtualLibraryConfig,
) -> AppResult<VirtualLibraryDto> {
    let mut options = json!({});
    VirtualLibraryConfig::write_into_library_options(&mut options, config);
    let id =
        emby_db::repo::libraries::insert(&state.db, name, collection_type, &json!([]), &options)
            .await?;
    state.cache_media_resource_kind(id, MediaResourceKind::Library);
    state.invalidate_all_visible_library_ids().await;
    state.invalidate_media_read_cache().await;

    let library = emby_db::repo::libraries::get_by_id(&state.db, id)
        .await?
        .ok_or_else(|| {
            AppError::InternalError("Created virtual library could not be reloaded".into())
        })?;
    build_virtual_library_dto(&library, None).ok_or_else(|| {
        AppError::InternalError("Created virtual library configuration missing".into())
    })
}

async fn create_smart_collection_target(
    state: &ApiState,
    name: &str,
    collection_type: &str,
    config: &VirtualLibraryConfig,
) -> AppResult<VirtualLibraryDto> {
    let config_json = serde_json::to_value(config).map_err(|error| {
        AppError::InternalError(format!(
            "Failed to serialize smart collection config: {error}"
        ))
    })?;
    let collection_id = emby_db::repo::collections::insert(&state.db, name, None, true).await?;
    state.cache_media_resource_kind(collection_id, MediaResourceKind::Collection);
    let sync_guard = lock_smart_collection_sync(collection_id).await;

    let init_result: AppResult<()> = async {
        emby_db::repo::smart_collections::upsert(
            &state.db,
            collection_id,
            collection_type,
            &config_json,
            0,
            None,
        )
        .await?;
        let _ = sync_smart_collection_members_locked(
            state,
            collection_id,
            collection_type,
            config,
            &sync_guard,
        )
        .await?;
        Ok(())
    }
    .await;

    if let Err(error) = init_result {
        let _ = emby_db::repo::collections::delete(&state.db, collection_id).await;
        state.invalidate_media_resource_kind(collection_id);
        state.invalidate_media_read_cache().await;
        return Err(error);
    }

    let created = emby_db::repo::smart_collections::get_by_collection_id(&state.db, collection_id)
        .await?
        .ok_or_else(|| {
            AppError::InternalError("Created smart collection could not be reloaded".into())
        })?;
    let primary_tag = collection_primary_image_tags(state, &[collection_id])
        .await?
        .remove(&collection_id);
    Ok(build_smart_collection_dto(&created, primary_tag))
}

async fn delete_virtual_library_target(state: &ApiState, library_id: i64) -> AppResult<()> {
    let removed_images = emby_db::repo::libraries::delete(&state.db, library_id).await?;
    state.invalidate_media_resource_kind(library_id);
    crate::routes::images::remove_unreferenced_image_paths(state, &removed_images).await;
    state.invalidate_all_visible_library_ids().await;
    state.invalidate_media_read_cache().await;
    Ok(())
}

async fn delete_smart_collection_target_locked(
    state: &ApiState,
    collection_id: i64,
    _guard: &tokio::sync::OwnedMutexGuard<()>,
) -> AppResult<()> {
    let removed_images = emby_db::repo::collections::delete(&state.db, collection_id).await?;
    state.invalidate_media_resource_kind(collection_id);
    crate::routes::images::remove_unreferenced_image_paths(state, &removed_images).await;
    state.invalidate_media_read_cache().await;
    Ok(())
}

async fn update_virtual_library_in_place(
    state: &ApiState,
    existing: &LibraryRow,
    id_str: &str,
    name: &str,
    collection_type: &str,
    config: &VirtualLibraryConfig,
) -> AppResult<VirtualLibraryDto> {
    let mut options = if existing.options.is_object() {
        existing.options.clone()
    } else {
        json!({})
    };
    VirtualLibraryConfig::write_into_library_options(&mut options, config);
    let updated = emby_db::repo::libraries::update_virtual_library(
        &state.db,
        existing.id,
        name,
        collection_type,
        &options,
    )
    .await?;
    if !updated {
        return Err(AppError::NotFound(format!(
            "Virtual library {id_str} not found"
        )));
    }
    state.invalidate_all_visible_library_ids().await;
    state.invalidate_media_read_cache().await;

    let reloaded = emby_db::repo::libraries::get_by_id(&state.db, existing.id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Virtual library {id_str} not found")))?;
    let primary_tag = library_primary_image_tags(state, &[reloaded.id])
        .await?
        .remove(&reloaded.id);
    build_virtual_library_dto(&reloaded, primary_tag).ok_or_else(|| {
        AppError::InternalError("Updated virtual library configuration missing".into())
    })
}

async fn update_smart_collection_in_place(
    state: &ApiState,
    collection_id: i64,
    id_str: &str,
    name: &str,
    collection_type: &str,
    config: &VirtualLibraryConfig,
) -> AppResult<VirtualLibraryDto> {
    let sync_guard = lock_smart_collection_sync(collection_id).await;
    let existing = emby_db::repo::smart_collections::get_by_collection_id(&state.db, collection_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Smart collection {id_str} not found")))?;
    let config_json = serde_json::to_value(config).map_err(|error| {
        AppError::InternalError(format!(
            "Failed to serialize smart collection config: {error}"
        ))
    })?;
    emby_db::repo::collections::update_manual_metadata(
        &state.db,
        collection_id,
        Some(name),
        None,
        false,
        None,
        Some(true),
    )
    .await?;
    emby_db::repo::smart_collections::upsert(
        &state.db,
        collection_id,
        collection_type,
        &config_json,
        existing.matched_count,
        existing.last_synced_at,
    )
    .await?;
    let _ = sync_smart_collection_members_locked(
        state,
        collection_id,
        collection_type,
        config,
        &sync_guard,
    )
    .await?;

    let reloaded = emby_db::repo::smart_collections::get_by_collection_id(&state.db, collection_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Smart collection {id_str} not found")))?;
    let primary_tag = collection_primary_image_tags(state, &[collection_id])
        .await?
        .remove(&collection_id);
    Ok(build_smart_collection_dto(&reloaded, primary_tag))
}

/// Re-evaluate and synchronize all rule-based smart collections (`BoxSet`s),
/// returning the number of successfully synchronized collections.
pub async fn refresh_all_smart_collections(state: &emby_core::state::AppState) -> AppResult<usize> {
    let rows = emby_db::repo::smart_collections::list_all(&state.db).await?;
    let mut refreshed = 0usize;
    for row in rows {
        let sync_guard = lock_smart_collection_sync(row.collection_id).await;
        let Some(current) =
            emby_db::repo::smart_collections::get_by_collection_id(&state.db, row.collection_id)
                .await?
        else {
            continue;
        };
        let config = parse_smart_collection_config(&current.config);
        match sync_smart_collection_members_locked(
            state,
            current.collection_id,
            &current.collection_type,
            &config,
            &sync_guard,
        )
        .await
        {
            Ok(_) => refreshed += 1,
            Err(error) => {
                tracing::warn!(
                    collection_id = current.collection_id,
                    name = %current.name,
                    %error,
                    "Failed to refresh smart collection"
                );
            }
        }
    }
    Ok(refreshed)
}

async fn list_virtual_libraries(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<VirtualLibraryListResponse>> {
    require_admin(&auth)?;
    let libs: Vec<LibraryRow> = emby_db::repo::libraries::get_all(&state.db)
        .await?
        .into_iter()
        .filter(|lib| {
            lib.virtual_library_config()
                .is_some_and(|cfg| cfg.mode != VirtualLibraryMode::ExternalList)
        })
        .collect();
    let lib_ids: Vec<i64> = libs.iter().map(|lib| lib.id).collect();
    let mut lib_primary_tags = library_primary_image_tags(&state, &lib_ids).await?;

    let smart_cols = emby_db::repo::smart_collections::list_all(&state.db).await?;
    let col_ids: Vec<i64> = smart_cols.iter().map(|row| row.collection_id).collect();
    let mut col_primary_tags = collection_primary_image_tags(&state, &col_ids).await?;

    let mut items: Vec<VirtualLibraryDto> = Vec::with_capacity(libs.len() + smart_cols.len());
    items.extend(
        libs.iter()
            .filter_map(|lib| build_virtual_library_dto(lib, lib_primary_tags.remove(&lib.id))),
    );
    items.extend(
        smart_cols.iter().map(|row| {
            build_smart_collection_dto(row, col_primary_tags.remove(&row.collection_id))
        }),
    );
    Ok(Json(VirtualLibraryListResponse { items }))
}

async fn create_virtual_library(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<UpsertVirtualLibraryRequest>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let (name, collection_type, config) =
        validate_upsert_fields(&body.name, &body.collection_type, &body.config)?;
    validate_output_mode_config(body.output_mode, &config)?;
    validate_source_libraries(&state, &config.source_library_ids).await?;

    match body.output_mode {
        VirtualOutputModeDto::VirtualLibrary => {
            let dto =
                create_virtual_library_target(&state, &name, &collection_type, &config).await?;
            Ok((StatusCode::OK, Json(dto)))
        }
        VirtualOutputModeDto::Collection => {
            let dto =
                create_smart_collection_target(&state, &name, &collection_type, &config).await?;
            Ok((StatusCode::CREATED, Json(dto)))
        }
    }
}

async fn update_virtual_library(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id_str): Path<String>,
    Json(body): Json<UpsertVirtualLibraryRequest>,
) -> AppResult<Json<VirtualLibraryDto>> {
    require_admin(&auth)?;
    let existing = load_existing_rule_target(&state, &id_str).await?;
    let (name, collection_type, config) =
        validate_upsert_fields(&body.name, &body.collection_type, &body.config)?;
    if let ExistingRuleTarget::VirtualLibrary(ref lib) = existing
        && lib
            .virtual_library_config()
            .is_some_and(|cfg| cfg.mode == VirtualLibraryMode::ExternalList)
    {
        return Err(AppError::ValidationError(
            "外部榜单驱动的虚拟媒体库请通过 /Linlang/ExternalLists 接口管理".into(),
        ));
    }
    validate_output_mode_config(body.output_mode, &config)?;
    validate_source_libraries(&state, &config.source_library_ids).await?;

    let dto = match (existing, body.output_mode) {
        (ExistingRuleTarget::VirtualLibrary(lib), VirtualOutputModeDto::VirtualLibrary) => {
            update_virtual_library_in_place(&state, &lib, &id_str, &name, &collection_type, &config)
                .await?
        }
        (ExistingRuleTarget::SmartCollection(sc), VirtualOutputModeDto::Collection) => {
            update_smart_collection_in_place(
                &state,
                sc.collection_id,
                &id_str,
                &name,
                &collection_type,
                &config,
            )
            .await?
        }
        (ExistingRuleTarget::VirtualLibrary(lib), VirtualOutputModeDto::Collection) => {
            let created =
                create_smart_collection_target(&state, &name, &collection_type, &config).await?;
            delete_virtual_library_target(&state, lib.id).await?;
            created
        }
        (ExistingRuleTarget::SmartCollection(sc), VirtualOutputModeDto::VirtualLibrary) => {
            let sync_guard = lock_smart_collection_sync(sc.collection_id).await;
            let created =
                create_virtual_library_target(&state, &name, &collection_type, &config).await?;
            delete_smart_collection_target_locked(&state, sc.collection_id, &sync_guard).await?;
            created
        }
    };
    Ok(Json(dto))
}

async fn delete_virtual_library(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id_str): Path<String>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let existing = load_existing_rule_target(&state, &id_str).await?;
    match existing {
        ExistingRuleTarget::VirtualLibrary(lib) => {
            if let Some(cfg) = lib.virtual_library_config()
                && cfg.mode == VirtualLibraryMode::ExternalList
                && let Some(ext_id) = cfg.external_list_id
                && emby_db::repo::external_lists::get_by_id(&state.db, ext_id)
                    .await?
                    .is_some()
            {
                return Err(AppError::ValidationError(
                    "外部榜单驱动的虚拟媒体库请通过 /Linlang/ExternalLists 接口管理".into(),
                ));
            }
            delete_virtual_library_target(&state, lib.id).await?;
        }
        ExistingRuleTarget::SmartCollection(sc) => {
            let sync_guard = lock_smart_collection_sync(sc.collection_id).await;
            delete_smart_collection_target_locked(&state, sc.collection_id, &sync_guard).await?;
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn sync_smart_collection_handler(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id_str): Path<String>,
) -> AppResult<Json<SmartCollectionSyncResponse>> {
    require_admin(&auth)?;
    let existing = load_existing_rule_target(&state, &id_str).await?;
    let sc = match existing {
        ExistingRuleTarget::VirtualLibrary(_) => {
            return Err(AppError::ValidationError(
                "虚拟媒体库在读取时实时计算，无需手动同步；仅智能合集（BoxSet）支持手动同步".into(),
            ));
        }
        ExistingRuleTarget::SmartCollection(sc) => sc,
    };

    let sync_guard = lock_smart_collection_sync(sc.collection_id).await;
    let current =
        emby_db::repo::smart_collections::get_by_collection_id(&state.db, sc.collection_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("Smart collection {id_str} not found")))?;
    let config = parse_smart_collection_config(&current.config);
    let synced_items = sync_smart_collection_members_locked(
        &state,
        current.collection_id,
        &current.collection_type,
        &config,
        &sync_guard,
    )
    .await?;

    let updated =
        emby_db::repo::smart_collections::get_by_collection_id(&state.db, sc.collection_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("Smart collection {id_str} not found")))?;
    let primary_tag = collection_primary_image_tags(&state, &[updated.collection_id])
        .await?
        .remove(&updated.collection_id);
    let item = build_smart_collection_dto(&updated, primary_tag);
    Ok(Json(SmartCollectionSyncResponse { item, synced_items }))
}

async fn get_virtual_library_templates(
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<VirtualLibraryTemplatesResponse>> {
    require_admin(&auth)?;
    let items = builtin_templates()
        .into_iter()
        .map(|tpl| VirtualLibraryTemplateDto {
            id: tpl.id,
            name: tpl.name,
            description: tpl.description,
            collection_type: tpl.collection_type,
            config: config_to_dto(&tpl.config),
        })
        .collect();
    Ok(Json(VirtualLibraryTemplatesResponse { items }))
}

async fn preview_virtual_library(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<VirtualLibraryPreviewRequest>,
) -> AppResult<Json<VirtualLibraryPreviewResponse>> {
    require_admin(&auth)?;
    let raw_type = body.collection_type.trim().to_ascii_lowercase();
    let collection_type = if raw_type.is_empty() {
        "mixed".to_owned()
    } else {
        raw_type
    };
    if !VirtualLibraryConfig::is_valid_collection_type(&collection_type) {
        return Err(AppError::ValidationError(
            "CollectionType 仅支持 movies、tvshows 或 mixed".into(),
        ));
    }
    let config = dto_to_config(&body.config).map_err(AppError::ValidationError)?;
    if config.mode == VirtualLibraryMode::ExternalList {
        return Err(AppError::ValidationError(
            "外部榜单驱动的虚拟媒体库请通过 /Linlang/ExternalLists 接口管理".into(),
        ));
    }
    validate_source_libraries(&state, &config.source_library_ids).await?;

    let access = UserAccessContext::load(&state, auth.user_id).await?;
    let limit = body
        .limit
        .unwrap_or(DEFAULT_PREVIEW_LIMIT)
        .clamp(0, MAX_PREVIEW_LIMIT);
    let mut query = ItemQuery {
        user_id: Some(auth.user_id),
        start_index: 0,
        limit: Some(limit),
        collapse_media_versions: true,
        skip_total_count: false,
        ..Default::default()
    };
    access.apply_to_item_query(&mut query);
    apply_virtual_library_config_to_item_query(
        &state,
        0,
        &collection_type,
        &config,
        &access,
        Some(auth.user_id),
        &mut query,
        false,
        false,
    )
    .await?;

    let result = emby_db::repo::items::query_items(&state.db, &query).await?;
    let items = result
        .items
        .into_iter()
        .map(|row| {
            let run_time_minutes = row
                .media_source_run_time_ticks
                .or(row.run_time_ticks)
                .filter(|&ticks| ticks > 0)
                .map(|ticks| ((ticks + TICKS_PER_MINUTE / 2) / TICKS_PER_MINUTE) as i32);
            let primary_image_tag = row
                .image_tags
                .get("Primary")
                .and_then(Value::as_str)
                .map(str::to_owned);
            VirtualLibraryPreviewItem {
                id: row.id.to_string(),
                name: row.name,
                r#type: row.r#type,
                production_year: row.production_year,
                community_rating: row.community_rating,
                run_time_minutes,
                primary_image_tag,
            }
        })
        .collect();
    Ok(Json(VirtualLibraryPreviewResponse {
        total_record_count: result.total_count,
        items,
    }))
}

// ── Shared Virtual Library Query Evaluation Helpers ───────────────────────────

fn virtual_library_allowed_types(collection_type: &str) -> Vec<String> {
    match collection_type.trim().to_ascii_lowercase().as_str() {
        "movies" => vec!["Movie".into()],
        "tvshows" => vec!["Series".into()],
        _ => vec!["Movie".into(), "Series".into()],
    }
}

fn virtual_library_allowed_lowercase_types(collection_type: &str) -> Vec<String> {
    match collection_type.trim().to_ascii_lowercase().as_str() {
        "movies" => vec!["movie".into()],
        "tvshows" => vec!["series".into()],
        _ => vec!["movie".into(), "series".into()],
    }
}

async fn effective_physical_source_library_ids(
    state: &emby_core::state::AppState,
    config: &VirtualLibraryConfig,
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
    let mut effective: Vec<i64> = if config.source_library_ids.is_empty() {
        visible_physical.into_iter().collect()
    } else {
        config
            .source_library_ids
            .iter()
            .copied()
            .filter(|id| visible_physical.contains(id))
            .collect()
    };
    effective.sort_unstable();
    effective.dedup();
    Ok(effective)
}

fn apply_allowed_types_to_query(query: &mut ItemQuery, collection_type: &str) -> bool {
    let allowed_types = virtual_library_allowed_types(collection_type);
    let existing: Vec<String> = if let Some(types) = query.item_types.take() {
        types
    } else if let Some(single) = query.item_type.take() {
        vec![single]
    } else {
        Vec::new()
    };
    let final_types: Vec<String> = if existing.is_empty() {
        allowed_types
    } else {
        existing
            .into_iter()
            .filter(|requested| {
                allowed_types
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(requested))
            })
            .collect()
    };
    if final_types.is_empty() {
        query.force_empty = true;
        return false;
    }
    if final_types.len() == 1 {
        query.item_type = final_types.into_iter().next();
        query.item_types = None;
    } else {
        query.item_type = None;
        query.item_types = Some(final_types);
    }
    true
}

pub(crate) async fn apply_virtual_library_to_item_query(
    state: &ApiState,
    library: &LibraryRow,
    config: &VirtualLibraryConfig,
    access: &UserAccessContext,
    viewer_user_id: Option<Uuid>,
    query: &mut ItemQuery,
    has_explicit_client_sort: bool,
) -> AppResult<()> {
    apply_virtual_library_config_to_item_query(
        state,
        library.id,
        &library.r#type,
        config,
        access,
        viewer_user_id,
        query,
        has_explicit_client_sort,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn apply_virtual_library_config_to_item_query(
    state: &emby_core::state::AppState,
    library_id: i64,
    collection_type: &str,
    config: &VirtualLibraryConfig,
    access: &UserAccessContext,
    viewer_user_id: Option<Uuid>,
    query: &mut ItemQuery,
    has_explicit_client_sort: bool,
    check_virtual_library_acl: bool,
) -> AppResult<()> {
    if check_virtual_library_acl && !access.visible_library_ids.contains(&library_id) {
        query.force_empty = true;
        query.library_id = None;
        query.library_ids = Some(Vec::new());
        return Ok(());
    }

    let effective_source_ids = effective_physical_source_library_ids(state, config, access).await?;
    query.library_id = None;
    query.library_ids = Some(effective_source_ids.clone());
    query.collapse_media_versions = true;

    if effective_source_ids.is_empty() || !apply_allowed_types_to_query(query, collection_type) {
        query.force_empty = true;
        return Ok(());
    }

    let effective_user_id = viewer_user_id.or(query.user_id);
    let (rule_is_played, rule_is_favorite) = match config.watched_filter {
        VirtualWatchedFilter::Any => (None, None),
        VirtualWatchedFilter::Unplayed => {
            query.user_id = effective_user_id;
            (Some(false), None)
        }
        VirtualWatchedFilter::Played => {
            query.user_id = effective_user_id;
            (Some(true), None)
        }
        VirtualWatchedFilter::Favorite => {
            query.user_id = effective_user_id;
            (None, Some(true))
        }
    };

    // Count-only queries (`limit == Some(0)`) never need taste-profile scoring
    // because taste scoring only affects ranking, not pool cardinality.
    let skip_taste_load = query.limit == Some(0);
    let taste_profile = if !skip_taste_load && config.mode == VirtualLibraryMode::TasteRecommend {
        if let Some(uid) = effective_user_id {
            query.user_id = Some(uid);
            Some(
                emby_db::repo::items::load_user_taste_profile(
                    &state.db,
                    uid,
                    config.taste_seed_days,
                    &effective_source_ids,
                )
                .await?,
            )
        } else {
            None
        }
    } else {
        None
    };

    let now = chrono::Utc::now();
    let virtual_rule = VirtualLibraryQuery {
        rule_min_community_rating: config.min_community_rating,
        rule_max_community_rating: config.max_community_rating,
        min_production_year: config.min_year,
        max_production_year: config.max_year,
        min_runtime_ticks: config
            .min_runtime_minutes
            .map(|m| i64::from(m).saturating_mul(TICKS_PER_MINUTE)),
        max_runtime_ticks: config
            .max_runtime_minutes
            .map(|m| i64::from(m).saturating_mul(TICKS_PER_MINUTE)),
        required_genres_any: (!config.genres.is_empty()).then(|| config.genres.clone()),
        exclude_genres: (!config.exclude_genres.is_empty()).then(|| config.exclude_genres.clone()),
        required_studios_any: (!config.studios.is_empty()).then(|| config.studios.clone()),
        people: config.people.clone(),
        required_tags_all: (!config.tags.is_empty()).then(|| config.tags.clone()),
        exclude_tags: (!config.exclude_tags.is_empty()).then(|| config.exclude_tags.clone()),
        production_locations: (!config.production_locations.is_empty())
            .then(|| config.production_locations.clone()),
        added_after: config
            .added_within_days
            .map(|days| now - chrono::Duration::days(i64::from(days))),
        min_video_width: match config.resolution {
            VirtualResolutionFilter::Uhd4k => Some(UHD_4K_MIN_WIDTH),
            VirtualResolutionFilter::Hd => Some(HD_MIN_WIDTH),
            VirtualResolutionFilter::Any => None,
        },
        hdr_mode: match config.hdr_mode {
            VirtualHdrFilter::Any => None,
            VirtualHdrFilter::Hdr => Some("hdr".into()),
            VirtualHdrFilter::DolbyVision => Some("dolby_vision".into()),
            VirtualHdrFilter::Hdr10 => Some("hdr10".into()),
        },
        rule_is_played,
        rule_is_favorite,
        pinned_item_ids: config.pinned_item_ids.clone(),
        deterministic_random_seed: config.random_seed_bucket(library_id, now),
        max_pool_items: config.max_items,
        taste_profile,
        has_explicit_client_sort,
    };

    if !has_explicit_client_sort {
        query.sort_by = Some(config.default_sort_by.clone());
        query.sort_order = Some(config.default_sort_order.clone());
    }
    query.virtual_rule = Some(virtual_rule);
    Ok(())
}

pub(crate) async fn load_virtual_library_by_parent_id(
    state: &ApiState,
    raw_parent_id: &str,
) -> AppResult<Option<(LibraryRow, VirtualLibraryConfig)>> {
    let Some(parsed) = parse_optional_parent_id(Some(raw_parent_id))? else {
        return Ok(None);
    };
    let cached_kind = state
        .inner
        .media_resource_kinds
        .get(&parsed)
        .map(|kind| *kind);
    if matches!(
        cached_kind,
        Some(
            MediaResourceKind::MediaVersion
                | MediaResourceKind::Collection
                | MediaResourceKind::Playlist
                | MediaResourceKind::Person
                | MediaResourceKind::Genre
        )
    ) {
        return Ok(None);
    }
    let Some(library) = emby_db::repo::libraries::get_by_id(&state.db, parsed).await? else {
        return Ok(None);
    };
    state
        .inner
        .cache_media_resource_kind(parsed, MediaResourceKind::Library);
    Ok(library
        .virtual_library_config()
        .map(|config| (library, config)))
}

pub(crate) async fn is_virtual_library_parent_str(
    state: &ApiState,
    raw_parent_id: Option<&str>,
) -> AppResult<bool> {
    let Some(raw) = raw_parent_id else {
        return Ok(false);
    };
    match load_virtual_library_by_parent_id(state, raw).await {
        Ok(Some(_)) => Ok(true),
        Ok(None) | Err(_) => Ok(false),
    }
}

pub(crate) struct ResolvedVirtualLibraryScope {
    pub effective_library_ids: Vec<i64>,
    pub allowed_lowercase_types: Vec<String>,
    pub matched_entity_ids: Vec<i64>,
    pub matched_version_ids: Vec<i64>,
}

/// Resolve a virtual (rule, taste, or external-list) library `ParentId` to its
/// exact matched local entity/version target set for taxonomy (`/Genres`,
/// `/Studios`, `/Persons`, `/OfficialRatings`), dictionaries (`/Years`, `/Tags`,
/// codecs), `/Items/Prefixes`, and `/Shows/NextUp`.
pub(crate) async fn resolve_virtual_library_matched_scope(
    state: &ApiState,
    parent_id: Option<i64>,
    access: &UserAccessContext,
    viewer_user_id: Uuid,
    requested_include_types: Option<Vec<String>>,
) -> AppResult<Option<ResolvedVirtualLibraryScope>> {
    let Some(pid) = parent_id else {
        return Ok(None);
    };
    let Some(library) = emby_db::repo::libraries::get_by_id(&state.db, pid).await? else {
        return Ok(None);
    };
    let Some(config) = library.virtual_library_config() else {
        return Ok(None);
    };
    if !access.visible_library_ids.contains(&library.id) {
        return Ok(Some(ResolvedVirtualLibraryScope {
            effective_library_ids: Vec::new(),
            allowed_lowercase_types: Vec::new(),
            matched_entity_ids: Vec::new(),
            matched_version_ids: Vec::new(),
        }));
    }
    let allowed_types = virtual_library_allowed_lowercase_types(&library.r#type);
    let merged_types =
        intersect_lowercase_types(requested_include_types, Some(allowed_types)).unwrap_or_default();
    if merged_types.is_empty() {
        return Ok(Some(ResolvedVirtualLibraryScope {
            effective_library_ids: Vec::new(),
            allowed_lowercase_types: Vec::new(),
            matched_entity_ids: Vec::new(),
            matched_version_ids: Vec::new(),
        }));
    }

    if config.mode == VirtualLibraryMode::ExternalList {
        let (effective_library_ids, pairs) =
            crate::routes::external_lists::matched_local_targets_for_library(
                state,
                library.id,
                config.external_list_id,
                access,
                Some(&merged_types),
            )
            .await?;
        let mut matched_entity_ids = Vec::with_capacity(pairs.len());
        let mut matched_version_ids = Vec::with_capacity(pairs.len());
        for (entity_id, version_id) in pairs {
            matched_entity_ids.push(entity_id);
            matched_version_ids.push(version_id);
        }
        return Ok(Some(ResolvedVirtualLibraryScope {
            effective_library_ids,
            allowed_lowercase_types: merged_types,
            matched_entity_ids,
            matched_version_ids,
        }));
    }

    let mut query = ItemQuery {
        user_id: Some(viewer_user_id),
        collapse_media_versions: true,
        skip_total_count: true,
        ..Default::default()
    };
    let canonical_types: Vec<String> = merged_types
        .iter()
        .map(|t| emby_db::repo::items::canonical_item_type(t))
        .collect();
    if canonical_types.len() == 1 {
        query.item_type = canonical_types.into_iter().next();
    } else {
        query.item_types = Some(canonical_types);
    }
    access.apply_to_item_query(&mut query);
    // Only load taste profile when `max_items` bounds which items enter the pool.
    if config.mode == VirtualLibraryMode::TasteRecommend && config.max_items.is_none() {
        query.limit = Some(0);
    }
    apply_virtual_library_to_item_query(
        state,
        &library,
        &config,
        access,
        Some(viewer_user_id),
        &mut query,
        false,
    )
    .await?;
    query.limit = None;
    let effective_library_ids = query.library_ids.clone().unwrap_or_default();
    let pairs = emby_db::repo::items::query_matching_targets(&state.db, &query).await?;
    let mut matched_entity_ids = Vec::with_capacity(pairs.len());
    let mut matched_version_ids = Vec::with_capacity(pairs.len());
    for (entity_id, version_id) in pairs {
        matched_entity_ids.push(entity_id);
        matched_version_ids.push(version_id);
    }
    Ok(Some(ResolvedVirtualLibraryScope {
        effective_library_ids,
        allowed_lowercase_types: merged_types,
        matched_entity_ids,
        matched_version_ids,
    }))
}

pub(crate) fn intersect_lowercase_types(
    requested: Option<Vec<String>>,
    allowed: Option<Vec<String>>,
) -> Option<Vec<String>> {
    match (requested, allowed) {
        (None, allowed) => allowed,
        (requested, None) => requested,
        (Some(requested), Some(allowed)) => Some(
            requested
                .into_iter()
                .filter(|item_type| {
                    allowed
                        .iter()
                        .any(|candidate| candidate.eq_ignore_ascii_case(item_type))
                })
                .collect(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dto_round_trip_and_id_validation_work() -> Result<(), String> {
        let dto = VirtualLibraryConfigDto {
            mode: VirtualLibraryModeDto::TasteRecommend,
            source_library_ids: vec!["10".into(), " 20 ".into()],
            genres: vec!["Sci-Fi".into()],
            resolution: VirtualResolutionFilterDto::Uhd4k,
            hdr_mode: VirtualHdrFilterDto::DolbyVision,
            watched_filter: VirtualWatchedFilterDto::Unplayed,
            random_pick_every: VirtualRandomPickEveryDto::Day,
            max_items: Some(15),
            pinned_item_ids: vec!["100".into()],
            ..Default::default()
        };
        let core = dto_to_config(&dto)?;
        assert_eq!(core.source_library_ids, vec![10, 20]);
        assert_eq!(core.pinned_item_ids, vec![100]);
        assert_eq!(core.max_items, Some(15));
        let back = config_to_dto(&core);
        assert_eq!(back.source_library_ids, vec!["10", "20"]);
        assert_eq!(back.pinned_item_ids, vec!["100"]);
        assert_eq!(back.resolution, VirtualResolutionFilterDto::Uhd4k);

        let invalid = VirtualLibraryConfigDto {
            pinned_item_ids: vec!["0".into()],
            ..Default::default()
        };
        assert!(dto_to_config(&invalid).is_err());

        let invalid_source = VirtualLibraryConfigDto {
            source_library_ids: vec!["abc".into()],
            ..Default::default()
        };
        assert!(dto_to_config(&invalid_source).is_err());
        Ok(())
    }

    #[test]
    fn intersect_lowercase_types_handles_all_cases() {
        assert_eq!(
            intersect_lowercase_types(None, Some(vec!["movie".into()])),
            Some(vec!["movie".into()])
        );
        assert_eq!(
            intersect_lowercase_types(
                Some(vec!["movie".into(), "episode".into()]),
                Some(vec!["movie".into(), "series".into()]),
            ),
            Some(vec!["movie".into()])
        );
        assert_eq!(
            intersect_lowercase_types(Some(vec!["series".into()]), Some(vec!["movie".into()])),
            Some(vec![])
        );
    }

    #[test]
    fn smart_collection_validation_rejects_per_user_and_external_modes() {
        let base_rule = VirtualLibraryConfig::default();
        assert!(validate_output_mode_config(VirtualOutputModeDto::Collection, &base_rule).is_ok());
        assert!(
            validate_output_mode_config(VirtualOutputModeDto::VirtualLibrary, &base_rule).is_ok()
        );

        let external = VirtualLibraryConfig {
            mode: VirtualLibraryMode::ExternalList,
            external_list_id: Some(1),
            ..Default::default()
        };
        assert!(
            validate_output_mode_config(VirtualOutputModeDto::VirtualLibrary, &external).is_err()
        );
        assert!(validate_output_mode_config(VirtualOutputModeDto::Collection, &external).is_err());

        let taste = VirtualLibraryConfig {
            mode: VirtualLibraryMode::TasteRecommend,
            ..Default::default()
        };
        assert!(validate_output_mode_config(VirtualOutputModeDto::VirtualLibrary, &taste).is_ok());
        assert!(validate_output_mode_config(VirtualOutputModeDto::Collection, &taste).is_err());

        for watched in [
            VirtualWatchedFilter::Unplayed,
            VirtualWatchedFilter::Played,
            VirtualWatchedFilter::Favorite,
        ] {
            let cfg = VirtualLibraryConfig {
                watched_filter: watched,
                ..Default::default()
            };
            assert!(
                validate_output_mode_config(VirtualOutputModeDto::VirtualLibrary, &cfg).is_ok()
            );
            assert!(validate_output_mode_config(VirtualOutputModeDto::Collection, &cfg).is_err());
        }
    }

    #[test]
    fn physical_library_type_matching_respects_collection_type() {
        assert!(physical_library_matches_collection_type("movies", "movies"));
        assert!(physical_library_matches_collection_type("mixed", "movies"));
        assert!(!physical_library_matches_collection_type(
            "tvshows", "movies"
        ));
        assert!(!physical_library_matches_collection_type("music", "movies"));

        assert!(physical_library_matches_collection_type(
            "tvshows", "tvshows"
        ));
        assert!(physical_library_matches_collection_type("mixed", "tvshows"));
        assert!(!physical_library_matches_collection_type(
            "movies", "tvshows"
        ));

        assert!(physical_library_matches_collection_type("movies", "mixed"));
        assert!(physical_library_matches_collection_type("tvshows", "mixed"));
        assert!(physical_library_matches_collection_type("mixed", "mixed"));
        assert!(!physical_library_matches_collection_type(
            "playlists",
            "mixed"
        ));
    }
}
