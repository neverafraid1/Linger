//! UserViewsService route handlers.

use axum::{
    Json, Router,
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
};
use emby_core::error::{AppError, AppResult};
use emby_db::repo::items::ItemQuery;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Digest;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use uuid::Uuid;

use super::access::{UserAccessContext, parse_emby_path_user_id};
use super::items::{
    ItemListOptions, ItemProjection, ResumePage, empty_items_value, favorite_filter,
    item_type_filters, latest_item_types, paged_items_value, played_filter, resumable_filter,
    resume_item_page,
};
use super::library::{collection_folder_items, ensure_system_boxsets_library_for_state};
use crate::middleware::auth::AuthenticatedUser;
use crate::resource_ids::parse_media_id;
use crate::state::ApiState;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Users/{user_id}/Views", get(get_user_views))
        .route(
            "/Users/{user_id}/Views/DisplayPreferences",
            get(get_library_display_preferences).post(update_library_display_preferences),
        )
        .route("/Users/{user_id}/HomeSections", get(get_home_sections))
        .route(
            "/Users/{user_id}/Sections/{section_id}/Items",
            get(get_section_items),
        )
        .route("/Users/{user_id}/Suggestions", get(get_user_suggestions))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct ViewsQuery {
    #[allow(dead_code)]
    include_external_content: Option<bool>,
    #[allow(dead_code)]
    preset_views: Option<String>,
    #[serde(alias = "includeHidden", alias = "includehidden")]
    include_hidden: Option<bool>,
}

async fn get_user_views(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id_str): Path<String>,
    Query(q): Query<ViewsQuery>,
) -> AppResult<impl IntoResponse> {
    let user_id = parse_emby_path_user_id(&user_id_str)?;
    require_user_view_scope(&auth, user_id)?;

    let include_hidden = q.include_hidden == Some(true);
    let cache_key = if include_hidden {
        "user-views:true"
    } else {
        "user-views:false"
    };
    // A client often asks for views from several startup components. Keep a
    // cache hit completely DB-query-free and coalesce misses per user.
    let value = state
        .get_or_compute_user_media_read_json(
            user_id,
            cache_key,
            Duration::from_secs(60),
            || async {
                let (libs, _, _) =
                    ordered_user_view_libraries(&state, user_id, include_hidden).await?;
                let items = collection_folder_items(&state, &libs, true).await?;
                let total = items.len() as i32;
                Ok(json!({
                    "Items": items,
                    "TotalRecordCount": total
                }))
            },
        )
        .await?;
    Ok(Json(value))
}

/// A user's displayed libraries are an ordered subset of the libraries their
/// policy grants. This is deliberately a view preference, not an access
/// policy: `EnabledFolders` remains the server-side authorization boundary.
const LIBRARY_DISPLAY_ORDER_KEY: &str = "LinlangLibraryDisplayOrder";

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct LibraryDisplayPreferencesBody {
    #[serde(
        default,
        deserialize_with = "crate::resource_ids::deserialize_media_id_vec"
    )]
    ordered_views: Vec<String>,
    #[serde(
        default,
        deserialize_with = "crate::resource_ids::deserialize_media_id_vec"
    )]
    display_order: Vec<String>,
}

fn require_user_view_scope(auth: &AuthenticatedUser, user_id: Uuid) -> AppResult<()> {
    if auth.is_admin || auth.user_id == user_id {
        Ok(())
    } else {
        Err(AppError::Forbidden(
            "Cannot access another user's views".into(),
        ))
    }
}

async fn user_configuration(state: &ApiState, user_id: Uuid) -> AppResult<Value> {
    Ok(emby_db::repo::users::get_by_id(&state.db, user_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("User {user_id} not found")))?
        .configuration)
}

fn configured_view_order(configuration: &Value) -> (bool, Vec<i64>) {
    let configured = configuration
        .get("LinlangLibraryDisplayConfigured")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let Some(values) = configuration.get("OrderedViews").and_then(Value::as_array) else {
        return (configured, Vec::new());
    };
    let mut seen = HashSet::new();
    let ordered = values
        .iter()
        .filter_map(crate::resource_ids::parse_json_media_id)
        .filter(|id| seen.insert(*id))
        .collect::<Vec<_>>();
    // Existing Emby configurations use a nonempty OrderedViews field without
    // Linlang's marker. Treat it as an intentional display configuration.
    (configured || !values.is_empty(), ordered)
}

