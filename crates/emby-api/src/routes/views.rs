//! UserViewsService route handlers.

use axum::{
    Json, Router,
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
};
use emby_core::error::{AppError, AppResult};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Digest;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use uuid::Uuid;

use super::access::{
    apply_tag_visibility_policy, parental_rating_limit, parse_emby_path_user_id,
    visible_library_ids,
};
use super::images::library_primary_image_tags;
use super::library::collection_folder_base_item;
use crate::middleware::auth::AuthenticatedUser;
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
    #[allow(dead_code)]
    include_hidden: Option<bool>,
}

async fn get_user_views(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id_str): Path<String>,
    Query(_q): Query<ViewsQuery>,
) -> AppResult<impl IntoResponse> {
    let user_id = parse_emby_path_user_id(&user_id_str)?;
    require_user_view_scope(&auth, user_id)?;

    let (libs, displayed_view_ids) = ordered_visible_libraries(&state, user_id).await?;
    let cache_key = format!(
        "user-views:{user_id}:libraries={}",
        hex::encode(sha2::Sha256::digest(
            displayed_view_ids
                .iter()
                .flat_map(|id| id.as_bytes().iter().copied())
                .collect::<Vec<u8>>(),
        ))
    );
    if let Some(value) = state.cached_user_media_read_json(user_id, &cache_key).await {
        return Ok(Json(value));
    }
    // A client often asks for views from several startup components.  Keep a
    // cache miss to one libraries/images query per visible-library set.
    let cache_lock = state.media_read_cache_lock(cache_key.clone());
    let _cache_lock_guard = cache_lock.lock().await;
    if let Some(value) = state.cached_user_media_read_json(user_id, &cache_key).await {
        return Ok(Json(value));
    }

    let server_id = &state.config.server_id;
    let primary_image_tags = library_primary_image_tags(
        &state,
        &libs.iter().map(|library| library.id).collect::<Vec<_>>(),
    )
    .await?;

    let mut items = Vec::with_capacity(libs.len());
    for lib in &libs {
        let primary_tag = primary_image_tags.get(&lib.id).cloned();
        items.push(collection_folder_base_item(
            server_id,
            lib,
            primary_tag,
            true,
        ));
    }

    let total = items.len() as i32;
    let value = json!({
        "Items": items,
        "TotalRecordCount": total
    });
    state
        .cache_user_media_read_json(user_id, &cache_key, &value, Duration::from_secs(60))
        .await;
    Ok(Json(value))
}

/// A user's displayed libraries are an ordered subset of the libraries their
/// policy grants. This is deliberately a view preference, not an access
/// policy: `EnabledFolders` remains the server-side authorization boundary.
const LIBRARY_DISPLAY_ORDER_KEY: &str = "LinlangLibraryDisplayOrder";

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct LibraryDisplayPreferencesBody {
    ordered_views: Vec<String>,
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

fn compact_library_id(id: Uuid) -> String {
    id.simple().to_string()
}

fn configured_view_order(configuration: &Value) -> (bool, Vec<Uuid>) {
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
        .filter_map(Value::as_str)
        .filter_map(|value| Uuid::parse_str(value).ok())
        .filter(|id| seen.insert(*id))
        .collect::<Vec<_>>();
    // Existing Emby configurations use a nonempty OrderedViews field without
    // Linlang's marker. Treat it as an intentional display configuration.
    (configured || !values.is_empty(), ordered)
}

fn configured_library_display_order(configuration: &Value) -> Vec<Uuid> {
    let Some(values) = configuration
        .get(LIBRARY_DISPLAY_ORDER_KEY)
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    values
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|value| Uuid::parse_str(value).ok())
        .filter(|id| seen.insert(*id))
        .collect()
}

