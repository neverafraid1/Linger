use super::*;

pub(super) async fn hls_master(
    method: Method,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
) -> Response {
    let (_, row, permissions) =
        match resolve_streaming_item(&state, &auth, &id, q.media_source_id.as_deref()).await {
            Ok(item) => item,
            Err(response) => return response,
        };
    if method != Method::HEAD && row.play_path().is_none_or(|path| path.trim().is_empty()) {
        return (StatusCode::NOT_FOUND, "Item has no file path").into_response();
    }
    if let Some(response) = media_playback_denial(&state, &auth, &permissions).await {
        return response;
    }
    let video_transcoding_enabled = permissions.allows("EnableVideoPlaybackTranscoding");
    let content = if method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(build_hls_master_playlist(
            &row,
            &auth,
            video_transcoding_enabled,
            &q,
        ))
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
        .body(content)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub(super) struct HlsPlayback {
    pub(super) session_id: String,
    pub(super) device_id: String,
    pub(super) video_codec: String,
    pub(super) audio_codec: String,
}

pub(super) fn hls_playback(q: &StreamQuery, auth: &AuthenticatedUser, item_id: i64) -> HlsPlayback {
    let device_id = q
        .device_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .unwrap_or(&auth.device_id)
        .to_owned();
    let video_codec = normalize_requested_video_codec(q.video_codec.as_deref(), "h264");
    let audio_codec = normalize_requested_audio_codec(q.audio_codec.as_deref(), "aac");
    let session_id = hls_session_id(q, auth, item_id, &device_id, &video_codec, &audio_codec);
    HlsPlayback {
        session_id,
        device_id,
        video_codec,
        audio_codec,
    }
}

pub(super) fn hls_session_id(
    q: &StreamQuery,
    auth: &AuthenticatedUser,
    item_id: i64,
    device_id: &str,
    video_codec: &str,
    audio_codec: &str,
) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};

    if let Some(id) = q
        .play_session_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return id.to_owned();
    }

    // Session reuse is local to this manager. Hash decoded, effective values
    // so query ordering, codec aliases and the authentication token don't
    // change the identity of a playlist refresh.
    let mut key = DefaultHasher::new();
    (
        auth.user_id,
        &auth.session_id,
        device_id,
        item_id,
        q.media_source_id
            .as_deref()
            .map(str::trim)
            .unwrap_or_default(),
    )
        .hash(&mut key);
    (
        video_codec,
        audio_codec,
        q.video_stream_index,
        q.audio_stream_index,
        q.subtitle_stream_index,
        q.max_width,
        q.max_height,
        bitrate_kbps(q.video_bit_rate),
        bitrate_kbps(q.audio_bit_rate),
        q.audio_channels,
        q.audio_sample_rate,
        q.timing.hls_clock(),
    )
        .hash(&mut key);
    format!("implicit-{:016x}", key.finish())
}

