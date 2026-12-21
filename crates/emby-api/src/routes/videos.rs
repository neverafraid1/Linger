//! VideosService + HlsSegmentService route handlers.

use axum::{
    Router,
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, post},
};
use emby_core::error::{AppError, AppResult};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;
use uuid::Uuid;

use crate::middleware::auth::AuthenticatedUser;
use crate::middleware::public_ids::resolve_media_item_id;
use crate::state::ApiState;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Videos/MergeVersions", post(merge_versions))
        .route(
            "/Videos/{id}/AlternateSources",
            delete(remove_alternate_sources),
        )
        .route(
            "/Videos/{id}/AlternateSources/Delete",
            post(remove_alternate_sources_post),
        )
        // ActiveEncodings DELETE 已合并到 streaming.rs
        .route(
            "/Videos/ActiveEncodings/Delete",
            post(cancel_active_encodings_post),
        )
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct MergeVersionsQuery {
    ids: Option<String>,
}

async fn merge_versions(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<MergeVersionsQuery>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let ids = parse_media_item_id_list(&state, q.ids.as_deref()).await?;
    if ids.len() < 2 {
        return Err(AppError::PlainText {
            status: StatusCode::BAD_REQUEST,
            message: "Please supply at least two videos to merge.".into(),
        });
    }

    // A manual merge is explicitly a presentation merge. Validate, lock, and
    // move only the selected playable versions inside one DB transaction so
    // concurrent metadata updates or deletes cannot cause TOCTOU corruption.
    let removed_image_paths =
        match emby_db::repo::items::merge_versions_into_primary(&state.db, ids[0], &ids[1..])
            .await?
        {
            emby_db::repo::items::MergeVersionsResult::Merged(paths) => paths,
            emby_db::repo::items::MergeVersionsResult::MissingItem(id) => {
                return Err(AppError::InternalError(format!(
                    "Merged item {id} disappeared"
                )));
            }
            emby_db::repo::items::MergeVersionsResult::Incompatible => {
                return Err(AppError::PlainText {
                    status: StatusCode::BAD_REQUEST,
                    message: "Versions must have the same library and media type.".into(),
                });
            }
        };
    crate::routes::images::remove_unreferenced_image_paths(&state, &removed_image_paths).await;
    state.invalidate_media_read_cache().await;

    Ok(StatusCode::NO_CONTENT)
}

async fn remove_alternate_sources(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let Some(item_id) = resolve_media_item_id_or_compat_noop(&state, &id).await? else {
        return Ok(StatusCode::NO_CONTENT);
    };
    let Some(row) = emby_db::repo::items::get_by_id(&state.db, item_id).await? else {
        return Ok(StatusCode::NO_CONTENT);
    };
    let mut sources = media_sources_for_row(&row);
    if sources.len() > 1 {
        sources.truncate(1);
        emby_db::repo::items::update_media_sources(&state.db, item_id, &json!(sources)).await?;
        state.invalidate_media_read_cache().await;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_alternate_sources_post(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    remove_alternate_sources(State(state), Extension(auth), Path(id)).await
}

async fn parse_media_item_id_list(state: &ApiState, ids: Option<&str>) -> AppResult<Vec<Uuid>> {
    enum ParsedId {
        Uuid(Uuid),
        Public(i64),
    }

    let parsed = ids
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| {
            if let Ok(id) = Uuid::parse_str(id) {
                Ok(ParsedId::Uuid(id))
            } else if let Ok(id) = id.parse::<i64>() {
                Ok(ParsedId::Public(id))
            } else {
                Err(AppError::PlainText {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    message: "Unrecognized Guid format.".into(),
                })
            }
        })
        .collect::<AppResult<Vec<_>>>()?;

    let public_ids = parsed
        .iter()
        .filter_map(|id| match id {
            ParsedId::Public(id) => Some(*id),
            ParsedId::Uuid(_) => None,
        })
        .collect::<Vec<_>>();
    let resolved_public_ids =
        emby_db::repo::public_ids::resolve_media_versions(&state.db, &public_ids).await?;
    let direct_ids = parsed
        .iter()
        .filter_map(|id| match id {
            ParsedId::Uuid(id) => Some(*id),
            ParsedId::Public(_) => None,
        })
        .collect::<Vec<_>>();
    let existing_direct_ids = emby_db::repo::items::existing_version_ids(&state.db, &direct_ids)
        .await?
        .into_iter()
        .collect::<HashSet<_>>();

    let mut result = Vec::with_capacity(parsed.len());
    let mut seen = HashSet::new();
    for id in parsed {
        let resolved = match id {
            ParsedId::Uuid(id) if existing_direct_ids.contains(&id) => Some(id),
            ParsedId::Uuid(_) => None,
            ParsedId::Public(id) => resolved_public_ids.get(&id).copied(),
        };
        if let Some(id) = resolved
            && seen.insert(id)
        {
            result.push(id);
        }
    }
    Ok(result)
}

async fn resolve_media_item_id_or_compat_noop(
    state: &ApiState,
    id: &str,
) -> AppResult<Option<Uuid>> {
    if !is_media_id_syntactically_valid(id) {
        return Err(AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Unrecognized Guid format.".into(),
        });
    }
    resolve_media_item_id(&state.db, id).await
}

