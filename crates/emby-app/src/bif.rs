//! Library access checks and cached BIF preview lookup.

use emby_core::{
    error::{AppError, AppResult},
    state::AppState,
};
use emby_media::transcode::TranscodeManager;
use uuid::Uuid;

pub use emby_media::bif::{BifAsset, BifFrame, BifManifest, empty_bif_bytes};

use crate::access::item_if_accessible;
use crate::resource_ids::{is_well_formed_media_id, parse_media_id};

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
/// IDs and returns an empty BIF/thumbnail set; only a non-numeric identifier
/// is a parsing error.
pub async fn accessible_bif_item(
    state: &AppState,
    user_id: Uuid,
    id: &str,
) -> AppResult<Option<emby_db::models::MediaItemRow>> {
    let Some(item_id) = parse_bif_item_id(id)? else {
        return Ok(None);
    };
    item_if_accessible(state, user_id, item_id).await
}

fn parse_bif_item_id(id: &str) -> AppResult<Option<i64>> {
    if !is_well_formed_media_id(id) {
        return Err(AppError::plain_text_status(
            500,
            "Unrecognized Guid format.",
        ));
    }
    Ok(parse_media_id(id))
}

/// Look up a streamable BIF. A cache miss must never start a transcode.
pub async fn accessible_bif_asset(
    state: &AppState,
    _transcode_manager: &TranscodeManager,
    user_id: Uuid,
    id: &str,
    requested_width: Option<i32>,
) -> AppResult<Option<BifAsset>> {
    let Some(row) = accessible_bif_item(state, user_id, id).await? else {
        return Ok(None);
    };
    Ok(cached_bif_asset(state, &row, requested_width).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bif_distinguishes_malformed_ids_from_empty_results() {
        assert_eq!(parse_bif_item_id("10").unwrap(), Some(10));
        for id in ["-1", "0", "1", "2", "3"] {
            assert_eq!(parse_bif_item_id(id).unwrap(), None);
        }
        assert!(matches!(
            parse_bif_item_id("invalid"),
            Err(AppError::PlainText { status, message })
                if status.as_u16() == 500 && message == "Unrecognized Guid format."
        ));
    }
}