pub(super) fn normalized_media_source_id(q: &StreamQuery) -> Option<String> {
    q.media_source_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn hls_playlist_ok_response(
    content: &str,
    auth: &AuthenticatedUser,
    media_source_id: Option<&str>,
) -> Response {
    let token = query_token(auth);
    let content = rewrite_hls_playlist_urls(content, &token, media_source_id);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
        .body(Body::from(content))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn hls_playlist_head_ok_response(
    playlist_path: Option<&std::path::Path>,
    auth: &AuthenticatedUser,
    media_source_id: Option<&str>,
) -> Response {
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
        .header(header::CACHE_CONTROL, "no-cache");
    if let Some(path) = playlist_path
        && let Ok(content) = tokio::fs::read_to_string(path).await
        && content.contains("#EXTM3U")
    {
        let token = query_token(auth);
        let rewritten = rewrite_hls_playlist_urls(&content, &token, media_source_id);
        builder = builder.header(header::CONTENT_LENGTH, rewritten.len().to_string());
    }
    builder
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

enum PlaylistOutcome {
    Ready(String),
    HardwareFailed,
    NotReady,
}

async fn await_hls_playlist(
    handle: emby_media::transcode::HlsSessionHandle,
    retry_hw: bool,
) -> PlaylistOutcome {
    match wait_for_playlist(
        &handle.playlist_path,
        handle.exit_rx,
        std::time::Duration::from_secs(12),
    )
    .await
    {
        Ok(content) => PlaylistOutcome::Ready(content),
        Err(error) => {
            tracing::warn!(playlist = %handle.playlist_path.display(), %error, "HLS playlist did not become ready");
            if retry_hw
                && handle
                    .exit_failed
                    .load(std::sync::atomic::Ordering::Acquire)
            {
                PlaylistOutcome::HardwareFailed
            } else {
                PlaylistOutcome::NotReady
            }
        }
    }
}

fn playlist_not_ready() -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, "Playlist not ready yet").into_response()
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn start_hls_playlist_with_optional_fallback(
    tm: &emby_media::transcode::TranscodeManager,
    params: TranscodeParams,
    session_id: String,
    device_id: String,
    item_id: String,
    user_id: String,
    request_meta: emby_media::transcode::HlsRequestMetadata,
    auth: &AuthenticatedUser,
    media_source_id: Option<&str>,
    allow_hw_fallback: bool,
) -> Response {
    let fallback_params = (allow_hw_fallback && params.hw_accel.is_some()).then(|| params.clone());
    let handle = match tm
        .start_hls(
            params,
            session_id.clone(),
            device_id.clone(),
            item_id.clone(),
            user_id.clone(),
            request_meta.clone(),
        )
        .await
    {
        Ok(handle) => handle,
        Err(e) => return e.into_response(),
    };
    match await_hls_playlist(handle, fallback_params.is_some()).await {
        PlaylistOutcome::Ready(content) => {
            hls_playlist_ok_response(&content, auth, media_source_id)
        }
        PlaylistOutcome::NotReady => playlist_not_ready(),
        PlaylistOutcome::HardwareFailed => {
            let Some(params) = fallback_params else {
                return playlist_not_ready();
            };
            let fallback = tm
                .start_hls_software_fallback(
                    params,
                    session_id,
                    device_id,
                    item_id,
                    user_id,
                    request_meta,
                )
                .await;
            software_playlist_response(fallback, auth, media_source_id).await
        }
    }
}

async fn software_playlist_response(
    fallback: AppResult<emby_media::transcode::HlsSessionHandle>,
    auth: &AuthenticatedUser,
    media_source_id: Option<&str>,
) -> Response {
    let handle = match fallback {
        Ok(handle) => handle,
        Err(error) => return error.into_response(),
    };
    match await_hls_playlist(handle, false).await {
        PlaylistOutcome::Ready(content) => {
            hls_playlist_ok_response(&content, auth, media_source_id)
        }
        _ => playlist_not_ready(),
    }
}

async fn try_prepare_reusable_hls(
    state: &ApiState,
    auth: &AuthenticatedUser,
    q: &StreamQuery,
    parsed_id: i64,
    media_source_id: &Option<String>,
    user_id_str: &str,
) -> Result<Option<(emby_media::transcode::HlsSessionHandle, bool)>, Box<Response>> {
    let candidate = hls_playback(q, auth, parsed_id);
    if !state
        .transcode_manager
        .has_hls_session(&candidate.session_id)
    {
        return Ok(None);
    }
    let permissions = MediaPermissions::load(state, auth.user_id)
        .await
        .map_err(|err| Box::new(err.into_response()))?;
    if let Some(response) = media_playback_denial(state, auth, &permissions).await {
        return Err(Box::new(response));
    }
    if let Some(response) = transcode_policy_denial(
        &permissions,
        state,
        auth,
        &candidate.video_codec,
        &candidate.audio_codec,
    )
    .await
    {
        return Err(Box::new(response));
    }
    let request_meta = emby_media::transcode::HlsRequestMetadata {
        requested_item_id: parsed_id.to_string(),
        media_source_id: media_source_id.clone(),
        access_epoch: state.visible_library_ids_epoch(),
        catalog_epoch: state.media_read_cache_epoch(),
    };
    let candidate_params = build_transcode_params_without_item(
        state,
        q,
        candidate.video_codec,
        candidate.audio_codec,
        "hls".into(),
        Some(3),
        Some(candidate.session_id.clone()),
    )
    .await;
    let Some(handle) = state.transcode_manager.try_reuse_hls_session(
        &candidate.session_id,
        &candidate.device_id,
        user_id_str,
        &request_meta,
        &candidate_params,
    ) else {
        return Ok(None);
    };
    Ok(Some((handle, candidate_params.hw_accel.is_some())))
}

pub(super) async fn hls_media_playlist(
    method: Method,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
) -> Response {
    let media_source_id = normalized_media_source_id(&q);
    let user_id_str = auth.user_id.to_string();
    let mut force_software_fallback = false;
    if let Some(parsed_id) = parse_media_id(&id) {
        match try_prepare_reusable_hls(&state, &auth, &q, parsed_id, &media_source_id, &user_id_str)
            .await
        {
            Err(response) => return *response,
            Ok(None) => {}
            Ok(Some((handle, hardware))) => {
                if method == Method::HEAD {
                    return hls_playlist_head_ok_response(
                        Some(&handle.playlist_path),
                        &auth,
                        q.media_source_id.as_deref(),
                    )
                    .await;
                }
                let retry = hardware
                    && state
                        .runtime_config
                        .read()
                        .await
                        .allow_hw_transcode_software_fallback;
                match await_hls_playlist(handle, retry).await {
                    PlaylistOutcome::Ready(content) => {
                        return hls_playlist_ok_response(
                            &content,
                            &auth,
                            q.media_source_id.as_deref(),
                        );
                    }
                    PlaylistOutcome::NotReady => return playlist_not_ready(),
                    PlaylistOutcome::HardwareFailed => force_software_fallback = true,
                }
            }
        }
    }

    let access_epoch = state.visible_library_ids_epoch();
    let catalog_epoch = state.media_read_cache_epoch();
    let (item_id, row, permissions) =
        match resolve_streaming_item(&state, &auth, &id, q.media_source_id.as_deref()).await {
            Ok(item) => item,
            Err(response) => return response,
        };
    let path = match row.play_path().map(str::to_owned) {
        Some(p) => p,
        None => return (StatusCode::NOT_FOUND, "Item has no file path").into_response(),
    };

    if let Some(response) = media_playback_denial(&state, &auth, &permissions).await {
        return response;
    }

    let HlsPlayback {
        session_id,
        device_id,
        video_codec,
        audio_codec,
    } = hls_playback(&q, &auth, item_id);
    if let Some(response) =
        transcode_policy_denial(&permissions, &state, &auth, &video_codec, &audio_codec).await
    {
        return response;
    }

    if method == Method::HEAD
        && state.transcode_manager.session_owned_by_other_caller(
            &session_id,
            auth.user_id,
            &device_id,
        )
    {
        return AppError::Forbidden("PlaySessionId belongs to another active session".into())
            .into_response();
    }
    let params = build_transcode_params(
        &state,
        &row,
        path,
        &q,
        video_codec,
        audio_codec,
        "hls".into(),
        Some(3),
        Some(session_id.clone()),
    )
    .await;

    if method == Method::HEAD {
        let existing_playlist = state.transcode_manager.peek_existing_hls_playlist(
            &params,
            &session_id,
            &device_id,
            &item_id.to_string(),
            &user_id_str,
        );
        return hls_playlist_head_ok_response(
            existing_playlist.as_deref(),
            &auth,
            q.media_source_id.as_deref(),
        )
        .await;
    }

    let request_meta = emby_media::transcode::HlsRequestMetadata {
        requested_item_id: parse_media_id(&id).unwrap_or(item_id).to_string(),
        media_source_id,
        access_epoch,
        catalog_epoch,
    };

    if force_software_fallback {
        let fallback = state
            .transcode_manager
            .start_hls_software_fallback(
                params,
                session_id,
                device_id,
                item_id.to_string(),
                user_id_str,
                request_meta,
            )
            .await;
        return software_playlist_response(fallback, &auth, q.media_source_id.as_deref()).await;
    }
    let retry = params.hw_accel.is_some()
        && state
            .runtime_config
            .read()
            .await
            .allow_hw_transcode_software_fallback;
    start_hls_playlist_with_optional_fallback(
        &state.transcode_manager,
        params,
        session_id,
        device_id,
        item_id.to_string(),
        user_id_str,
        request_meta,
        &auth,
        q.media_source_id.as_deref(),
        retry,
    )
    .await
}

pub(super) async fn wait_for_playlist(
    playlist_path: &std::path::Path,
    mut exit_rx: tokio::sync::watch::Receiver<bool>,
    timeout: std::time::Duration,
) -> std::io::Result<String> {
    let deadline = tokio::time::Instant::now() + timeout;

    // Fast path: playlist is already written and contains the HLS header.
    if let Ok(content) = tokio::fs::read_to_string(playlist_path).await
        && content.contains("#EXTM3U")
    {
        return Ok(content);
    }

    // Watch the HLS output directory for atomic create/rename/modify events
    // (`-hls_flags ...+temp_file` renames `<storage_id>.m3u8.tmp` into place).
    let fs_notify = std::sync::Arc::new(tokio::sync::Notify::new());
    let watcher = playlist_path.parent().and_then(|parent| {
        use notify::Watcher;
        let notify_tx = std::sync::Arc::clone(&fs_notify);
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if res.is_ok() {
                notify_tx.notify_one();
            }
        })
        .ok()?;
        watcher
            .watch(parent, notify::RecursiveMode::NonRecursive)
            .ok()?;
        Some(watcher)
    });

    // Re-check once after attaching the watcher so a write racing with watcher
    // setup cannot cause a lost notification.
    if let Ok(content) = tokio::fs::read_to_string(playlist_path).await
        && content.contains("#EXTM3U")
    {
        return Ok(content);
    }

    loop {
        if *exit_rx.borrow() {
            return match tokio::fs::read_to_string(playlist_path).await {
                Ok(content) if content.contains("#EXTM3U") => Ok(content),
                Ok(_) => Err(std::io::Error::other(
                    "FFmpeg exited before HLS playlist header was written",
                )),
                Err(err) => Err(std::io::Error::new(
                    err.kind(),
                    format!("FFmpeg exited before HLS playlist became ready: {err}"),
                )),
            };
        }

        if tokio::time::Instant::now() >= deadline {
            return match tokio::fs::read_to_string(playlist_path).await {
                Ok(content) if content.contains("#EXTM3U") => Ok(content),
                Ok(_) => Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Timed out waiting for valid HLS playlist header (#EXTM3U)",
                )),
                Err(err) => Err(err),
            };
        }

        let notified = fs_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        if let Ok(content) = tokio::fs::read_to_string(playlist_path).await
            && content.contains("#EXTM3U")
        {
            return Ok(content);
        }

        // If the OS watcher could not be attached (e.g., inotify limit), fall
        // back to a bounded safety wake while preserving strict deadline/header checks.
        let wake_at = if watcher.is_some() {
            deadline
        } else {
            (tokio::time::Instant::now() + std::time::Duration::from_millis(100)).min(deadline)
        };

        tokio::select! {
            _ = notified => {}
            changed = exit_rx.changed() => {
                // Re-check once after process exit so a short clip that
                // finished cleanly still serves its completed playlist.
                match tokio::fs::read_to_string(playlist_path).await {
                    Ok(content) if content.contains("#EXTM3U") => return Ok(content),
                    Ok(_) => {
                        return Err(std::io::Error::other(
                            "FFmpeg exited before HLS playlist header was written",
                        ));
                    }
                    Err(err) if changed.is_err() || *exit_rx.borrow() => {
                        return Err(std::io::Error::new(
                            err.kind(),
                            format!("FFmpeg exited before HLS playlist became ready: {err}"),
                        ));
                    }
                    Err(_) => {}
                }
            }
            _ = tokio::time::sleep_until(wake_at) => {}
        }
    }
}
