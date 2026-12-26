//! LibraryService + LibraryStructureService route handlers.

use axum::{
    Json, Router,
    extract::{Extension, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use emby_core::{
    error::{AppError, AppResult},
    state::{FsEvent, FsEventKind},
};
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) use emby_app::library_helpers::{
    create_library_options, options_with_path_infos, stored_path_info, updated_library_options,
    validate_library_paths,
};
use emby_app::library_helpers::{
    library_paths, stored_path_infos, update_path_info, validate_added_library_path,
    virtual_folder_library_options,
};
pub use emby_app::types::emby_date;
pub(crate) use emby_app::types::stable_tag;

use super::images::library_primary_image_tags;
use crate::middleware::auth::AuthenticatedUser;
use crate::routes::access::{
    UserAccessContext, emby_guid_format_error, emby_object_ref_error, require_admin,
};
use crate::state::ApiState;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Library/Refresh", post(refresh_library))
        .route("/Library/Media/Updated", post(media_updated))
        .route("/Library/MediaFolders", get(get_media_folders))
        .route("/Library/PhysicalPaths", get(get_physical_paths))
        .route(
            "/Library/SelectableMediaFolders",
            get(get_selectable_folders),
        )
        .route("/Library/Movies/Added", post(media_updated))
        .route("/Library/Series/Added", post(media_updated))
        .route("/Library/Movies/Updated", post(media_updated))
        .route("/Library/Series/Updated", post(media_updated))
        .route("/Library/VirtualFolders/Query", get(query_virtual_folders))
        .route(
            "/Library/VirtualFolders",
            get(get_virtual_folders)
                .post(create_virtual_folder)
                .delete(delete_virtual_folder),
        )
        .route(
            "/Library/VirtualFolders/Delete",
            post(delete_virtual_folder),
        )
        .route("/Library/VirtualFolders/Name", post(rename_virtual_folder))
        .route(
            "/Library/VirtualFolders/Paths",
            post(add_virtual_folder_path).delete(remove_virtual_folder_path),
        )
        .route(
            "/Library/VirtualFolders/Paths/Update",
            post(update_virtual_folder_path),
        )
        .route(
            "/Library/VirtualFolders/Paths/Delete",
            post(remove_virtual_folder_path_post),
        )
        .route(
            "/Library/VirtualFolders/LibraryOptions",
            post(update_library_options),
        )
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct RefreshLibraryQuery {
    directory: Option<String>,
    // Clients receive a library's stable public numeric ID. Accept UUIDs too
    // for internal callers, then resolve both forms through the shared lookup.
    // Deserializing directly as UUID used to silently discard a numeric ID and
    // turn a single-library refresh into an accidental full refresh.
    library_id: Option<String>,
}

async fn refresh_library(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(query): Query<RefreshLibraryQuery>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let directory = query
        .directory
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from);
    if let Some(library_id) = query.library_id.as_deref() {
        let library = virtual_folder_by_id(&state, library_id).await?;
        if library.is_virtual() || emby_db::repo::libraries::is_boxsets_library(&library) {
            return Ok(StatusCode::NO_CONTENT);
        }
        enqueue_library_refresh(
            &state,
            Some(library.id),
            directory.unwrap_or_else(|| std::path::PathBuf::from("/")),
        )
        .await?;
    } else if let Some(directory) = directory {
        let libraries = emby_db::repo::libraries::get_all(&state.db).await?;
        for library_id in libraries_for_media_path(&libraries, &directory) {
            enqueue_library_refresh(&state, Some(library_id), directory.clone()).await?;
        }
    } else {
        enqueue_library_refresh(&state, None, std::path::PathBuf::from("/")).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn enqueue_library_refresh(
    state: &ApiState,
    library_id: Option<i64>,
    path: impl Into<std::path::PathBuf>,
) -> AppResult<()> {
    state
        .fs_event_tx
        .send(FsEvent {
            library_id,
            path: path.into(),
            kind: FsEventKind::ManualRefresh,
        })
        .await
        .map_err(|_| AppError::ServiceUnavailable("媒体库扫描队列暂不可用".into()))
}

fn refresh_requested(query_value: Option<bool>, body: &Value) -> bool {
    query_value.unwrap_or_else(|| {
        body.get("RefreshLibrary")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    })
}

async fn media_updated(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let libraries = load_visible_libraries(&state, auth.user_id).await?;

    if let Some(updates) = body.get("Updates").and_then(|v| v.as_array()) {
        for update in updates {
            let Some(path_str) = update
                .get("Path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|path| !path.is_empty())
            else {
                continue;
            };
            let kind = media_update_kind(update.get("UpdateType").and_then(Value::as_str));
            for library_id in libraries_for_media_path(&libraries, std::path::Path::new(path_str)) {
                state
                    .fs_event_tx
                    .send(FsEvent {
                        library_id: Some(library_id),
                        path: std::path::PathBuf::from(path_str),
                        kind: kind.clone(),
                    })
                    .await
                    .map_err(|_| AppError::ServiceUnavailable("媒体库扫描队列暂不可用".into()))?;
            }
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

fn media_update_kind(update_type: Option<&str>) -> FsEventKind {
    match update_type
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "created" | "added" => FsEventKind::Created,
        "deleted" | "removed" => FsEventKind::Deleted,
        _ => FsEventKind::Modified,
    }
}

fn libraries_for_media_path(
    libraries: &[emby_db::models::LibraryRow],
    media_path: &std::path::Path,
) -> Vec<i64> {
    let mut matches = std::collections::HashSet::new();
    for library in libraries {
        let Some(paths) = library.paths.as_array() else {
            continue;
        };
        if paths.iter().filter_map(Value::as_str).any(|root| {
            let root = root.trim();
            !root.is_empty() && media_path.starts_with(std::path::Path::new(root))
        }) {
            matches.insert(library.id);
        }
    }
    let mut matches: Vec<_> = matches.into_iter().collect();
    matches.sort_unstable();
    matches
}

async fn get_media_folders(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    let libs = load_visible_libraries(&state, auth.user_id).await?;
    let items = collection_folder_items(&state, &libs, false).await?;
    let total = items.len();
    Ok(Json(json!({ "Items": items, "TotalRecordCount": total })))
}

pub(crate) async fn ensure_system_boxsets_library_for_state(
    state: &ApiState,
) -> AppResult<Option<emby_db::models::LibraryRow>> {
    let (row, created) = emby_db::repo::libraries::ensure_system_boxsets_library(&state.db).await?;
    if let Some(ref lib) = row
        && created
    {
        state
            .inner
            .cache_media_resource_kind(lib.id, emby_core::state::MediaResourceKind::Library);
        state.invalidate_all_visible_library_ids().await;
        state.notify_library_watchers();
    }
    Ok(row)
}

pub(crate) async fn load_visible_libraries(
    state: &ApiState,
    user_id: uuid::Uuid,
) -> AppResult<Vec<emby_db::models::LibraryRow>> {
    let _ = ensure_system_boxsets_library_for_state(state).await?;
    let access = UserAccessContext::load(state, user_id).await?;
    let visible: std::collections::HashSet<i64> =
        access.visible_library_ids.iter().copied().collect();
    let mut libraries = emby_db::repo::libraries::get_all(&state.db).await?;
    libraries.retain(|library| visible.contains(&library.id));
    if libraries
        .iter()
        .any(emby_db::repo::libraries::is_system_boxsets_library)
    {
        let has_collections = emby_db::repo::collections::has_any_visible_collection(
            &state.db,
            user_id,
            user_id.is_nil(),
            &access.visible_library_ids,
            access.visibility_policy(),
        )
        .await?;
        if !has_collections {
            libraries
                .retain(|library| !emby_db::repo::libraries::is_system_boxsets_library(library));
        }
    }
    Ok(libraries)
}

pub(crate) async fn collection_folder_items(
    state: &ApiState,
    libraries: &[emby_db::models::LibraryRow],
    include_user_data: bool,
) -> AppResult<Vec<Value>> {
    let ids = libraries
        .iter()
        .map(|library| library.id)
        .collect::<Vec<_>>();
    let primary_tags = library_primary_image_tags(state, &ids).await?;
    Ok(libraries
        .iter()
        .map(|library| {
            collection_folder_base_item(
                &state.config.server_id,
                library,
                primary_tags.get(&library.id).cloned(),
                include_user_data,
            )
        })
        .collect())
}

pub(crate) fn collection_folder_base_item(
    server_id: &str,
    lib: &emby_db::models::LibraryRow,
    primary_tag: Option<String>,
    include_user_data: bool,
) -> Value {
    let id = lib.id.to_string();
    let mut item = serde_json::Map::new();
    item.insert("Name".into(), json!(lib.name));
    item.insert("ServerId".into(), json!(server_id));
    item.insert("Id".into(), json!(id));
    item.insert("Guid".into(), json!(id));
    item.insert("Etag".into(), json!(stable_tag(&format!("library:{id}"))));
    item.insert("DateCreated".into(), json!(emby_date(lib.created_at)));
    item.insert("DateModified".into(), json!("0001-01-01T00:00:00.0000000Z"));
    item.insert("CanDelete".into(), json!(false));
    item.insert("CanDownload".into(), json!(false));
    item.insert("PresentationUniqueKey".into(), json!(id));
    item.insert("SortName".into(), json!(lib.name));
    item.insert("ForcedSortName".into(), json!(lib.name));
    item.insert("ExternalUrls".into(), json!([]));
    item.insert("Taglines".into(), json!([]));
    item.insert("RemoteTrailers".into(), json!([]));
    item.insert("ProviderIds".into(), json!({}));
    item.insert("IsFolder".into(), json!(true));
    item.insert("ParentId".into(), json!("2"));
    item.insert("Type".into(), json!("CollectionFolder"));
    if include_user_data {
        item.insert(
            "UserData".into(),
            json!({
                "PlaybackPositionTicks": 0,
                "IsFavorite": false,
                "Played": false,
            }),
        );
    }
    item.insert("DisplayPreferencesId".into(), json!(id));
    item.insert("PrimaryImageAspectRatio".into(), json!(16.0 / 9.0));
    if !lib.r#type.is_empty() && lib.r#type != "mixed" {
        item.insert("CollectionType".into(), json!(lib.r#type));
    }
    item.insert(
        "ImageTags".into(),
        primary_tag
            .map(|tag| json!({ "Primary": tag }))
            .unwrap_or_else(|| json!({})),
    );
    item.insert("BackdropImageTags".into(), json!([]));
    item.insert("LockedFields".into(), json!([]));
    item.insert("LockData".into(), json!(false));
    Value::Object(item)
}

async fn get_physical_paths(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let libs = emby_db::repo::libraries::get_all(&state.db).await?;
    let mut paths: Vec<String> = Vec::new();
    for lib in &libs {
        if let Some(arr) = lib.paths.as_array() {
            for p in arr {
                if let Some(s) = p.as_str() {
                    paths.push(s.to_string());
                }
            }
        }
    }
    Ok(Json(paths))
}

async fn get_selectable_folders(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let libs = emby_db::repo::libraries::get_all(&state.db).await?;
    let items: Vec<Value> = libs
        .iter()
        .map(|lib| {
            let sub_folders: Vec<Value> = lib
                .paths
                .as_array()
                .map(|paths| {
                    paths
                        .iter()
                        .enumerate()
                        .filter_map(|(idx, path)| {
                            let path = path.as_str()?;
                            Some(json!({
                                "Name": std::path::Path::new(path)
                                    .file_name()
                                    .and_then(|v| v.to_str())
                                    .unwrap_or(path),
                                "Id": format!("{}:{idx}", lib.id),
                                "Path": path,
                                "IsUserAccessConfigurable": true,
                            }))
                        })
                        .collect()
                })
                .unwrap_or_default();
            json!({
                "Name": lib.name,
                "Id": lib.id.to_string(),
                "Guid": lib.id.to_string(),
                "SubFolders": sub_folders,
                "IsUserAccessConfigurable": true,
            })
        })
        .collect();
    Ok(Json(items))
}

async fn build_virtual_folder_items(state: &ApiState) -> AppResult<Vec<Value>> {
    let _ = ensure_system_boxsets_library_for_state(state).await?;
    let mut libs = emby_db::repo::libraries::get_all(&state.db).await?;
    if libs
        .iter()
        .any(emby_db::repo::libraries::is_system_boxsets_library)
        && !emby_db::repo::collections::exists_any(&state.db).await?
    {
        libs.retain(|lib| !emby_db::repo::libraries::is_system_boxsets_library(lib));
    }
    let primary_image_tags = library_primary_image_tags(
        state,
        &libs.iter().map(|library| library.id).collect::<Vec<_>>(),
    )
    .await?;
    let mut items = Vec::with_capacity(libs.len());
    for lib in &libs {
        let primary_image = primary_image_tags
            .get(&lib.id)
            .map(|tag| (lib.id.to_string(), tag.clone()));
        let mut folder = serde_json::Map::new();
        folder.insert("Name".into(), json!(lib.name));
        folder.insert("Id".into(), json!(lib.id.to_string()));
        folder.insert("Guid".into(), json!(lib.id.to_string()));
        folder.insert("CollectionType".into(), json!(lib.r#type));
        folder.insert(
            "Locations".into(),
            json!(
                lib.paths
                    .as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>())
                    .unwrap_or_default()
            ),
        );
        folder.insert(
            "LibraryOptions".into(),
            virtual_folder_library_options(&lib.options, &lib.r#type, &lib.paths),
        );
        folder.insert("ItemId".into(), json!(lib.id.to_string()));
        if lib.is_virtual() || emby_db::repo::libraries::is_boxsets_library(lib) {
            folder.insert("IsVirtual".into(), json!(true));
            if let Some(cfg) = lib.virtual_library_config() {
                folder.insert(
                    "VirtualLibraryConfig".into(),
                    json!(crate::routes::virtual_libraries::config_to_dto(&cfg)),
                );
            }
        }
        if let Some((primary_item_id, primary_tag)) = primary_image {
            folder.insert("PrimaryImageItemId".into(), json!(primary_item_id));
            folder.insert("PrimaryImageTag".into(), json!(primary_tag));
        }
        items.push(Value::Object(folder));
    }
    Ok(items)
}

async fn get_virtual_folders(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    Ok(Json(build_virtual_folder_items(&state).await?))
}

async fn query_virtual_folders(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let items = build_virtual_folder_items(&state).await?;
    let total = items.len() as i64;
    Ok(Json(json!({ "Items": items, "TotalRecordCount": total })))
}

fn required_path_error(parameter: &str) -> AppError {
    AppError::PlainText {
        status: StatusCode::BAD_REQUEST,
        message: format!("Value cannot be null. (Parameter '{parameter}')"),
    }
}

async fn virtual_folder_by_id(
    state: &ApiState,
    id_str: &str,
) -> AppResult<emby_db::models::LibraryRow> {
    let trimmed = id_str.trim();
    let id = trimmed
        .parse::<i64>()
        .map_err(|_| emby_guid_format_error())?;
    let library = if crate::resource_ids::parse_media_id(trimmed).is_some() {
        emby_db::repo::libraries::get_by_id(&state.db, id).await?
    } else {
        None
    };
    library.ok_or_else(emby_object_ref_error)
}

fn body_id_string(body: &Value) -> Option<String> {
    match body.get("Id") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => n.as_i64().map(|id| id.to_string()),
        _ => None,
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct CreateVirtualFolderQuery {
    name: Option<String>,
    collection_type: Option<String>,
    refresh_library: Option<bool>,
}

async fn create_virtual_folder(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<CreateVirtualFolderQuery>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let name = q
        .name
        .or_else(|| body.get("Name").and_then(|v| v.as_str()).map(String::from))
        .ok_or_else(|| AppError::ValidationError("Name is required".into()))?;
    let collection_type = q
        .collection_type
        .or_else(|| {
            body.get("CollectionType")
                .and_then(|v| v.as_str())
                .map(String::from)
        })
        .unwrap_or_else(|| "movies".into());
    let paths = body.get("Paths").map(library_paths).unwrap_or_default();
    if collection_type.eq_ignore_ascii_case("boxsets") && !paths.is_empty() {
        return Err(AppError::ValidationError(
            "合集媒体库不支持管理物理目录".into(),
        ));
    }
    validate_library_paths(&paths).await?;
    let options = options_with_path_infos(
        &create_library_options(body.get("LibraryOptions"), &collection_type),
        paths
            .iter()
            .map(|path| stored_path_info(path, None))
            .collect(),
    );
    let refresh_library = refresh_requested(q.refresh_library, &body);
    let id = emby_db::repo::libraries::insert(
        &state.db,
        &name,
        &collection_type,
        &json!(paths),
        &options,
    )
    .await?;
    state.invalidate_all_visible_library_ids().await;
    state.notify_library_watchers();
    if refresh_library {
        enqueue_library_refresh(&state, Some(id), std::path::PathBuf::from("/")).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct DeleteVirtualFolderQuery {
    name: Option<String>,
    id: Option<String>,
    refresh_library: Option<bool>,
}

async fn delete_virtual_folder(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<DeleteVirtualFolderQuery>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let id_str = q.id.as_deref().ok_or_else(emby_object_ref_error)?;
    let library = virtual_folder_by_id(&state, id_str).await?;
    if emby_db::repo::libraries::is_system_boxsets_library(&library) {
        return Err(AppError::ValidationError(
            "系统合集媒体库不支持手动删除".into(),
        ));
    }
    let removed_images = emby_db::repo::libraries::delete(&state.db, library.id).await?;
    state.invalidate_media_resource_kind(library.id);
    crate::routes::images::remove_unreferenced_image_paths(&state, &removed_images).await;
    state.invalidate_all_visible_library_ids().await;
    state.invalidate_media_read_cache().await;
    state.notify_library_watchers();
    Ok(StatusCode::NO_CONTENT)
}

async fn rename_virtual_folder(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let id_str = body_id_string(&body).ok_or_else(emby_guid_format_error)?;
    let library = virtual_folder_by_id(&state, &id_str).await?;
    if let Some(new_name) = body.get("NewName").and_then(Value::as_str) {
        emby_db::repo::libraries::update(&state.db, library.id, Some(new_name), None, None).await?;
        if library.is_virtual() {
            let trimmed = new_name.trim();
            if !trimmed.is_empty() {
                let _ = emby_db::repo::external_lists::update_name_by_target_library_id(
                    &state.db, library.id, trimmed,
                )
                .await?;
            }
        }
        state.invalidate_media_read_cache().await;
        state.notify_library_watchers();
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn add_virtual_folder_path(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let id_str = body_id_string(&body).ok_or_else(emby_guid_format_error)?;
    let library = virtual_folder_by_id(&state, &id_str).await?;
    if library.is_virtual() {
        return Err(AppError::ValidationError(
            "虚拟媒体库不支持管理物理目录".into(),
        ));
    }
    if emby_db::repo::libraries::is_boxsets_library(&library) {
        return Err(AppError::ValidationError(
            "合集媒体库不支持管理物理目录".into(),
        ));
    }
    let supplied_path_info = body.get("PathInfo").filter(|value| !value.is_null());
    let path = match supplied_path_info {
        Some(path_info) => path_info
            .get("Path")
            .and_then(Value::as_str)
            .ok_or_else(|| required_path_error("path"))?,
        None => body
            .get("Path")
            .and_then(Value::as_str)
            .ok_or_else(|| required_path_error("path"))?,
    };
    validate_added_library_path(path).await?;

    let updated = emby_db::repo::libraries::update_locked_with(&state.db, library.id, |locked| {
        let mut paths = library_paths(&locked.paths);
        let mut path_infos = stored_path_infos(&paths, &locked.options);
        paths.push(path.to_owned());
        path_infos.push(stored_path_info(path, supplied_path_info));
        let options = options_with_path_infos(&locked.options, path_infos);
        Ok(Some((Some(json!(paths)), Some(options))))
    })
    .await?;
    if updated.is_none() {
        return Err(emby_object_ref_error());
    }
    state.notify_library_watchers();
    if body
        .get("RefreshLibrary")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        enqueue_library_refresh(&state, Some(library.id), path).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_virtual_folder_path(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<RemovePathQuery>,
    body: Option<Json<Value>>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    // openapi.json: DELETE /Library/VirtualFolders/Paths — params in query or body
    let refresh_library = body
        .as_ref()
        .map(|body| refresh_requested(q.refresh_library, body))
        .unwrap_or_else(|| q.refresh_library.unwrap_or(false));
    let id_str =
        q.id.clone()
            .or_else(|| body.as_ref().and_then(|b| body_id_string(b)));
    let path_str = q.path.as_deref().or_else(|| {
        body.as_ref()
            .and_then(|b| b.get("Path").and_then(|v| v.as_str()))
    });

    let id_str = id_str.ok_or_else(emby_object_ref_error)?;
    let path = path_str.ok_or_else(|| required_path_error("mediaPath"))?;
    let library = virtual_folder_by_id(&state, &id_str).await?;
    if library.is_virtual() {
        return Err(AppError::ValidationError(
            "虚拟媒体库不支持管理物理目录".into(),
        ));
    }
    if emby_db::repo::libraries::is_boxsets_library(&library) {
        return Err(AppError::ValidationError(
            "合集媒体库不支持管理物理目录".into(),
        ));
    }
    let updated = emby_db::repo::libraries::update_locked_with(&state.db, library.id, |locked| {
        let existing_paths = library_paths(&locked.paths);
        let existing_infos = stored_path_infos(&existing_paths, &locked.options);
        let mut paths = Vec::new();
        let mut path_infos = Vec::new();
        for (index, existing_path) in existing_paths.iter().enumerate() {
            if existing_path != path {
                paths.push(existing_path.clone());
                path_infos.push(existing_infos[index].clone());
            }
        }
        let options = options_with_path_infos(&locked.options, path_infos);
        Ok(Some((Some(json!(paths)), Some(options))))
    })
    .await?;
    if updated.is_none() {
        return Err(emby_object_ref_error());
    }
    state.notify_library_watchers();
    if refresh_library {
        enqueue_library_refresh(&state, Some(library.id), path).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct RemovePathQuery {
    id: Option<String>,
    path: Option<String>,
    refresh_library: Option<bool>,
}

async fn remove_virtual_folder_path_post(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    remove_virtual_folder_path(
        State(state),
        Extension(auth),
        Query(RemovePathQuery {
            id: body_id_string(&body),
            path: body.get("Path").and_then(|v| v.as_str()).map(String::from),
            refresh_library: body.get("RefreshLibrary").and_then(Value::as_bool),
        }),
        Some(Json(body)),
    )
    .await
}

async fn update_virtual_folder_path(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let id_str = body_id_string(&body).ok_or_else(emby_object_ref_error)?;
    let library = virtual_folder_by_id(&state, &id_str).await?;
    if library.is_virtual() {
        return Err(AppError::ValidationError(
            "虚拟媒体库不支持管理物理目录".into(),
        ));
    }
    if emby_db::repo::libraries::is_boxsets_library(&library) {
        return Err(AppError::ValidationError(
            "合集媒体库不支持管理物理目录".into(),
        ));
    }
    let path_info = body
        .get("PathInfo")
        .ok_or_else(|| required_path_error("path"))?;
    let Some(path) = path_info.get("Path").and_then(Value::as_str) else {
        return Ok(StatusCode::NO_CONTENT);
    };
    let updated = emby_db::repo::libraries::update_locked_with(&state.db, library.id, |locked| {
        let paths = library_paths(&locked.paths);
        let Some(index) = paths.iter().position(|existing_path| existing_path == path) else {
            return Ok(None);
        };
        let mut path_infos = stored_path_infos(&paths, &locked.options);
        update_path_info(&mut path_infos[index], path_info);
        let options = options_with_path_infos(&locked.options, path_infos);
        Ok(Some((None, Some(options))))
    })
    .await?;
    if updated == Some(true) {
        state.notify_library_watchers();
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn update_library_options(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let id_str = body_id_string(&body).ok_or_else(emby_guid_format_error)?;
    let library = virtual_folder_by_id(&state, &id_str).await?;
    if let Some(options) = body.get("LibraryOptions") {
        let updated =
            emby_db::repo::libraries::update_locked_with(&state.db, library.id, |locked| {
                let persisted_options = updated_library_options(options, &locked.r#type);
                let persisted_options = options_with_path_infos(
                    &persisted_options,
                    stored_path_infos(&library_paths(&locked.paths), &locked.options),
                );
                Ok(Some((None, Some(persisted_options))))
            })
            .await?;
        if updated.is_none() {
            return Err(emby_object_ref_error());
        }
        state.notify_library_watchers();
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::{
        RefreshLibraryQuery, create_library_options, emby_date, libraries_for_media_path,
        media_update_kind, options_with_path_infos, refresh_requested, stored_path_infos,
        update_path_info, updated_library_options, virtual_folder_library_options,
    };
    use chrono::{TimeZone, Timelike, Utc};
    use emby_app::library_helpers::public_path_infos;
    use emby_core::state::FsEventKind;
    use emby_db::models::LibraryRow;
    use serde_json::json;

    fn library(id: i64, paths: serde_json::Value) -> LibraryRow {
        LibraryRow {
            id,
            name: "test".into(),
            r#type: "movies".into(),
            paths,
            options: json!({}),
            created_at: Utc::now(),
            last_scan_at: None,
        }
    }

    #[test]
    fn fresh_library_options_use_embys_empty_provider_response_shape() {
        let persisted = create_library_options(None, "movies");
        let response = virtual_folder_library_options(&persisted, "movies", &json!([]));
        let internal = crate::routes::system::effective_library_options(&persisted, "movies");

        assert_eq!(response["TypeOptions"], json!([]));
        assert_eq!(response["DisabledSubtitleFetchers"], json!([]));
        assert!(response.get("PreferredMetadataLanguage").is_none());
        assert_eq!(internal["TypeOptions"][0]["Type"], json!("Movie"));
    }

    #[test]
    fn partial_library_options_update_uses_embys_fresh_option_shape() {
        let persisted =
            updated_library_options(&json!({ "EnableRealtimeMonitor": false }), "movies");
        let response = virtual_folder_library_options(&persisted, "movies", &json!([]));

        assert_eq!(response["EnableRealtimeMonitor"], json!(false));
        assert_eq!(response["TypeOptions"], json!([]));
        assert_eq!(response["DisabledSubtitleFetchers"], json!([]));
        assert!(response.get("PreferredMetadataLanguage").is_none());
        assert!(response.get("ContentType").is_none());
    }

    #[test]
    fn media_path_infos_follow_locations_and_redact_credentials() {
        let paths = vec!["/tmp".to_owned(), "/tmp".to_owned(), "/var".to_owned()];
        let options = json!({
            "PathInfos": [
                { "Path": "/wrong", "NetworkPath": "//first", "Username": "user", "Password": "secret" },
                { "Path": "/wrong" },
                { "Path": "/wrong", "NetworkPath": "" }
            ]
        });

        let stored = stored_path_infos(&paths, &options);
        assert_eq!(stored[0]["Path"], json!("/tmp"));
        assert_eq!(stored[0]["Username"], json!("user"));
        assert_eq!(stored[2]["NetworkPath"], json!(""));
        assert_eq!(
            json!(public_path_infos(&paths, &options)),
            json!([
                { "Path": "/tmp", "NetworkPath": "//first" },
                { "Path": "/tmp" },
                { "Path": "/var", "NetworkPath": "" }
            ])
        );

        let persisted = options_with_path_infos(&json!({ "Other": true }), stored);
        assert_eq!(persisted["PathInfos"][1]["Path"], json!("/tmp"));
        assert_eq!(persisted["Other"], json!(true));
    }

    #[test]
    fn media_path_edits_preserve_omitted_credentials_and_allow_explicit_changes() {
        let mut info = json!({
            "Path": "/media", "NetworkPath": "//old", "Username": "user", "Password": "secret"
        });
        update_path_info(
            &mut info,
            &json!({ "Path": "/media", "NetworkPath": "//new" }),
        );
        assert_eq!(info["NetworkPath"], "//new");
        assert_eq!(info["Username"], "user");
        assert_eq!(info["Password"], "secret");

        update_path_info(&mut info, &json!({ "Password": "replacement" }));
        assert_eq!(info["Username"], "user");
        assert_eq!(info["Password"], "replacement");
        update_path_info(&mut info, &json!({ "Username": "other" }));
        assert_eq!(info["Username"], "other");
        assert_eq!(info["Password"], "replacement");

        update_path_info(&mut info, &json!({ "Username": "", "Password": null }));
        assert_eq!(info, json!({ "Path": "/media", "NetworkPath": "//new" }));
    }

    #[test]
    fn media_update_path_targets_only_containing_libraries() {
        let movies = 10_i64;
        let shows = 11_i64;
        let duplicate_root = 12_i64;
        let libraries = vec![
            library(movies, json!(["/media/movies"])),
            library(shows, json!(["/media/shows"])),
            library(
                duplicate_root,
                json!(["/media/movies", "/media/movies/duplicates"]),
            ),
        ];

        assert_eq!(
            libraries_for_media_path(
                &libraries,
                std::path::Path::new("/media/movies/Fight Club (1999).mkv")
            ),
            vec![movies, duplicate_root]
        );
        assert!(
            libraries_for_media_path(&libraries, std::path::Path::new("/media/movie-trailers"))
                .is_empty()
        );
        assert!(
            libraries_for_media_path(&libraries, std::path::Path::new("/unknown/file.mkv"))
                .is_empty()
        );
    }

    #[test]
    fn media_update_type_maps_to_filesystem_event() {
        assert!(matches!(
            media_update_kind(Some("Created")),
            FsEventKind::Created
        ));
        assert!(matches!(
            media_update_kind(Some("Modified")),
            FsEventKind::Modified
        ));
        assert!(matches!(
            media_update_kind(Some("Deleted")),
            FsEventKind::Deleted
        ));
        assert!(matches!(media_update_kind(None), FsEventKind::Modified));
    }

    #[test]
    fn refresh_library_accepts_body_and_query_forms() {
        assert!(refresh_requested(None, &json!({ "RefreshLibrary": true })));
        assert!(refresh_requested(Some(true), &json!({})));
        assert!(!refresh_requested(None, &json!({})));
        assert!(!refresh_requested(
            Some(false),
            &json!({ "RefreshLibrary": true })
        ));
    }

    #[test]
    fn refresh_library_query_accepts_an_explicit_library_id() {
        let query: RefreshLibraryQuery =
            serde_urlencoded::from_str("LibraryId=42&Directory=%2Fmedia%2Ftv").unwrap();

        assert_eq!(query.library_id.as_deref(), Some("42"));
        assert_eq!(query.directory.as_deref(), Some("/media/tv"));
    }

    #[test]
    fn refresh_library_query_preserves_public_library_id() {
        let query: RefreshLibraryQuery = serde_urlencoded::from_str("LibraryId=106070").unwrap();

        assert_eq!(query.library_id.as_deref(), Some("106070"));
    }

    #[test]
    fn emby_date_uses_reference_tick_precision() {
        let midnight = Utc.with_ymd_and_hms(2026, 4, 1, 0, 0, 0).unwrap();
        assert_eq!(emby_date(midnight), "2026-04-01T00:00:00.0000000Z");

        let with_fraction = Utc
            .with_ymd_and_hms(2026, 7, 11, 0, 54, 5)
            .unwrap()
            .with_nanosecond(57_224_100)
            .unwrap();
        assert_eq!(emby_date(with_fraction), "2026-07-11T00:54:05.0572241Z");
    }
}