fn complete_library_order(order: Vec<Uuid>, available: &[Uuid]) -> Vec<Uuid> {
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

fn complete_library_display_order(configuration: &Value, available: &[Uuid]) -> Vec<Uuid> {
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

fn order_displayed_libraries(
    libraries: Vec<emby_db::models::LibraryRow>,
    allowed: &HashSet<Uuid>,
    configuration: &Value,
) -> (Vec<emby_db::models::LibraryRow>, Vec<Uuid>) {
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
    let mut by_id: HashMap<Uuid, emby_db::models::LibraryRow> = visible
        .into_iter()
        .map(|library| (library.id, library))
        .collect();

    let mut result = Vec::with_capacity(ordered.len());
    for id in ordered {
        if let Some(library) = by_id.remove(&id) {
            result.push(library);
        }
    }
    let ids = result.iter().map(|library| library.id).collect();
    (result, ids)
}

async fn get_library_display_preferences(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id_str): Path<String>,
) -> AppResult<impl IntoResponse> {
    let user_id = parse_emby_path_user_id(&user_id_str)?;
    require_user_view_scope(&auth, user_id)?;
    let configuration = user_configuration(&state, user_id).await?;
    let allowed: HashSet<Uuid> = visible_library_ids(&state, user_id)
        .await?
        .into_iter()
        .collect();
    let libraries = emby_db::repo::libraries::get_all(&state.db).await?;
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
            "Id": library.public_id.to_string(),
            "Guid": compact_library_id(library.id),
            "Name": library.name,
            "CollectionType": library.r#type,
        })).collect::<Vec<_>>(),
        "OrderedViews": shown_ids.into_iter().map(compact_library_id).collect::<Vec<_>>(),
        "DisplayOrder": display_order.into_iter().map(compact_library_id).collect::<Vec<_>>(),
    })))
}