fn configured_library_display_order(configuration: &Value) -> Vec<i64> {
    let Some(values) = configuration
        .get(LIBRARY_DISPLAY_ORDER_KEY)
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    values
        .iter()
        .filter_map(crate::resource_ids::parse_json_media_id)
        .filter(|id| seen.insert(*id))
        .collect()
}

fn complete_library_order(order: Vec<i64>, available: &[i64]) -> Vec<i64> {
    let available_set = available.iter().copied().collect::<HashSet<_>>();
    let mut seen = HashSet::new();
    let mut order = order
        .into_iter()
        .filter(|id| available_set.contains(id))
        .filter(|id| seen.insert(*id))
        .collect::<Vec<_>>();
    order.extend(available.iter().copied().filter(|id| seen.insert(*id)));
    order
}

fn complete_library_display_order(configuration: &Value, available: &[i64]) -> Vec<i64> {
    let configured = configured_library_display_order(configuration);
    let legacy_visible_order = configured_view_order(configuration).1;
    complete_library_order(
        if configured.is_empty() {
            legacy_visible_order
        } else {
            configured
        },
        available,
    )
}

fn order_user_view_libraries(
    libraries: Vec<emby_db::models::LibraryRow>,
    allowed: &HashSet<i64>,
    configuration: &Value,
    include_hidden: bool,
) -> (Vec<emby_db::models::LibraryRow>, Vec<i64>) {
    if !include_hidden {
        return order_displayed_libraries(libraries, allowed, configuration);
    }
    let available = libraries
        .into_iter()
        .filter(|library| allowed.contains(&library.id))
        .collect::<Vec<_>>();
    let available_ids = available
        .iter()
        .map(|library| library.id)
        .collect::<Vec<_>>();
    let display_order = complete_library_display_order(configuration, &available_ids);
    let mut by_id = available
        .into_iter()
        .map(|library| (library.id, library))
        .collect::<HashMap<_, _>>();
    let result = display_order
        .iter()
        .filter_map(|id| by_id.remove(id))
        .collect::<Vec<_>>();
    let ids = result.iter().map(|library| library.id).collect();
    (result, ids)
}

fn order_displayed_libraries(
    libraries: Vec<emby_db::models::LibraryRow>,
    allowed: &HashSet<i64>,
    configuration: &Value,
) -> (Vec<emby_db::models::LibraryRow>, Vec<i64>) {
    let visible = libraries
        .into_iter()
        .filter(|library| allowed.contains(&library.id))
        .collect::<Vec<_>>();
    let (configured, ordered) = configured_view_order(configuration);
    if !configured {
        // The repository's stable name order is the backward-compatible
        // default until a user first saves this preference.
        let ids = visible.iter().map(|library| library.id).collect();
        return (visible, ids);
    }
    let mut by_id: HashMap<i64, emby_db::models::LibraryRow> = visible
        .into_iter()
        .map(|library| (library.id, library))
        .collect();

    let mut result = Vec::with_capacity(ordered.len());
    for id in ordered {
        if let Some(library) = by_id.remove(&id) {
            result.push(library);
        }
    }
    if !result.is_empty() {
        let known_order: HashSet<i64> = configured_library_display_order(configuration)
            .into_iter()
            .collect();
        let mut newly_added_boxsets: Vec<emby_db::models::LibraryRow> = by_id
            .into_values()
            .filter(|lib| {
                emby_db::repo::libraries::is_system_boxsets_library(lib)
                    && !known_order.contains(&lib.id)
            })
            .collect();
        newly_added_boxsets.sort_by_key(|lib| lib.id);
        result.extend(newly_added_boxsets);
    }
    let ids = result.iter().map(|library| library.id).collect();
    (result, ids)
}

async fn user_has_visible_collections(
    state: &ApiState,
    user_id: Uuid,
    access: &UserAccessContext,
) -> AppResult<bool> {
    emby_db::repo::collections::has_any_visible_collection(
        &state.db,
        user_id,
        false,
        &access.visible_library_ids,
        access.visibility_policy(),
    )
    .await
}

