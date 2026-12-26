//! Item deletion, version deletion, bulk deletion, DeleteInfo, and STRM deep delete.

use axum::{
    Json,
    body::Bytes,
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
};
use emby_app::library_helpers::LibraryRoots;
use emby_core::{
    error::{AppError, AppResult},
    state::WsMessage,
};
use emby_media::strm::{MediaSource, read_strm_file, resolve_strm_target};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::ErrorKind,
    path::{Path as FsPath, PathBuf},
};
use uuid::Uuid;

use super::query::{BulkMediaIdsQuery, csv_media_ids, parse_item_resource_id};
use crate::middleware::auth::AuthenticatedUser;
use crate::resource_ids::parse_media_id;
use crate::routes::access::{emby_object_ref_error, policy_allows, require_item_row_access};
use crate::state::ApiState;

pub(super) async fn require_content_deletion(
    state: &ApiState,
    auth: &AuthenticatedUser,
) -> AppResult<()> {
    // An unbound API key is administrator-authenticated for most routes, but
    // Emby still requires a real user with content deletion enabled here.
    if auth.user_id.is_nil() || !policy_allows(state, auth.user_id, "EnableContentDeletion").await?
    {
        return Err(AppError::PlainText {
            status: StatusCode::BAD_REQUEST,
            message: "Item cannot be deleted".into(),
        });
    }
    Ok(())
}

pub(super) async fn item_tree_paths(
    state: &ApiState,
    item_id: i64,
    is_folder: bool,
    item_path: Option<&str>,
) -> AppResult<Vec<String>> {
    if !is_folder {
        return Ok(item_path.into_iter().map(str::to_string).collect());
    }
    emby_db::repo::items::get_item_tree_paths(&state.db, item_id).await
}

pub(super) async fn item_tree_ids(
    state: &ApiState,
    item_id: i64,
    is_folder: bool,
) -> AppResult<Vec<i64>> {
    if !is_folder {
        return Ok(vec![item_id]);
    }
    emby_db::repo::items::get_item_tree_ids(&state.db, item_id).await
}

pub(super) fn is_remote_item_path(path: &str) -> bool {
    emby_media::strm::is_remote_target(path)
}

pub(super) async fn path_is_within_library(
    state: &ApiState,
    library_id: i64,
    path: &FsPath,
) -> AppResult<bool> {
    let Some(parent) = path.parent() else {
        return Ok(false);
    };
    let Ok(parent) = tokio::fs::canonicalize(parent).await else {
        return Ok(false);
    };
    let Some(library) = emby_db::repo::libraries::get_by_id(&state.db, library_id).await? else {
        return Ok(false);
    };
    for root in library.paths.as_array().into_iter().flatten() {
        let Some(root) = root.as_str() else {
            continue;
        };
        let Ok(root) = tokio::fs::canonicalize(root).await else {
            continue;
        };
        if parent.starts_with(root) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) async fn prepare_library_item_file_removal(
    state: &ApiState,
    library_id: i64,
    path: &str,
) -> AppResult<Option<PathBuf>> {
    if is_remote_item_path(path) {
        return Ok(None);
    }
    let path = PathBuf::from(path);
    if !path.is_absolute() {
        return Ok(None);
    }
    let metadata = match tokio::fs::symlink_metadata(&path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(AppError::IoError(std::io::Error::new(
                error.kind(),
                format!("Cannot inspect item file {}: {error}", path.display()),
            )));
        }
    };
    if metadata.file_type().is_dir() {
        return Ok(None);
    }
    if !path_is_within_library(state, library_id, &path).await? {
        tracing::warn!(path = %path.display(), library_id = %library_id, "Refusing to delete item file outside library roots");
        return Err(AppError::PlainText {
            status: StatusCode::BAD_REQUEST,
            message: "Item cannot be deleted".into(),
        });
    }
    Ok(Some(path))
}

pub(super) async fn remove_prepared_file(path: &FsPath, description: &str) -> AppResult<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(AppError::IoError(std::io::Error::new(
            error.kind(),
            format!("Cannot delete {description} {}: {error}", path.display()),
        ))),
    }
}

pub(super) fn is_strm_file_path(path: &str) -> bool {
    FsPath::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("strm"))
}

