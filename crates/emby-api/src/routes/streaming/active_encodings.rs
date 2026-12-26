use super::*;

pub(super) async fn list_active_encodings(
    method: Method,
    Extension(_auth): Extension<AuthenticatedUser>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if method == Method::HEAD {
        crate::router::emby_file_not_found_head_response(uri.path())
    } else {
        crate::router::emby_file_not_found_response(uri.path())
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(crate) struct CancelEncodingsQuery {
    pub(crate) device_id: Option<String>,
    pub(crate) play_session_id: Option<String>,
}

pub(crate) async fn cancel_active_encodings_handler(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<CancelEncodingsQuery>,
) -> AppResult<StatusCode> {
    if let Some(session_id) = q
        .play_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !auth.is_admin
            && state.transcode_manager.session_owned_by_other_caller(
                session_id,
                auth.user_id,
                &auth.device_id,
            )
        {
            return Err(AppError::Forbidden(
                "Cannot cancel another session's transcode".into(),
            ));
        }
        if auth.is_admin {
            state.transcode_manager.cleanup_hls(session_id).await;
        } else {
            state
                .transcode_manager
                .stop_for_caller(session_id, auth.user_id, &auth.device_id)
                .await;
        }
    } else if let Some(device_id) = q
        .device_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !auth.is_admin && device_id != auth.device_id {
            return Err(AppError::Forbidden(
                "Cannot cancel another device's transcodes".into(),
            ));
        }
        if auth.is_admin {
            state.transcode_manager.stop_all_for_device(device_id).await;
        } else {
            state
                .transcode_manager
                .stop_all_for_caller_device(auth.user_id, device_id)
                .await;
        }
    }
    Ok(StatusCode::NO_CONTENT)
}