async fn get_library_display_preferences(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id_str): Path<String>,
) -> AppResult<impl IntoResponse> {
    let user_id = parse_emby_path_user_id(&user_id_str)?;
    require_user_view_scope(&auth, user_id)?;
    let _ = ensure_system_boxsets_library_for_state(&state).await?;
    let configuration = user_configuration(&state, user_id).await?;
    let access = UserAccessContext::load(&state, user_id).await?;
    let allowed: HashSet<i64> = access.visible_library_ids.iter().copied().collect();
    let mut libraries = emby_db::repo::libraries::get_all(&state.db).await?;
    if libraries
        .iter()
        .any(emby_db::repo::libraries::is_system_boxsets_library)
        && !user_has_visible_collections(&state, user_id, &access).await?
    {
        libraries.retain(|lib| !emby_db::repo::libraries::is_system_boxsets_library(lib));
    }
    let (_, shown_ids) = order_displayed_libraries(libraries.clone(), &allowed, &configuration);
    let available = libraries
        .into_iter()
        .filter(|library| allowed.contains(&library.id))
        .collect::<Vec<_>>();
    let available_ids = available
        .iter()
        .map(|library| library.id)
        .collect::<Vec<_>>();
    let display_order = complete_library_display_order(&configuration, &available_ids);
    let mut by_id = available
        .into_iter()
        .map(|library| (library.id, library))
        .collect::<HashMap<_, _>>();
    let items = display_order
        .iter()
        .filter_map(|id| by_id.remove(id))
        .collect::<Vec<_>>();
    Ok(Json(json!({
        "Items": items.into_iter().map(|library| json!({
            "Id": library.id.to_string(),
            "Guid": library.id.to_string(),
            "Name": library.name,
            "CollectionType": library.r#type,
        })).collect::<Vec<_>>(),
        "OrderedViews": shown_ids.into_iter().map(|id| id.to_string()).collect::<Vec<_>>(),
        "DisplayOrder": display_order.into_iter().map(|id| id.to_string()).collect::<Vec<_>>(),
    })))
}

fn parse_library_display_ids(
    values: Vec<String>,
    field: &str,
    allowed: &HashSet<i64>,
) -> AppResult<Vec<i64>> {
    let mut seen = HashSet::new();
    let mut ids = Vec::with_capacity(values.len());
    for value in values {
        let id = parse_media_id(&value).ok_or_else(|| {
            AppError::ValidationError(format!("{field} must contain library IDs"))
        })?;
        if !allowed.contains(&id) {
            return Err(AppError::Forbidden(
                "Cannot configure a library the user cannot access".into(),
            ));
        }
        if !seen.insert(id) {
            return Err(AppError::ValidationError(format!(
                "{field} must not contain duplicate libraries"
            )));
        }
        ids.push(id);
    }
    Ok(ids)
}