fn is_media_id_syntactically_valid(id: &str) -> bool {
    Uuid::parse_str(id).is_ok() || id.parse::<i64>().is_ok()
}

fn media_sources_for_row(row: &emby_db::models::MediaItemRow) -> Vec<Value> {
    let mut sources = row
        .media_sources
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|source| source.is_object())
        .collect::<Vec<_>>();

    if sources.is_empty() {
        sources.push(json!({
            "Id": format!("mediasource_{}", row.public_id),
            "ItemId": row.public_id.to_string(),
            "Path": row.path.clone(),
            "Name": row.name.clone(),
            "Type": "Default",
            "Container": row.container.clone(),
            "Size": row.size,
            "RunTimeTicks": row.run_time_ticks,
            "Protocol": row.path.as_deref().map(media_protocol_name).unwrap_or("File"),
            "IsRemote": row.path.as_deref().is_some_and(is_remote_media_path),
            "MediaStreams": row.media_streams.clone(),
            "SupportsDirectPlay": true,
            "SupportsDirectStream": true,
            "SupportsTranscoding": true,
        }));
    }

    for (index, source) in sources.iter_mut().enumerate() {
        if let Some(obj) = source.as_object_mut() {
            if index == 0 {
                obj.insert("Id".into(), json!(format!("mediasource_{}", row.public_id)));
            } else {
                obj.entry("Id")
                    .or_insert_with(|| json!(format!("mediasource_{}", row.public_id)));
            }
            obj.insert("ItemId".into(), json!(row.public_id.to_string()));
            obj.entry("Path")
                .or_insert_with(|| json!(row.path.clone().unwrap_or_default()));
            obj.entry("Name").or_insert_with(|| json!(row.name.clone()));
        }
    }

    sources
}

fn media_protocol_name(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        "Http"
    } else if lower.starts_with("rtmp://") {
        "Rtmp"
    } else if lower.starts_with("rtsp://") {
        "Rtsp"
    } else if lower.starts_with("ftp://") {
        "Ftp"
    } else if lower.starts_with("mms://") {
        "Mms"
    } else {
        "File"
    }
}

fn is_remote_media_path(path: &str) -> bool {
    media_protocol_name(path) != "File"
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct CancelEncodingsQuery {
    device_id: Option<String>,
    play_session_id: Option<String>,
}

async fn cancel_active_encodings_post(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<CancelEncodingsQuery>,
) -> AppResult<impl IntoResponse> {
    if let Some(session_id) = q.play_session_id.as_deref() {
        if !auth.is_admin
            && state
                .transcode_manager
                .active_tasks
                .get(session_id)
                .is_some_and(|task| task.device_id != auth.device_id)
        {
            return Err(AppError::Forbidden(
                "Cannot cancel another device's transcode".into(),
            ));
        }
        state.transcode_manager.cancel(session_id);
    } else if let Some(device_id) = q.device_id.as_deref() {
        if !auth.is_admin && device_id != auth.device_id {
            return Err(AppError::Forbidden(
                "Cannot cancel another device's transcodes".into(),
            ));
        }
        state.transcode_manager.cancel_by_device(device_id);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::is_media_id_syntactically_valid;

    #[test]
    fn accepts_emby_numeric_and_guid_media_id_syntax() {
        assert!(is_media_id_syntactically_valid("42"));
        assert!(is_media_id_syntactically_valid(
            "00000000-0000-0000-0000-000000000001"
        ));
        assert!(!is_media_id_syntactically_valid("not-a-media-id"));
    }
}