pub(super) async fn prepare_deep_strm_target_file(strm_path: &str) -> AppResult<Option<PathBuf>> {
    let strm_path = PathBuf::from(strm_path);
    if !strm_path.is_absolute() || !is_strm_file_path(strm_path.to_string_lossy().as_ref()) {
        return Ok(None);
    }
    let metadata = match tokio::fs::symlink_metadata(&strm_path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(AppError::IoError(std::io::Error::new(
                error.kind(),
                format!("Cannot inspect STRM file {}: {error}", strm_path.display()),
            )));
        }
    };
    if !metadata.file_type().is_file() {
        tracing::warn!(path = %strm_path.display(), "Skipping deep deletion for a non-regular STRM file");
        return Ok(None);
    }

    let content = match read_strm_file(&strm_path).await {
        Ok(content) => content,
        Err(error) => {
            tracing::warn!(path = %strm_path.display(), %error, "Cannot read STRM target during deep deletion");
            return Ok(None);
        }
    };
    let Some(MediaSource::Local { path: target }) = resolve_strm_target(&strm_path, &content)
    else {
        // Remote URLs, including HTTP(S), are never fetched or deleted.
        return Ok(None);
    };
    if !target.is_absolute() {
        tracing::warn!(strm_path = %strm_path.display(), target = %target.display(), "Skipping non-absolute STRM target during deep deletion");
        return Ok(None);
    }
    let target_metadata = match tokio::fs::symlink_metadata(&target).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(AppError::IoError(std::io::Error::new(
                error.kind(),
                format!("Cannot inspect STRM target {}: {error}", target.display()),
            )));
        }
    };
    if !target_metadata.file_type().is_file() {
        tracing::warn!(strm_path = %strm_path.display(), target = %target.display(), "Skipping non-regular STRM target during deep deletion");
        return Ok(None);
    }
    Ok(Some(target))
}

#[cfg(test)]
pub(super) async fn remove_deep_strm_target_file(strm_path: &str) -> AppResult<()> {
    let Some(target) = prepare_deep_strm_target_file(strm_path).await? else {
        return Ok(());
    };
    remove_prepared_file(&target, "deep STRM target").await
}

pub(super) async fn prepare_deep_library_strm_target_file(
    state: &ApiState,
    library_id: i64,
    strm_path: &str,
) -> AppResult<Option<PathBuf>> {
    let path = PathBuf::from(strm_path);
    if !path.is_absolute() || !is_strm_file_path(strm_path) {
        return Ok(None);
    }
    // The target may intentionally live outside the virtual folder, but the
    // STRM wrapper itself must be a file managed by this library. This keeps
    // a stale or tampered database row from turning deep deletion into an
    // arbitrary-path operation.
    if !path_is_within_library(state, library_id, &path).await? {
        tracing::warn!(path = %path.display(), library_id = %library_id, "Refusing deep deletion for STRM outside library roots");
        return Err(AppError::PlainText {
            status: StatusCode::BAD_REQUEST,
            message: "Item cannot be deleted".into(),
        });
    }
    prepare_deep_strm_target_file(strm_path).await
}

pub(super) async fn library_deep_delete_enabled(
    state: &ApiState,
    library_id: i64,
) -> AppResult<bool> {
    Ok(emby_db::repo::libraries::get_by_id(&state.db, library_id)
        .await?
        .and_then(|library| {
            library
                .options
                .get("LinlangDeepDelete")
                .and_then(Value::as_bool)
        })
        .unwrap_or(false))
}

pub(super) async fn delete_media_item_tree(
    state: &ApiState,
    item: &emby_db::models::MediaItemRow,
) -> AppResult<()> {
    let item_ids = item_tree_ids(state, item.id, item.is_folder).await?;
    let paths = item_tree_paths(state, item.id, item.is_folder, item.path.as_deref()).await?;
    delete_media_versions_and_files(state, item.library_id, item_ids, paths).await
}

