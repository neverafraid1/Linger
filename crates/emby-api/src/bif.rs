//! Thin API-layer adapter around `emby_media::bif` for item lookup and access checks.

use emby_core::{
    error::{AppError, AppResult},
    state::AppState,
};
use uuid::Uuid;

pub use emby_media::bif::{BifAsset, BifFrame, BifManifest, empty_bif_bytes};

use crate::middleware::public_ids::resolve_media_resource_id_cached;
use crate::routes::access::can_access_library;
use crate::state::ApiState;

/// BIF assets are produced by background media work. Reads must never start a
/// full FFmpeg extraction: Emby's BifService serves an empty set until an
/// asset already exists.
pub async fn cached_bif_asset(
    state: &AppState,
    row: &emby_db::models::MediaItemRow,
    requested_width: Option<i32>,
) -> Option<BifAsset> {
    emby_media::bif::cached_bif_asset_for_item(&state.config.cache_dir, row.id, requested_width)
        .await
}

/// Resolves an item for BIF reads. Emby accepts well-formed but unknown item
/// IDs and returns an empty BIF/thumbnail set; only a non-numeric, non-GUID
/// identifier is a GUID parsing error.
pub async fn accessible_bif_item(
    state: &ApiState,
    user_id: Uuid,
    id: &str,
) -> AppResult<Option<emby_db::models::MediaItemRow>> {
    if Uuid::parse_str(id).is_err() && id.parse::<i64>().is_err() {
        return Err(AppError::PlainText {
            status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            message: "Unrecognized Guid format.".into(),
        });
    }
    let Some(item_id) = resolve_media_resource_id_cached(&state.inner, id).await? else {
        return Ok(None);
    };
    let Some(item) = emby_db::repo::items::get_by_id(&state.db, item_id).await? else {
        return Ok(None);
    };
    if !can_access_library(state, user_id, item.library_id).await? {
        return Err(AppError::NotFound(format!("Item {item_id} not found")));
    }
    Ok(Some(item))
}
