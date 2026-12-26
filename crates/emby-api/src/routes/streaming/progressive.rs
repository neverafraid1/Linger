use super::*;

pub(super) async fn video_stream(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    stream_item(
        &state,
        &auth,
        &id,
        q,
        "mp4",
        "video/mp4",
        headers,
        connect_info,
        false,
    )
    .await
}

pub(super) async fn video_stream_head(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
) -> Response {
    stream_item_head(&state, &auth, &id, &q, "video/mp4", false).await
}

pub(super) async fn stream_container(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, container)): Path<(String, String)>,
    Query(q): Query<StreamQuery>,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    let content_type = container_to_mime(&container);
    stream_item(
        &state,
        &auth,
        &id,
        q,
        &container,
        content_type,
        headers,
        connect_info,
        true,
    )
    .await
}

pub(super) async fn stream_container_head(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, container)): Path<(String, String)>,
    Query(q): Query<StreamQuery>,
) -> Response {
    let content_type = container_to_mime(&container);
    stream_item_head(&state, &auth, &id, &q, content_type, true).await
}

fn is_original_stream_file(stream_file_name: &str) -> bool {
    stream_file_name
        .split_once('.')
        .is_some_and(|(stem, _)| stem.eq_ignore_ascii_case("original"))
}

fn is_direct_stream_request(q: &StreamQuery) -> bool {
    q.static_param.unwrap_or(false)
}

pub(super) async fn video_stream_file(
    state: State<ApiState>,
    auth: Extension<AuthenticatedUser>,
    Path((id, stream_file_name)): Path<(String, String)>,
    Query(mut q): Query<StreamQuery>,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    let container = infer_stream_container(&stream_file_name, q.container.as_deref());
    if is_original_stream_file(&stream_file_name) {
        q.static_param = Some(true);
    }
    stream_container(
        state,
        auth,
        Path((id, container)),
        Query(q),
        headers,
        connect_info,
    )
    .await
}

pub(super) async fn video_stream_file_head(
    state: State<ApiState>,
    auth: Extension<AuthenticatedUser>,
    Path((id, stream_file_name)): Path<(String, String)>,
    Query(mut q): Query<StreamQuery>,
) -> Response {
    let container = infer_stream_container(&stream_file_name, q.container.as_deref());
    if is_original_stream_file(&stream_file_name) {
        q.static_param = Some(true);
    }
    stream_container_head(state, auth, Path((id, container)), Query(q)).await
}

pub(super) async fn audio_stream(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    stream_item(
        &state,
        &auth,
        &id,
        q,
        "mp3",
        "audio/mpeg",
        headers,
        connect_info,
        false,
    )
    .await
}

pub(super) async fn audio_stream_head(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
) -> Response {
    stream_item_head(&state, &auth, &id, &q, "audio/mpeg", false).await
}