async fn update_library_display_preferences(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id_str): Path<String>,
    Json(body): Json<LibraryDisplayPreferencesBody>,
) -> AppResult<impl IntoResponse> {
    let user_id = parse_emby_path_user_id(&user_id_str)?;
    require_user_view_scope(&auth, user_id)?;
    let _ = ensure_system_boxsets_library_for_state(&state).await?;
    let access = UserAccessContext::load(&state, user_id).await?;
    let allowed: HashSet<i64> = access.visible_library_ids.iter().copied().collect();
    let selected = parse_library_display_ids(body.ordered_views, "OrderedViews", &allowed)?;
    let requested_display_order =
        parse_library_display_ids(body.display_order, "DisplayOrder", &allowed)?;
    let mut libraries = emby_db::repo::libraries::get_all(&state.db).await?;
    if libraries
        .iter()
        .any(emby_db::repo::libraries::is_system_boxsets_library)
        && !user_has_visible_collections(&state, user_id, &access).await?
    {
        libraries.retain(|lib| !emby_db::repo::libraries::is_system_boxsets_library(lib));
    }
    let available_ids = libraries
        .iter()
        .filter(|library| allowed.contains(&library.id))
        .map(|library| library.id)
        .collect::<Vec<_>>();
    let selected = selected.into_iter().collect::<HashSet<_>>();
    let updated =
        emby_db::repo::users::update_configuration_with(&state.db, user_id, move |config| {
            let display_order = if requested_display_order.is_empty() {
                complete_library_display_order(config, &available_ids)
            } else {
                complete_library_order(requested_display_order, &available_ids)
            };
            let ordered = display_order
                .iter()
                .copied()
                .filter(|id| selected.contains(id))
                .collect::<Vec<_>>();
            let configuration = super::ensure_json_object(config);
            configuration.insert(
                "OrderedViews".into(),
                json!(
                    ordered
                        .into_iter()
                        .map(|id| id.to_string())
                        .collect::<Vec<_>>()
                ),
            );
            configuration.insert(
                LIBRARY_DISPLAY_ORDER_KEY.into(),
                json!(
                    display_order
                        .into_iter()
                        .map(|id| id.to_string())
                        .collect::<Vec<_>>()
                ),
            );
            configuration.insert("LinlangLibraryDisplayConfigured".into(), Value::Bool(true));
        })
        .await?;
    if !updated {
        return Err(AppError::NotFound(format!("User {user_id} not found")));
    }
    state.invalidate_user_media_read_cache(user_id).await;
    Ok(StatusCode::NO_CONTENT)
}

async fn ordered_user_view_libraries(
    state: &ApiState,
    user_id: Uuid,
    include_hidden: bool,
) -> AppResult<(
    Vec<emby_db::models::LibraryRow>,
    Vec<i64>,
    UserAccessContext,
)> {
    let _ = ensure_system_boxsets_library_for_state(state).await?;
    let access = UserAccessContext::load(state, user_id).await?;
    let configuration = user_configuration(state, user_id).await?;
    let allowed: HashSet<i64> = access.visible_library_ids.iter().copied().collect();
    let libraries = emby_db::repo::libraries::get_all(&state.db).await?;
    let (mut result, mut ids) =
        order_user_view_libraries(libraries, &allowed, &configuration, include_hidden);
    if result
        .iter()
        .any(emby_db::repo::libraries::is_system_boxsets_library)
        && !user_has_visible_collections(state, user_id, &access).await?
    {
        result.retain(|lib| !emby_db::repo::libraries::is_system_boxsets_library(lib));
        ids = result.iter().map(|lib| lib.id).collect();
    }
    Ok((result, ids, access))
}

fn home_section_id(key: &str) -> String {
    let digest = sha2::Sha256::digest(format!("linlang-home-section:{key}").as_bytes());
    hex::encode(&digest[..16])
}

fn home_section_base(
    id: String,
    name: String,
    section_type: &str,
    card_size_offset: i32,
    monitor: &[&str],
) -> Value {
    json!({
        "Name": name,
        "Id": id,
        "SectionType": section_type,
        "Monitor": monitor,
        "ItemTypes": [],
        "ExcludedFolders": [],
        "CardSizeOffset": card_size_offset,
        "IncludeNextUpInResume": false,
        "Query": {
            "StudioIds": [],
            "TagIds": [],
            "GenreIds": [],
            "CollectionTypes": [],
        },
    })
}

