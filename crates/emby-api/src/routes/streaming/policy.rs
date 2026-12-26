use super::*;

async fn feature_policy_denial(
    state: &ApiState,
    auth: &AuthenticatedUser,
    permissions: &MediaPermissions,
    policy_field: &str,
    feature_name: &str,
) -> Option<Response> {
    let denied_response = |user_name: &str| {
        (
            StatusCode::FORBIDDEN,
            [(header::CONTENT_TYPE, "text/plain")],
            format!("User {user_name} does not have access to {feature_name} feature."),
        )
            .into_response()
    };
    match permissions
        .denied_user_name(state, auth.user_id, policy_field)
        .await
    {
        Ok(Some(user_name)) => Some(denied_response(&user_name)),
        Ok(None) => None,
        Err(error) => {
            if !auth.user_id.is_nil()
                && let Some(cached) = state.cached_user_policy(auth.user_id).await
                && !crate::routes::access::policy_flag_enabled(&cached, policy_field)
            {
                let name = auth
                    .user_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("user");
                return Some(denied_response(name));
            }
            Some(error.into_response())
        }
    }
}

pub(super) async fn media_playback_denial(
    state: &ApiState,
    auth: &AuthenticatedUser,
    permissions: &MediaPermissions,
) -> Option<Response> {
    feature_policy_denial(
        state,
        auth,
        permissions,
        "EnableMediaPlayback",
        "MediaPlayback",
    )
    .await
}

pub(super) async fn transcode_policy_denial(
    permissions: &MediaPermissions,
    state: &ApiState,
    auth: &AuthenticatedUser,
    video_codec: &str,
    audio_codec: &str,
) -> Option<Response> {
    let needs_video_transcode = !video_codec.eq_ignore_ascii_case("copy");
    let needs_audio_transcode = !audio_codec.eq_ignore_ascii_case("copy");
    if needs_video_transcode
        && let Some(response) = feature_policy_denial(
            state,
            auth,
            permissions,
            "EnableVideoPlaybackTranscoding",
            "VideoPlaybackTranscoding",
        )
        .await
    {
        return Some(response);
    }
    if needs_audio_transcode
        && let Some(response) = feature_policy_denial(
            state,
            auth,
            permissions,
            "EnableAudioPlaybackTranscoding",
            "AudioPlaybackTranscoding",
        )
        .await
    {
        return Some(response);
    }
    if !needs_video_transcode
        && !needs_audio_transcode
        && let Some(response) = feature_policy_denial(
            state,
            auth,
            permissions,
            "EnablePlaybackRemuxing",
            "PlaybackRemuxing",
        )
        .await
    {
        return Some(response);
    }
    None
}
