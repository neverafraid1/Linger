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
use std::collections::HashSet;

use crate::middleware::auth::AuthenticatedUser;
use crate::resource_ids::{is_well_formed_media_id, resolve_media_item_id_cached};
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
            post(remove_alternate_sources),
        )
        // ActiveEncodings DELETE 已合并到 streaming.rs
        .route(
            "/Videos/ActiveEncodings/Delete",
            post(crate::routes::streaming::cancel_active_encodings_handler),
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
    if let Some(primary) = emby_db::repo::items::get_by_id(&state.db, ids[0]).await? {
        emby_db::repo::items::refresh_library_item_counts(&state.db, primary.library_id).await?;
    }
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
    if emby_db::repo::items::remove_alternate_media_sources(&state.db, item_id).await? {
        state.invalidate_media_read_cache().await;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn parse_media_item_id_list(state: &ApiState, ids: Option<&str>) -> AppResult<Vec<i64>> {
    let parsed = ids
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| {
            id.parse::<i64>().map_err(|_| AppError::PlainText {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: "Unrecognized Guid format.".into(),
            })
        })
        .collect::<AppResult<Vec<_>>>()?;

    let existing_ids = emby_db::repo::items::existing_version_ids(&state.db, &parsed)
        .await?
        .into_iter()
        .collect::<HashSet<_>>();

    let mut result = Vec::with_capacity(parsed.len());
    let mut seen = HashSet::new();
    for id in parsed {
        if existing_ids.contains(&id) && seen.insert(id) {
            result.push(id);
        }
    }
    Ok(result)
}

async fn resolve_media_item_id_or_compat_noop(
    state: &ApiState,
    id: &str,
) -> AppResult<Option<i64>> {
    if !is_well_formed_media_id(id) {
        return Err(AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Unrecognized Guid format.".into(),
        });
    }
    resolve_media_item_id_cached(&state.inner, id).await
}

#[cfg(test)]
mod tests {
    use crate::resource_ids::is_well_formed_media_id;

    #[test]
    fn accepts_emby_numeric_media_id_syntax() {
        assert!(is_well_formed_media_id("42"));
        assert!(!is_well_formed_media_id(
            "00000000-0000-0000-0000-000000000001"
        ));
        assert!(!is_well_formed_media_id("not-a-media-id"));
    }
}