#[expect(
    clippy::cognitive_complexity,
    reason = "subproject-3: decompose into emby-app"
)]
pub(super) async fn delete_media_versions_and_files(
    state: &ApiState,
    library_id: i64,
    mut item_ids: Vec<i64>,
    mut paths: Vec<String>,
) -> AppResult<()> {
    item_ids.sort_unstable();
    item_ids.dedup();
    paths.sort_unstable();
    paths.dedup();

    // Validate every wrapper before deleting a target. This avoids the
    // previously possible partial deletion when a later wrapper was outside
    // its library root or otherwise could not be inspected.
    let mut wrapper_files = Vec::new();
    for path in &paths {
        if let Some(path) = prepare_library_item_file_removal(state, library_id, path).await? {
            wrapper_files.push(path);
        }
    }

    let deep_delete = library_deep_delete_enabled(state, library_id).await?;
    let mut deep_targets = Vec::new();
    if deep_delete {
        for path in &paths {
            if let Some(target) =
                prepare_deep_library_strm_target_file(state, library_id, path).await?
            {
                deep_targets.push(target);
            }
        }
        deep_targets.sort_unstable();
        deep_targets.dedup();
    }

    // Filesystem and PostgreSQL cannot share one transaction. The complete
    // preflight above makes predictable failures happen before any target is
    // removed; unexpected runtime failures rollback suppression markers and are
    // logged with enough context to repair manually.
    let mut marked_paths: Vec<PathBuf> = Vec::new();
    for target in &deep_targets {
        state.mark_recently_deleted_path(library_id, target);
        marked_paths.push(target.clone());
        if let Err(error) = remove_prepared_file(target, "deep STRM target").await {
            for marked in &marked_paths {
                state.unmark_recently_deleted_path(library_id, marked);
            }
            tracing::error!(library_id = %library_id, target = %target.display(), %error, "Deep deletion stopped before database removal");
            return Err(error);
        }
    }
    for path in &wrapper_files {
        state.mark_recently_deleted_path(library_id, path);
        marked_paths.push(path.clone());
        if let Err(error) = remove_prepared_file(path, "item file").await {
            for marked in &marked_paths {
                state.unmark_recently_deleted_path(library_id, marked);
            }
            tracing::error!(library_id = %library_id, path = %path.display(), %error, "Media deletion stopped before database removal");
            return Err(error);
        }
    }
    prune_empty_item_parent_dirs(state, library_id, &wrapper_files).await;

    let deleted_summaries: Vec<emby_core::webhook::DeletedItemSummary> = if state
        .inner
        .has_deleted_webhook_subscribers()
        && !state.is_library_import_active(library_id)
    {
        match emby_db::repo::items::get_by_ids(&state.db, &item_ids).await {
            Ok(rows) => rows
                .iter()
                .filter(|row| {
                    matches!(
                        row.r#type.as_str(),
                        "Movie" | "Episode" | "Series" | "Season"
                    )
                })
                .map(emby_db::models::MediaItemRow::to_deleted_webhook_summary)
                .collect(),
            Err(error) => {
                tracing::warn!(%library_id, %error, "Failed to load item snapshots for library.deleted webhook");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };

    let cleanup = match emby_db::repo::items::delete_many(&state.db, &item_ids).await {
        Ok(cleanup) => cleanup,
        Err(error) => {
            for marked in &marked_paths {
                state.unmark_recently_deleted_path(library_id, marked);
            }
            return Err(error);
        }
    };
    for id in &cleanup.version_ids {
        state.invalidate_media_resource_kind(*id);
    }
    emby_media::artifacts::remove_deleted_media_artifacts(
        &state.config,
        &cleanup.version_ids,
        &cleanup.media_paths,
    )
    .await;
    crate::routes::images::remove_unreferenced_image_paths(state, &cleanup.image_paths).await;
    if !cleanup.version_ids.is_empty() {
        emby_db::repo::items::refresh_library_item_counts(&state.db, library_id).await?;
        tracing::info!(library_id = %library_id, version_count = cleanup.version_ids.len(), deep_target_count = deep_targets.len(), "Deleted media versions");
        state.invalidate_media_read_cache().await;
        if !deleted_summaries.is_empty() {
            state
                .inner
                .emit_webhook(emby_core::webhook::WebhookEvent::LibraryDeleted {
                    library_id,
                    items: deleted_summaries,
                });
        }
        state.broadcast_ws(WsMessage {
            message_type: "LibraryChanged".into(),
            data: json!({
                "ItemsAdded": [],
                "ItemsRemoved": cleanup.version_ids.iter().map(ToString::to_string).collect::<Vec<_>>(),
                "ItemsUpdated": [],
                "FoldersAddedTo": [],
                "FoldersRemovedFrom": [],
                "IsEmpty": false,
            }),
            message_id: Uuid::new_v4().to_string(),
        });
    }
    Ok(())
}

pub(super) async fn delete_media_item_by_id(
    state: &ApiState,
    auth: &AuthenticatedUser,
    item_id: i64,
) -> AppResult<()> {
    require_content_deletion(state, auth).await?;
    let Some(item) = emby_db::repo::items::get_by_id(&state.db, item_id).await? else {
        return Ok(());
    };
    require_item_row_access(state, auth.user_id, &item).await?;
    delete_media_item_tree(state, &item).await
}

pub(super) async fn delete_item_by_id(
    state: &ApiState,
    auth: &AuthenticatedUser,
    item_id: i64,
) -> AppResult<()> {
    if let Some(collection) = emby_db::repo::collections::get_by_id(&state.db, item_id).await? {
        if !auth.is_admin && collection.user_id != Some(auth.user_id) {
            return Err(AppError::Forbidden(
                "Cannot manage another user's collection".into(),
            ));
        }
        use emby_db::repo::collections::{DeleteCollectionOutcome, delete_if_unmanaged};
        let removed_images = match delete_if_unmanaged(&state.db, item_id).await? {
            DeleteCollectionOutcome::Deleted(paths) => paths,
            DeleteCollectionOutcome::Managed => {
                return Err(AppError::Conflict(
                    "This collection is managed by Smart Curation; delete its rule in Smart Curation instead".into(),
                ));
            }
            DeleteCollectionOutcome::NotFound => return Ok(()),
        };
        state.invalidate_media_resource_kind(item_id);
        crate::routes::images::remove_unreferenced_image_paths(state, &removed_images).await;
        state.invalidate_media_read_cache().await;
        return Ok(());
    }
    if let Some(playlist) = emby_db::repo::playlists::get_by_id(&state.db, item_id).await? {
        if !auth.is_admin && playlist.user_id != auth.user_id {
            return Err(AppError::Forbidden(
                "Cannot access another user's playlist".into(),
            ));
        }
        emby_db::repo::playlists::delete(&state.db, item_id).await?;
        state.invalidate_media_resource_kind(item_id);
        state.invalidate_media_read_cache().await;
        return Ok(());
    }
    delete_media_item_by_id(state, auth, item_id).await
}

pub(super) async fn delete_item(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let uid = parse_item_resource_id(&id)?;
    delete_item_by_id(&state, &auth, uid).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct DeleteVersionQuery {
    pub(super) delete_parent: bool,
}

/// Delete one physical version, or every selectable version in its playback
/// group when the Emby `DeleteParent` flag is set. This is deliberately
/// separate from `/Items/{Id}/Delete`: one canonical movie may contain
/// several physical files while still being represented by one item.
pub(super) async fn delete_item_version(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<DeleteVersionQuery>,
) -> AppResult<impl IntoResponse> {
    require_content_deletion(&state, &auth).await?;
    let Some(item_id) = parse_media_id(&id) else {
        // Emby treats a well-formed, already-removed version as an idempotent
        // delete. This also makes retries safe after a client reconnects.
        return Ok(StatusCode::NO_CONTENT);
    };
    let Some(item) = emby_db::repo::items::get_by_id(&state.db, item_id).await? else {
        return Ok(StatusCode::NO_CONTENT);
    };
    require_item_row_access(&state, auth.user_id, &item).await?;

    if !q.delete_parent {
        delete_media_item_tree(&state, &item).await?;
        return Ok(StatusCode::NO_CONTENT);
    }

    let library_id = item.library_id;
    let grouped = match item.r#type.as_str() {
        "Movie" => emby_db::repo::items::get_by_entity_ids(&state.db, &[item.entity_id]).await?,
        "Episode" => emby_db::repo::items::get_by_entity_ids(&state.db, &[item.entity_id]).await?,
        _ => vec![item],
    };
    let item_ids = grouped.iter().map(|version| version.id).collect();
    let paths = grouped
        .iter()
        .filter_map(|version| version.path.clone())
        .collect();
    delete_media_versions_and_files(&state, library_id, item_ids, paths).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn get_delete_info(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    require_content_deletion(&state, &auth).await?;
    let uid = parse_item_resource_id(&id)?;
    let row = emby_db::repo::items::get_by_id(&state.db, uid)
        .await?
        .ok_or_else(emby_object_ref_error)?;
    require_item_row_access(&state, auth.user_id, &row).await?;
    let paths = item_tree_paths(&state, uid, row.is_folder, row.path.as_deref()).await?;
    Ok(Json(json!({ "Paths": paths })))
}

// ── 批量删除 ──────────────────────────────────────────────────

pub(super) async fn bulk_delete_items(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<BulkMediaIdsQuery>,
) -> AppResult<impl IntoResponse> {
    let ids = csv_media_ids(q.ids.as_deref())?;
    for id in ids {
        delete_item_by_id(&state, &auth, id).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn bulk_delete_items_post(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(query): Query<BulkMediaIdsQuery>,
    body: Bytes,
) -> AppResult<impl IntoResponse> {
    let ids = if body.is_empty() {
        csv_media_ids(query.ids.as_deref())?
    } else {
        let body: Value = serde_json::from_slice(&body)
            .map_err(|_| AppError::ValidationError("Invalid delete request body".into()))?;
        body.get("Ids")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|value| match value {
                Value::String(id) => parse_media_id(id)
                    .ok_or_else(|| AppError::ValidationError(format!("Invalid item ID: {id}"))),
                Value::Number(n) => n
                    .as_i64()
                    .filter(|id| *id > 3)
                    .ok_or_else(|| AppError::ValidationError(format!("Invalid item ID: {n}"))),
                _ => Err(AppError::ValidationError(
                    "Item ID must be a string or integer".into(),
                )),
            })
            .collect::<AppResult<Vec<_>>>()?
    };
    for id in ids {
        delete_item_by_id(&state, &auth, id).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn prune_empty_item_parent_dirs(
    state: &ApiState,
    library_id: i64,
    deleted_files: &[PathBuf],
) {
    if deleted_files.is_empty() {
        return;
    }
    let Ok(roots) = LibraryRoots::load(&state.db, library_id).await else {
        return;
    };
    roots.prune_empty_parent_dirs(deleted_files).await;
}