async fn stream_item_head(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: &str,
    q: &StreamQuery,
    content_type: &str,
    explicit_container: bool,
) -> Response {
    let (_item_id, row, permissions) =
        match resolve_streaming_item(state, auth, id, q.media_source_id.as_deref()).await {
            Ok(item) => item,
            Err(response) => return response,
        };
    if let Some(response) = media_playback_denial(state, auth, &permissions).await {
        return response;
    }

    let path = match row.play_path().map(str::to_owned) {
        Some(p) => p,
        None => return (StatusCode::NOT_FOUND, "Item has no file path").into_response(),
    };

    if !is_direct_stream_request(q) {
        let video_codec = normalize_requested_video_codec(q.video_codec.as_deref(), "copy");
        let audio_codec = normalize_requested_audio_codec(q.audio_codec.as_deref(), "copy");
        if let Some(response) =
            transcode_policy_denial(&permissions, state, auth, &video_codec, &audio_codec).await
        {
            return response;
        }
        if let Some(ps_id) = q
            .play_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let device_id = q
                .device_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&auth.device_id);
            if state
                .transcode_manager
                .session_owned_by_other_caller(ps_id, auth.user_id, device_id)
            {
                return AppError::Forbidden(
                    "PlaySessionId belongs to another active session".into(),
                )
                .into_response();
            }
        }
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, content_type)
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    let content_type = direct_stream_content_type(&row, &path, content_type, explicit_container);
    let metadata_len = if is_remote_play_path(&path) {
        None
    } else {
        match tokio::fs::metadata(&path).await {
            Ok(metadata) => Some(metadata.len()),
            Err(error) => return media_io_error_response(&path, "metadata", error),
        }
    };
    let content_length = row
        .size
        .and_then(|size| u64::try_from(size).ok())
        // Scanner-created STRM versions use zero as an unknown wrapper size.
        // Reporting that sentinel as the playable resource length makes some
        // clients reject an otherwise valid local or remote stream.
        .filter(|size| *size > 0)
        .or(metadata_len);

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ACCEPT_RANGES, "bytes");
    if let Some(len) = content_length {
        builder = builder.header(header::CONTENT_LENGTH, len.to_string());
    }
    builder
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn head_content_type_for_item(
    row: &emby_db::models::MediaItemRow,
    play_path: &str,
    fallback: &str,
) -> String {
    if let Some(container) = row
        .container
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("strm"))
    {
        let mime = container_to_mime(container);
        if mime != "application/octet-stream" {
            return mime.to_string();
        }
    }

    let clean_path = play_path.split(['?', '#']).next().unwrap_or(play_path);
    if let Some(extension) = std::path::Path::new(clean_path)
        .extension()
        .and_then(|value| value.to_str())
    {
        let mime = container_to_mime(extension);
        if mime != "application/octet-stream" {
            return mime.to_string();
        }
    }

    fallback.to_string()
}