async fn get_home_sections(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id_str): Path<String>,
) -> AppResult<impl IntoResponse> {
    let user_id = parse_emby_path_user_id(&user_id_str)?;
    require_user_view_scope(&auth, user_id)?;

    let (libs, _, _) = ordered_user_view_libraries(&state, user_id, false).await?;
    let parent_items = collection_folder_items(&state, &libs, true).await?;

    let mut sections = Vec::with_capacity(libs.len() + 2);
    sections.push(home_section_base(
        home_section_id("userviews"),
        "我的媒体".into(),
        "userviews",
        -1,
        &[],
    ));
    sections.push(home_section_base(
        home_section_id("resume"),
        "继续观看".into(),
        "resume",
        0,
        &["videoplayback", "markplayed"],
    ));

    for (lib, parent_item) in libs.iter().zip(parent_items) {
        if emby_db::repo::libraries::is_boxsets_library(lib) {
            continue;
        }
        let mut section = home_section_base(
            home_section_id(&format!("latestmedia:{}", lib.id)),
            format!("最新{}", lib.name),
            "latestmedia",
            0,
            &["markplayed"],
        );
        if let Some(obj) = section.as_object_mut() {
            if !lib.r#type.is_empty() && lib.r#type != "mixed" {
                obj.insert("CollectionType".into(), json!(lib.r#type));
            }
            obj.insert("ParentId".into(), json!(lib.id.to_string()));
            obj.insert("ParentItem".into(), parent_item);
        }
        sections.push(section);
    }

    Ok(Json(sections))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct SectionItemsQuery {
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    start_index: Option<i64>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    limit: Option<i64>,
    fields: Option<String>,
    enable_images: Option<bool>,
    enable_image_types: Option<String>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    image_type_limit: Option<i32>,
    enable_user_data: Option<bool>,
    enable_total_record_count: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct SuggestionsQuery {
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    start_index: Option<i64>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    limit: Option<i64>,
    parent_id: Option<String>,
    include_item_types: Option<String>,
    exclude_item_types: Option<String>,
    media_types: Option<String>,
    sort_by: Option<String>,
    sort_order: Option<String>,
    filters: Option<String>,
    is_played: Option<bool>,
    is_favorite: Option<bool>,
    fields: Option<String>,
    enable_images: Option<bool>,
    enable_image_types: Option<String>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    image_type_limit: Option<i32>,
    enable_user_data: Option<bool>,
    enable_total_record_count: Option<bool>,
}

async fn get_section_items(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, section_id)): Path<(String, String)>,
    Query(q): Query<SectionItemsQuery>,
) -> AppResult<impl IntoResponse> {
    let user_id = parse_emby_path_user_id(&user_id_str)?;
    require_user_view_scope(&auth, user_id)?;

    let start = q.start_index.unwrap_or(0).max(0);
    let limit = q.limit.unwrap_or(16).max(0);
    let (libs, visible_ids, access) = ordered_user_view_libraries(&state, user_id, false).await?;
    let page = |items, total| {
        Json(paged_items_value(
            items,
            total,
            q.start_index,
            q.limit,
            q.enable_total_record_count,
        ))
    };

    if section_id.eq_ignore_ascii_case(&home_section_id("userviews")) {
        let all_items = collection_folder_items(&state, &libs, true).await?;
        let total = all_items.len() as i32;
        let paged: Vec<Value> = all_items
            .into_iter()
            .skip(start as usize)
            .take(limit as usize)
            .collect();
        return Ok(page(paged, total));
    }

    let options = ItemListOptions {
        projection: ItemProjection::Browse,
        fields: q.fields.as_deref(),
        enable_images: q.enable_images,
        enable_image_types: q.enable_image_types.as_deref(),
        image_type_limit: q.image_type_limit,
        enable_user_data: q.enable_user_data,
        include_tv_counts: false,
    };
    if section_id.eq_ignore_ascii_case(&home_section_id("resume")) {
        let (rows, total) = resume_item_page(
            &state,
            user_id,
            &access,
            ResumePage {
                library_ids: &visible_ids,
                parent_id: None,
                include_types: None,
                start,
                limit,
                enable_total_record_count: q.enable_total_record_count,
                lite_projection: options.can_use_lite_projection(),
            },
        )
        .await?;
        let items = options
            .finalize_rows(&state, rows, user_id, None, &access, None)
            .await?;
        return Ok(page(items, total));
    }

    if let Some(lib) = libs.iter().find(|lib| {
        section_id.eq_ignore_ascii_case(&home_section_id(&format!("latestmedia:{}", lib.id)))
    }) {
        if emby_db::repo::libraries::is_boxsets_library(lib) {
            return Ok(page(Vec::new(), 0));
        }
        let options = ItemListOptions {
            projection: ItemProjection::Latest,
            include_tv_counts: true,
            ..options
        };
        let virtual_config = lib.virtual_library_config();
        if let Some(vcfg) = &virtual_config
            && vcfg.mode == emby_core::virtual_library::VirtualLibraryMode::ExternalList
        {
            let filters = crate::routes::external_lists::ExternalListEvalFilters {
                start_index: start,
                limit: Some(limit),
                ..Default::default()
            };
            let (items, total) = crate::routes::external_lists::evaluate_external_list_for_library(
                &state,
                lib.id,
                vcfg.external_list_id,
                &access,
                user_id,
                &filters,
                options,
            )
            .await?;
            return Ok(page(items, total));
        }
        let query = if let Some(vcfg) = virtual_config {
            let mut query = ItemQuery {
                user_id: Some(user_id),
                start_index: start,
                limit: Some(limit),
                skip_total_count: q.enable_total_record_count == Some(false),
                collapse_media_versions: true,
                ..Default::default()
            };
            access.apply_to_item_query(&mut query);
            crate::routes::virtual_libraries::apply_virtual_library_to_item_query(
                &state,
                lib,
                &vcfg,
                &access,
                Some(user_id),
                &mut query,
                false,
            )
            .await?;
            query
        } else {
            let item_types = latest_item_types(Some(&lib.r#type), false, &[], true);
            let sort_by = if item_types.iter().any(|item_type| item_type == "Series") {
                "DateLastContentAdded,DateCreated"
            } else {
                "DateCreated"
            };
            let mut query = ItemQuery {
                library_id: Some(lib.id),
                item_types: Some(item_types),
                sort_by: Some(sort_by.into()),
                sort_order: Some("Descending".into()),
                start_index: start,
                limit: Some(limit),
                skip_total_count: q.enable_total_record_count == Some(false),
                collapse_media_versions: true,
                ..Default::default()
            };
            access.apply_to_item_query(&mut query);
            query.library_ids = None;
            query
        };
        let mut query = query;
        query.lite_projection = options.can_use_lite_projection();
        let result = emby_db::repo::items::query_items(&state.db, &query).await?;
        let items = options
            .finalize_rows(&state, result.items, user_id, None, &access, None)
            .await?;
        return Ok(page(items, result.total_count as i32));
    }

    Ok(Json(empty_items_value()))
}

async fn get_user_suggestions(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id_str): Path<String>,
    Query(q): Query<SuggestionsQuery>,
) -> AppResult<impl IntoResponse> {
    let user_id = parse_emby_path_user_id(&user_id_str)?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot access another user's suggestions".into(),
        ));
    }

    let (include_types, exclude_types, force_empty) = item_type_filters(
        q.include_item_types.as_deref(),
        q.exclude_item_types.as_deref(),
        q.media_types.as_deref(),
    );
    let filters = q.filters.as_deref();
    let is_played = played_filter(q.is_played, filters);
    let is_favorite = favorite_filter(q.is_favorite, filters);
    let is_resumable = resumable_filter(None, filters);

    let (item_type, item_types, is_folder) = if include_types.is_empty() {
        (Some("Episode".into()), None, Some(false))
    } else if include_types.len() == 1 {
        (include_types.into_iter().next(), None, None)
    } else {
        (None, Some(include_types), None)
    };
    let access = UserAccessContext::load(&state, user_id).await?;
    let mut query = ItemQuery {
        force_empty,
        user_id: Some(user_id),
        item_type,
        item_types,
        exclude_item_types: (!exclude_types.is_empty()).then_some(exclude_types),
        sort_by: q.sort_by.clone().or_else(|| Some("DateCreated".into())),
        sort_order: q.sort_order.clone().or_else(|| Some("Descending".into())),
        start_index: q.start_index.unwrap_or(0).max(0),
        limit: q.limit,
        is_folder,
        is_played,
        is_favorite,
        is_resumable,
        collapse_media_versions: true,
        skip_total_count: q.enable_total_record_count == Some(false),
        ..Default::default()
    };
    access.apply_to_item_query(&mut query);
    let options = ItemListOptions {
        projection: ItemProjection::Suggestions,
        fields: q.fields.as_deref(),
        enable_images: q.enable_images,
        enable_image_types: q.enable_image_types.as_deref(),
        image_type_limit: q.image_type_limit,
        enable_user_data: q.enable_user_data,
        include_tv_counts: false,
    };
    if let Some(pid) = q.parent_id.as_deref() {
        let parent = crate::routes::items::ResolvedParent::new(Some(pid));
        if let Some((vlib, Some(vcfg))) =
            crate::routes::items::apply_parent_or_library_filter_detailed(
                &state, &mut query, &parent, true,
            )
            .await?
        {
            if vcfg.mode == emby_core::virtual_library::VirtualLibraryMode::ExternalList {
                if force_empty {
                    return Ok(Json(empty_items_value()));
                }
                let (ext_include, ext_exclude, _) = item_type_filters(
                    q.include_item_types.as_deref(),
                    q.exclude_item_types.as_deref(),
                    q.media_types.as_deref(),
                );
                let ext_filters = crate::routes::external_lists::ExternalListEvalFilters {
                    include_item_types: ext_include,
                    exclude_item_types: ext_exclude,
                    sort_by: q.sort_by.as_deref(),
                    sort_order: q.sort_order.as_deref(),
                    is_played,
                    is_favorite,
                    is_resumable,
                    local_only: true,
                    start_index: q.start_index.unwrap_or(0).max(0),
                    limit: q.limit,
                    ..Default::default()
                };
                let (items, total) =
                    crate::routes::external_lists::evaluate_external_list_for_library(
                        &state,
                        vlib.id,
                        vcfg.external_list_id,
                        &access,
                        user_id,
                        &ext_filters,
                        options,
                    )
                    .await?;
                return Ok(Json(paged_items_value(
                    items,
                    total,
                    q.start_index,
                    q.limit,
                    q.enable_total_record_count,
                )));
            }
            if q.include_item_types.is_none() && q.media_types.is_none() {
                query.item_type = None;
                query.item_types = None;
                query.is_folder = None;
            }
            let has_explicit_client_sort =
                q.sort_by.as_deref().is_some_and(|s| !s.trim().is_empty());
            crate::routes::virtual_libraries::apply_virtual_library_to_item_query(
                &state,
                vlib,
                vcfg,
                &access,
                Some(user_id),
                &mut query,
                has_explicit_client_sort,
            )
            .await?;
        }
    }
    query.lite_projection = options.can_use_lite_projection();
    let result = emby_db::repo::items::query_items(&state.db, &query).await?;
    let items = options
        .finalize_rows(&state, result.items, user_id, None, &access, None)
        .await?;
    Ok(Json(paged_items_value(
        items,
        result.total_count as i32,
        q.start_index,
        q.limit,
        q.enable_total_record_count,
    )))
}

