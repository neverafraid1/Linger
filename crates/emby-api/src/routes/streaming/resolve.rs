use super::*;

pub(super) const OBJECT_REFERENCE_NOT_SET: &str =
    "Object reference not set to an instance of an object.";
pub(super) const DYNAMIC_HLS_MISSING_SEGMENT_ERROR: &str =
    "Value cannot be null. (Parameter 'key')";
const UNRECOGNIZED_GUID_FORMAT: &str = "Unrecognized Guid format.";
const NON_MEDIA_SOURCE_CAST: &str = "Unable to cast object of type 'MediaBrowser.Controller.Entities.AggregateFolder' to type 'MediaBrowser.Controller.Entities.IHasMediaSources'.";

#[allow(clippy::result_large_err)]
pub(super) async fn resolve_streaming_item(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: &str,
    media_source_id: Option<&str>,
) -> Result<(i64, emby_db::models::MediaItemRow, MediaPermissions), Response> {
    let Some(item_id) = parse_media_id(id) else {
        return Err(streaming_id_error(id));
    };

    let (row, permissions) =
        require_media_source_with_permissions(state, auth.user_id, item_id, media_source_id)
            .await
            .map_err(|error| error.into_response())?;
    if !row.is_playable() {
        return Err(plain_streaming_error(NON_MEDIA_SOURCE_CAST));
    }
    Ok((row.id, row, permissions))
}

pub(super) fn streaming_id_error(id: &str) -> Response {
    plain_streaming_error(if is_well_formed_media_id(id) {
        OBJECT_REFERENCE_NOT_SET
    } else {
        UNRECOGNIZED_GUID_FORMAT
    })
}

pub(super) fn plain_streaming_error(message: &'static str) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(header::CONTENT_TYPE, "text/plain")],
        message,
    )
        .into_response()
}