fn direct_stream_content_type(
    row: &emby_db::models::MediaItemRow,
    play_path: &str,
    requested_content_type: &str,
    explicit_container: bool,
) -> String {
    if explicit_container {
        requested_content_type.to_string()
    } else {
        head_content_type_for_item(row, play_path, requested_content_type)
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_item(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: &str,
    q: StreamQuery,
    container: &str,
    content_type: &str,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    explicit_container: bool,
) -> Response {
    let (item_id, row, permissions) =
        match resolve_streaming_item(state, auth, id, q.media_source_id.as_deref()).await {
            Ok(item) => item,
            Err(response) => return response,
        };
    let path = match row.play_path().map(str::to_owned) {
        Some(p) => p,
        None => return (StatusCode::NOT_FOUND, "Item has no file path").into_response(),
    };

    if let Some(response) = media_playback_denial(state, auth, &permissions).await {
        return response;
    }

    // Check if direct play (static=true)
    if is_direct_stream_request(&q) {
        if let Some(response) = try_direct_link_redirect(
            state,
            auth,
            &row,
            &path,
            DirectLinkRequest {
                request_type: DirectLinkRequestType::Stream,
                headers: &headers,
                connect_info,
                play_session_id: q.play_session_id.as_deref(),
            },
        )
        .await
        {
            if response.status() == StatusCode::FOUND
                && let Some(cd_path) = clouddrive_local_media_path(&row)
            {
                state
                    .clouddrive
                    .spawn_mark_direct(&auth.session_id, &cd_path, true);
            }
            return response;
        }
        let direct_content_type =
            direct_stream_content_type(&row, &path, content_type, explicit_container);
        if is_remote_play_path(&path) {
            return crate::media_io::relay_remote_media(
                &state.strm_relay,
                &path,
                &direct_content_type,
                headers,
                None,
            )
            .await;
        }
        return serve_file_with_range(&path, &direct_content_type, headers).await;
    }

    let video_codec = normalize_requested_video_codec(q.video_codec.as_deref(), "copy");
    let audio_codec = normalize_requested_audio_codec(q.audio_codec.as_deref(), "copy");
    if let Some(response) =
        transcode_policy_denial(&permissions, state, auth, &video_codec, &audio_codec).await
    {
        return response;
    }

    let session_id = q
        .play_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let device_id = q
        .device_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&auth.device_id)
        .to_owned();

    let params = build_transcode_params(
        state,
        &row,
        path,
        &q,
        video_codec,
        audio_codec,
        container.to_string(),
        None,
        None,
    )
    .await;

    // Clone Arc to avoid lifetime issues with the stream
    let tm = std::sync::Arc::clone(&state.transcode_manager);
    let content_type_owned = content_type.to_string();
    let id_owned = item_id.to_string();
    let allow_hw_fallback = params.hw_accel.is_some()
        && state
            .runtime_config
            .read()
            .await
            .allow_hw_transcode_software_fallback;

    match start_transcode_stream_body(
        &tm,
        params,
        session_id,
        device_id,
        id_owned,
        Some(auth.user_id),
        allow_hw_fallback,
    )
    .await
    {
        Ok(body) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, content_type_owned)
            .header(header::TRANSFER_ENCODING, "chunked")
            .body(body)
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn start_transcode_stream_body(
    tm: &emby_media::transcode::TranscodeManager,
    params: TranscodeParams,
    session_id: String,
    device_id: String,
    item_id: String,
    user_id: Option<uuid::Uuid>,
    allow_hw_fallback: bool,
) -> AppResult<Body> {
    use futures_util::StreamExt;

    if !allow_hw_fallback || params.hw_accel.is_none() {
        let stream = tm
            .start_stream(params, session_id, device_id, item_id, user_id)
            .await?;
        return Ok(Body::from_stream(stream));
    }

    let hw_accel = params.hw_accel;
    let mut sw_params = params.clone();
    sw_params.hw_accel = None;
    let mut stream = tm
        .start_stream(
            params,
            session_id.clone(),
            device_id.clone(),
            item_id.clone(),
            user_id,
        )
        .await?;

    let mut first_chunk: Option<Result<bytes::Bytes, std::io::Error>> = None;
    while let Some(item) = stream.next().await {
        match item {
            Ok(bytes) if bytes.is_empty() => continue,
            other => {
                first_chunk = Some(other);
                break;
            }
        }
    }

    match first_chunk {
        Some(Ok(bytes)) => {
            let combined =
                futures_util::stream::once(async move { Ok::<_, std::io::Error>(bytes) })
                    .chain(stream);
            Ok(Body::from_stream(combined))
        }
        None => {
            if stream
                .wait_for_unexpected_failure(std::time::Duration::from_millis(500))
                .await
            {
                tracing::warn!(
                    session_id = %session_id,
                    item_id = %item_id,
                    ?hw_accel,
                    "Hardware direct transcode exited before producing output; retrying once with software encoding"
                );
                let fallback = tm
                    .start_stream(sw_params, session_id, device_id, item_id, user_id)
                    .await?;
                Ok(Body::from_stream(fallback))
            } else {
                Ok(Body::from_stream(stream))
            }
        }
        Some(Err(err)) => {
            if stream
                .wait_for_unexpected_failure(std::time::Duration::from_millis(500))
                .await
            {
                tracing::warn!(
                    session_id = %session_id,
                    item_id = %item_id,
                    ?hw_accel,
                    %err,
                    "Hardware direct transcode errored before producing output; retrying once with software encoding"
                );
                let fallback = tm
                    .start_stream(sw_params, session_id, device_id, item_id, user_id)
                    .await?;
                Ok(Body::from_stream(fallback))
            } else {
                let failed =
                    futures_util::stream::once(
                        async move { Err::<bytes::Bytes, std::io::Error>(err) },
                    )
                    .chain(stream);
                Ok(Body::from_stream(failed))
            }
        }
    }
}

fn media_io_error_response(path: &str, op: &'static str, error: std::io::Error) -> Response {
    crate::media_io::file_io_error_response(
        path,
        "media",
        op,
        || (StatusCode::NOT_FOUND, "File not found").into_response(),
        error,
    )
}

/// 支持 Range 请求的文件服务（断点续传）
pub(crate) async fn serve_file_with_range(
    path: &str,
    content_type: &str,
    headers: HeaderMap,
) -> Response {
    let file_size = match tokio::fs::metadata(path).await {
        Ok(metadata) => metadata.len(),
        Err(error) => return media_io_error_response(path, "metadata", error),
    };
    crate::media_io::serve_local_media(path, file_size, content_type, headers, None)
        .await
        .unwrap_or_else(|(op, error)| {
            if op == "seek" {
                tracing::warn!(path, %error, "Media file seek failed");
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            } else {
                media_io_error_response(path, op, error)
            }
        })
}