#[cfg(test)]
mod tests {
    use super::{
        complete_library_display_order, complete_library_order, configured_view_order,
        order_user_view_libraries, require_user_view_scope,
    };
    use crate::middleware::auth::AuthenticatedUser;
    use emby_core::error::AppError;
    use emby_db::models::LibraryRow;
    use serde_json::json;
    use std::collections::HashSet;
    use uuid::Uuid;

    #[test]
    fn empty_legacy_order_keeps_all_authorized_libraries_visible() {
        assert_eq!(
            configured_view_order(&json!({ "OrderedViews": [] })),
            (false, vec![])
        );
    }

    #[test]
    fn explicit_empty_order_hides_all_libraries() {
        assert_eq!(
            configured_view_order(&json!({
                "LinlangLibraryDisplayConfigured": true,
                "OrderedViews": [],
            })),
            (true, vec![]),
        );
    }

    #[test]
    fn order_is_deduplicated_and_accepts_decimal_library_ids() {
        let first = 10_i64;
        let second = 11_i64;
        let (configured, order) = configured_view_order(&json!({
            "OrderedViews": [first.to_string(), second.to_string(), first.to_string()],
        }));
        assert!(configured);
        assert_eq!(order, vec![first, second]);
    }

    #[test]
    fn hidden_library_keeps_its_position_in_complete_display_order() {
        let first = 10_i64;
        let hidden = 11_i64;
        let last = 12_i64;
        let available = vec![first, hidden, last];
        let configuration = json!({
            "LinlangLibraryDisplayOrder": [first.to_string(), hidden.to_string(), last.to_string()],
            "OrderedViews": [first.to_string(), last.to_string()],
        });

        assert_eq!(
            complete_library_display_order(&configuration, &available),
            vec![first, hidden, last]
        );
        assert_eq!(
            complete_library_order(vec![first, last], &available),
            vec![first, last, hidden]
        );
    }