fn parse_library_display_ids(
    values: Vec<String>,
    field: &str,
    allowed: &HashSet<Uuid>,
) -> AppResult<Vec<Uuid>> {
    let mut seen = HashSet::new();
    let mut ids = Vec::with_capacity(values.len());
    for value in values {
        let id = Uuid::parse_str(&value).map_err(|_| {
            AppError::ValidationError(format!("{field} must contain library GUIDs"))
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
    let allowed: HashSet<Uuid> = visible_library_ids(&state, user_id)
        .await?
        .into_iter()
        .collect();
    let selected = parse_library_display_ids(body.ordered_views, "OrderedViews", &allowed)?;
    let requested_display_order =
        parse_library_display_ids(body.display_order, "DisplayOrder", &allowed)?;
    let libraries = emby_db::repo::libraries::get_all(&state.db).await?;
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
            if !config.is_object() {
                *config = json!({});
            }
            let configuration = config
                .as_object_mut()
                .expect("configuration was normalized to an object");
            configuration.insert(
                "OrderedViews".into(),
                json!(
                    ordered
                        .into_iter()
                        .map(compact_library_id)
                        .collect::<Vec<_>>()
                ),
            );
            configuration.insert(
                LIBRARY_DISPLAY_ORDER_KEY.into(),
                json!(
                    display_order
                        .into_iter()
                        .map(compact_library_id)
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

async fn ordered_visible_libraries(
    state: &ApiState,
    user_id: Uuid,
) -> AppResult<(Vec<emby_db::models::LibraryRow>, Vec<Uuid>)> {
    let visible_library_ids = visible_library_ids(state, user_id).await?;
    let configuration = user_configuration(state, user_id).await?;
    let allowed: HashSet<Uuid> = visible_library_ids.into_iter().collect();
    let libraries = emby_db::repo::libraries::get_all(&state.db).await?;
    Ok(order_displayed_libraries(
        libraries,
        &allowed,
        &configuration,
    ))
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

    let (libs, _) = ordered_visible_libraries(&state, user_id).await?;
    let primary_image_tags = library_primary_image_tags(
        &state,
        &libs.iter().map(|library| library.id).collect::<Vec<_>>(),
    )
    .await?;
    let server_id = &state.config.server_id;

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

    for lib in &libs {
        let primary_tag = primary_image_tags.get(&lib.id).cloned();
        let parent_item = collection_folder_base_item(server_id, lib, primary_tag, true);
        let mut section = home_section_base(
            home_section_id(&format!("latestmedia:{}", lib.id)),
            format!("最新{}", lib.name),
            "latestmedia",
            0,
            &["markplayed"],
        );
        if let Some(obj) = section.as_object_mut() {
            obj.insert("CollectionType".into(), json!(lib.r#type));
            obj.insert("ParentId".into(), json!(lib.public_id.to_string()));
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
    use crate::routes::items::{
        ItemListOptions, ItemProjection, finalize_item_list, latest_item_types,
        rows_to_list_dtos_with_server_id,
    };
    use emby_db::repo::items::ItemQuery;

    let user_id = parse_emby_path_user_id(&user_id_str)?;
    require_user_view_scope(&auth, user_id)?;

    let start = q.start_index.unwrap_or(0).max(0);
    let limit = q.limit.unwrap_or(16).max(0);
    let (libs, visible_ids) = ordered_visible_libraries(&state, user_id).await?;

    if section_id.eq_ignore_ascii_case(&home_section_id("userviews")) {
        let primary_image_tags = library_primary_image_tags(&state, &visible_ids).await?;
        let server_id = &state.config.server_id;
        let all_items: Vec<Value> = libs
            .iter()
            .map(|lib| {
                collection_folder_base_item(
                    server_id,
                    lib,
                    primary_image_tags.get(&lib.id).cloned(),
                    true,
                )
            })
            .collect();
        let total = all_items.len() as i32;
        let paged: Vec<Value> = all_items
            .into_iter()
            .skip(start as usize)
            .take(limit as usize)
            .collect();
        return Ok(Json(json!({
            "Items": paged,
            "TotalRecordCount": crate::query::emby_paged_total_record_count(
                q.enable_total_record_count,
                q.start_index,
                q.limit,
                total,
                paged.len(),
            )
        })));
    }

    let access = crate::routes::access::UserAccessContext::load(&state, user_id).await?;
    let rating_limit = access.parental_rating_limit;
    let policy_tags = access
        .tag_visibility_policy
        .as_ref()
        .map(|p| p.tags.as_slice());
    let policy_inclusive = access
        .tag_visibility_policy
        .as_ref()
        .is_some_and(|p| p.inclusive);

    if section_id.eq_ignore_ascii_case(&home_section_id("resume")) {
        let total = if q.enable_total_record_count == Some(false) {
            0
        } else {
            emby_db::repo::playstate::count_resume_items(
                &state.db,
                user_id,
                &visible_ids,
                None,
                None,
                rating_limit,
                policy_tags,
                policy_inclusive,
            )
            .await? as i32
        };
        let rows = emby_db::repo::playstate::get_resume_item_page(
            &state.db,
            user_id,
            &visible_ids,
            None,
            None,
            rating_limit,
            policy_tags,
            policy_inclusive,
            start,
            limit,
        )
        .await?;
        let items = rows_to_list_dtos_with_server_id(
            rows,
            Some(state.config.server_id.as_str()),
            ItemProjection::Browse,
            q.fields.as_deref(),
        );
        let items = finalize_item_list(
            &state,
            items,
            user_id,
            ItemListOptions {
                projection: ItemProjection::Browse,
                fields: q.fields.as_deref(),
                enable_images: q.enable_images,
                enable_image_types: q.enable_image_types.as_deref(),
                image_type_limit: q.image_type_limit,
                enable_user_data: q.enable_user_data,
                collapse_media_versions: false,
                include_tv_counts: false,
            },
        )
        .await?;
        return Ok(Json(json!({
            "Items": items,
            "TotalRecordCount": crate::query::emby_paged_total_record_count(
                q.enable_total_record_count,
                q.start_index,
                q.limit,
                total,
                items.len(),
            )
        })));
    }

    if let Some(lib) = libs.iter().find(|lib| {
        section_id.eq_ignore_ascii_case(&home_section_id(&format!("latestmedia:{}", lib.id)))
    }) {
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
            parental_rating_limit: rating_limit,
            skip_total_count: q.enable_total_record_count == Some(false),
            collapse_media_versions: true,
            ..Default::default()
        };
        apply_tag_visibility_policy(&state, user_id, &mut query).await?;
        let result = emby_db::repo::items::query_items(&state.db, &query).await?;
        let items = rows_to_list_dtos_with_server_id(
            result.items,
            Some(state.config.server_id.as_str()),
            ItemProjection::Latest,
            q.fields.as_deref(),
        );
        let items = finalize_item_list(
            &state,
            items,
            user_id,
            ItemListOptions {
                projection: ItemProjection::Latest,
                fields: q.fields.as_deref(),
                enable_images: q.enable_images,
                enable_image_types: q.enable_image_types.as_deref(),
                image_type_limit: q.image_type_limit,
                enable_user_data: q.enable_user_data,
                collapse_media_versions: true,
                include_tv_counts: true,
            },
        )
        .await?;
        return Ok(Json(json!({
            "Items": items,
            "TotalRecordCount": crate::query::emby_paged_total_record_count(
                q.enable_total_record_count,
                q.start_index,
                q.limit,
                result.total_count as i32,
                items.len(),
            )
        })));
    }

    Ok(Json(json!({ "Items": [], "TotalRecordCount": 0 })))
}

async fn get_user_suggestions(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id_str): Path<String>,
    Query(q): Query<SuggestionsQuery>,
) -> AppResult<impl IntoResponse> {
    use crate::routes::items::{
        ItemListOptions, ItemProjection, finalize_item_list, rows_to_list_dtos_with_server_id,
    };
    use emby_db::repo::items::ItemQuery;

    let user_id = parse_emby_path_user_id(&user_id_str)?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot access another user's suggestions".into(),
        ));
    }

    let mut include_types: Vec<String> = q
        .include_item_types
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect();
    let media_types: Vec<String> = q
        .media_types
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect();
    let mut force_empty = false;
    if !media_types.is_empty() {
        if media_types
            .iter()
            .any(|mt| mt.eq_ignore_ascii_case("Video"))
        {
            let allowed = ["Movie", "Episode", "Video", "Trailer"];
            if include_types.is_empty() {
                include_types = allowed.into_iter().map(str::to_string).collect();
            } else {
                include_types.retain(|item_type| {
                    allowed
                        .iter()
                        .any(|candidate| candidate.eq_ignore_ascii_case(item_type))
                });
                force_empty = include_types.is_empty();
            }
        } else {
            force_empty = true;
        }
    }
    let exclude_types: Vec<String> = q
        .exclude_item_types
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect();
    let filters: Vec<&str> = q
        .filters
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect();
    let is_played = q.is_played.or_else(|| {
        if filters.iter().any(|f| f.eq_ignore_ascii_case("IsPlayed")) {
            Some(true)
        } else if filters.iter().any(|f| f.eq_ignore_ascii_case("IsUnplayed")) {
            Some(false)
        } else {
            None
        }
    });
    let is_favorite = q.is_favorite.or_else(|| {
        filters
            .iter()
            .any(|f| f.eq_ignore_ascii_case("IsFavorite"))
            .then_some(true)
    });
    let is_resumable = filters
        .iter()
        .any(|f| f.eq_ignore_ascii_case("IsResumable"))
        .then_some(true);

    let (item_type, item_types, is_folder) = if include_types.is_empty() {
        (Some("Episode".into()), None, Some(false))
    } else if include_types.len() == 1 {
        (include_types.into_iter().next(), None, None)
    } else {
        (None, Some(include_types), None)
    };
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
        library_ids: Some(visible_library_ids(&state, user_id).await?),
        parental_rating_limit: parental_rating_limit(&state, user_id).await?,
        skip_total_count: q.enable_total_record_count == Some(false),
        ..Default::default()
    };
    if let Some(pid) = q.parent_id.as_deref() {
        let _ = crate::routes::items::apply_parent_or_library_filter(&state, &mut query, pid, true)
            .await?;
    }
    apply_tag_visibility_policy(&state, user_id, &mut query).await?;
    let result = emby_db::repo::items::query_items(&state.db, &query).await?;
    let items = rows_to_list_dtos_with_server_id(
        result.items,
        Some(state.config.server_id.as_str()),
        ItemProjection::Suggestions,
        q.fields.as_deref(),
    );
    let items = finalize_item_list(
        &state,
        items,
        user_id,
        ItemListOptions {
            projection: ItemProjection::Suggestions,
            fields: q.fields.as_deref(),
            enable_images: q.enable_images,
            enable_image_types: q.enable_image_types.as_deref(),
            image_type_limit: q.image_type_limit,
            enable_user_data: q.enable_user_data,
            collapse_media_versions: true,
            include_tv_counts: false,
        },
    )
    .await?;
    let total = crate::query::emby_paged_total_record_count(
        q.enable_total_record_count,
        q.start_index,
        q.limit,
        result.total_count as i32,
        items.len(),
    );
    Ok(Json(json!({
        "Items": items,
        "TotalRecordCount": total
    })))
}

#[cfg(test)]
mod tests {
    use super::{
        complete_library_display_order, complete_library_order, configured_view_order,
        require_user_view_scope,
    };
    use crate::middleware::auth::AuthenticatedUser;
    use emby_core::error::AppError;
    use serde_json::json;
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
    fn order_is_deduplicated_and_accepts_compact_guids() {
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let (configured, order) = configured_view_order(&json!({
            "OrderedViews": [first.simple().to_string(), second.to_string(), first.to_string()],
        }));
        assert!(configured);
        assert_eq!(order, vec![first, second]);
    }

    #[test]
    fn hidden_library_keeps_its_position_in_complete_display_order() {
        let first = Uuid::new_v4();
        let hidden = Uuid::new_v4();
        let last = Uuid::new_v4();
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
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let hidden = Uuid::new_v4();
        let available = vec![first, second, hidden];

        assert_eq!(
            complete_library_display_order(
                &json!({ "OrderedViews": [second.to_string(), first.to_string()] }),
                &available,
            ),
            vec![second, first, hidden]
        );
    }

    #[test]
    fn ordinary_user_can_only_manage_own_display_preferences() {
        let own_id = Uuid::new_v4();
        let auth = AuthenticatedUser {
            user_id: own_id,
            is_admin: false,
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
}