    #[test]
    fn legacy_visible_order_seeds_the_complete_display_order() {
        let first = 10_i64;
        let second = 11_i64;
        let hidden = 12_i64;
        let available = vec![first, second, hidden];

        assert_eq!(
            complete_library_display_order(
                &json!({ "OrderedViews": [second.to_string(), first.to_string()] }),
                &available,
            ),
            vec![second, first, hidden]
        );
        assert_eq!(
            complete_library_display_order(&json!({ "OrderedViews": [second, first] }), &available,),
            vec![second, first, hidden]
        );
    }

    #[test]
    fn ordinary_user_can_only_manage_own_display_preferences() {
        let own_id = Uuid::new_v4();
        let auth = AuthenticatedUser {
            user_id: own_id,
            user_name: None,
            is_admin: false,
            is_api_key: false,
            device_id: String::new(),
            client_name: None,
            token: String::new(),
            session_id: String::new(),
        };
        assert!(require_user_view_scope(&auth, own_id).is_ok());
        assert!(matches!(
            require_user_view_scope(&auth, Uuid::new_v4()),
            Err(AppError::Forbidden(_))
        ));
    }

    #[test]
    fn include_hidden_returns_all_authorized_libraries_in_complete_display_order() {
        let make_lib = |id: i64, name: &str| LibraryRow {
            id,
            name: name.into(),
            r#type: "movies".into(),
            paths: json!([]),
            options: json!({}),
            created_at: chrono::Utc::now(),
            last_scan_at: None,
        };
        let libraries = vec![
            make_lib(10, "Alpha"),
            make_lib(11, "Hidden"),
            make_lib(12, "Omega"),
            make_lib(99, "Forbidden"),
        ];
        let allowed: HashSet<i64> = [10, 11, 12].into_iter().collect();
        let configuration = json!({
            "LinlangLibraryDisplayConfigured": true,
            "LinlangLibraryDisplayOrder": ["12", "11", "10"],
            "OrderedViews": ["12", "10"],
        });

        let (_, visible_only) =
            order_user_view_libraries(libraries.clone(), &allowed, &configuration, false);
        assert_eq!(visible_only, vec![12, 10]);

        let (_, with_hidden) = order_user_view_libraries(libraries, &allowed, &configuration, true);
        assert_eq!(with_hidden, vec![12, 11, 10]);
    }

    #[test]
    fn newly_created_system_boxsets_library_shows_by_default_until_explicitly_hidden() {
        let movies = LibraryRow {
            id: 10,
            name: "电影".into(),
            r#type: "movies".into(),
            paths: json!([]),
            options: json!({}),
            created_at: chrono::Utc::now(),
            last_scan_at: None,
        };
        let boxsets = LibraryRow {
            id: 99,
            name: "合集".into(),
            r#type: "boxsets".into(),
            paths: json!([]),
            options: json!({ "LinlangSystemBoxsets": true }),
            created_at: chrono::Utc::now(),
            last_scan_at: None,
        };
        let allowed: HashSet<i64> = [10, 99].into_iter().collect();

        // User saved display preferences before system boxsets existed -> boxsets appears.
        let before_boxsets_cfg = json!({
            "LinlangLibraryDisplayConfigured": true,
            "LinlangLibraryDisplayOrder": ["10"],
            "OrderedViews": ["10"],
        });
        let (_, shown) = order_user_view_libraries(
            vec![movies.clone(), boxsets.clone()],
            &allowed,
            &before_boxsets_cfg,
            false,
        );
        assert_eq!(shown, vec![10, 99]);

        // User explicitly unchecked boxsets -> recorded in DisplayOrder, omitted from OrderedViews.
        let explicitly_hidden_cfg = json!({
            "LinlangLibraryDisplayConfigured": true,
            "LinlangLibraryDisplayOrder": ["10", "99"],
            "OrderedViews": ["10"],
        });
        let (_, hidden) = order_user_view_libraries(
            vec![movies, boxsets],
            &allowed,
            &explicitly_hidden_cfg,
            false,
        );
        assert_eq!(hidden, vec![10]);
    }
}
