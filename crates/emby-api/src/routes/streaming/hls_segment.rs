use super::*;
use emby_media::transcode::HlsSegmentOwnerMeta;

/// Preserve Emby's ID and policy errors for requests without a tracked output.
#[allow(clippy::result_large_err)]
async fn validate_untracked_hls_request(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: &str,
    query: &StreamQuery,
) -> Result<Option<i64>, Response> {
    let source = normalized_media_source_id(query);
    if parse_media_id(id).is_none() && source.is_none() {
        return Ok(None);
    }
    let (version_id, _, permissions) =
        resolve_streaming_item(state, auth, id, source.as_deref()).await?;
    if let Some(denial) = media_playback_denial(state, auth, &permissions).await {
        return Err(denial);
    }
    Ok(Some(version_id))
}

#[allow(clippy::result_large_err)]
async fn revalidate_hls_segment_fallback(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: &str,
    explicit_source: Option<&str>,
    meta: &HlsSegmentOwnerMeta,
) -> Result<Option<i64>, Response> {
    // Numeric IDs must be valid media IDs (`> 3`) matching the output binding;
    // non-numeric aliases are only valid when an explicit `MediaSourceId` is supplied
    // and matches the output's bound `media_source_id`.
    let requested_id = match parse_media_id(id) {
        Some(parsed_id) => Some(parsed_id.to_string()),
        None if id
            .trim()
            .parse::<i64>()
            .is_err_and(|e| matches!(e.kind(), std::num::IntErrorKind::InvalidDigit))
            && explicit_source.is_some() =>
        {
            None
        }
        None => return Ok(None),
    };
    if !meta.matches_request(requested_id.as_deref(), explicit_source) {
        return Ok(None);
    }
    let Some(owner_id) = parse_media_id(&meta.item_id) else {
        return Ok(None);
    };

    // Only an authorization failure on this output warrants retiring it.
    // A transient database error must not destroy a live session.
    let epoch_before = state.visible_library_ids_epoch();
    let authorized: AppResult<bool> = async {
        if !crate::routes::access::policy_allows(state, auth.user_id, "EnableMediaPlayback").await?
        {
            return Ok(false);
        }
        let owner =
            crate::routes::access::require_item_access(state, auth.user_id, owner_id).await?;
        Ok(owner.is_playable())
    }
    .await;
    match authorized {
        Ok(true) => {}
        Ok(false) | Err(AppError::NotFound(_) | AppError::Forbidden(_)) => {
            return Err(deny_hls_output(state, &meta.session_id).await);
        }
        Err(error) => return Err(error.into_response()),
    }

    // Before caching the new epoch, verify that the original catalog entry
    // is still accessible and selects the same physical version.
    let original = &meta.request_meta.requested_item_id;
    if !original.is_empty() && original != &meta.item_id {
        let (version_id, _, _) = resolve_streaming_item(
            state,
            auth,
            original,
            meta.request_meta.media_source_id.as_deref(),
        )
        .await?;
        if version_id != owner_id {
            return Ok(None);
        }
    }

    if state.visible_library_ids_epoch() == epoch_before {
        state.transcode_manager.refresh_hls_output_access_epoch(
            &meta.storage_id,
            &auth.user_id.to_string(),
            epoch_before,
        );
    }
    Ok(Some(owner_id))
}

async fn deny_hls_output(state: &ApiState, session_id: &str) -> Response {
    state.transcode_manager.cleanup_hls(session_id).await;
    AppError::Forbidden("Access to this media item is denied".into()).into_response()
}

pub(super) async fn fixed_hls_segment(
    method: Method,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, segment_id)): Path<(String, String)>,
    Query(q): Query<StreamQuery>,
    extension: &str,
    content_type: &str,
) -> Response {
    serve_hls_segment(
        &state,
        &auth,
        &id,
        &q,
        &format!("{segment_id}{extension}"),
        content_type,
        false,
        method != Method::HEAD,
    )
    .await
}

pub(super) async fn hls_segment_dynamic(
    method: Method,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    OriginalUri(uri): OriginalUri,
    Path((id, playlist_id, segment_file)): Path<(String, String, String)>,
    Query(q): Query<StreamQuery>,
) -> Response {
    let include_body = method != Method::HEAD;
    if playlist_id.eq_ignore_ascii_case("subs") {
        return serve_hls_subtitle_segment(&state, &auth, &id, &segment_file, &q, include_body)
            .await;
    }
    let (_, segment_container) = match split_hls_segment_file(&segment_file) {
        Some(parts) => parts,
        None => {
            return match validate_untracked_hls_request(&state, &auth, &id, &q).await {
                Err(response) => response,
                Ok(None) => missing_dynamic_hls_segment_response(include_body),
                Ok(Some(_)) => {
                    if include_body {
                        crate::router::emby_file_not_found_response(uri.path())
                    } else {
                        crate::router::emby_file_not_found_head_response(uri.path())
                    }
                }
            };
        }
    };
    let content_type = container_to_mime(segment_container);
    serve_hls_segment(
        &state,
        &auth,
        &id,
        &q,
        &segment_file,
        content_type,
        true,
        include_body,
    )
    .await
}

pub(super) fn split_hls_segment_file(segment_file: &str) -> Option<(&str, &str)> {
    if segment_file.contains('/') {
        return None;
    }
    segment_file.rsplit_once('.')
}

async fn serve_hls_segment_file(
    path: &std::path::Path,
    content_type: &str,
    dynamic_hls: bool,
    include_body: bool,
) -> Response {
    if include_body {
        match tokio::fs::File::open(path).await {
            Ok(file) => {
                let content_length = file.metadata().await.ok().map(|meta| meta.len());
                let stream =
                    ReaderStream::with_capacity(file, crate::media_io::MEDIA_STREAM_BUFFER_BYTES);
                let mut builder = Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, content_type);
                if let Some(len) = content_length {
                    builder = builder.header(header::CONTENT_LENGTH, len.to_string());
                }
                builder
                    .body(Body::from_stream(stream))
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                hls_segment_not_found_response(dynamic_hls, true)
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "Failed to open HLS segment");
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        }
    } else {
        match tokio::fs::metadata(path).await {
            Ok(metadata) => Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CONTENT_LENGTH, metadata.len().to_string())
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                hls_segment_not_found_response(dynamic_hls, false)
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "Failed to inspect HLS segment");
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn serve_hls_segment(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: &str,
    q: &StreamQuery,
    segment_name: &str,
    content_type: &str,
    dynamic_hls: bool,
    include_body: bool,
) -> Response {
    let user_id = auth.user_id.to_string();

    // Fast path: verify opaque 32-hex storage_id + user + requested item/source
    // + permission epoch purely in memory (0 PG queries per 3-second segment).
    let media_source_id = normalized_media_source_id(q);
    if let Some(parsed_id) = parse_media_id(id) {
        match state
            .transcode_manager
            .resolve_hls_segment_for_request(
                &parsed_id.to_string(),
                media_source_id.as_deref(),
                &user_id,
                state.visible_library_ids_epoch(),
                segment_name,
            )
            .await
        {
            Ok(Some(path)) => {
                return serve_hls_segment_file(&path, content_type, dynamic_hls, include_body)
                    .await;
            }
            Ok(None) => {}
            Err(error) => return error.into_response(),
        }
    }

    let Some(meta) = state
        .transcode_manager
        .hls_segment_owner_meta(&user_id, segment_name)
    else {
        return match validate_untracked_hls_request(state, auth, id, q).await {
            Err(response) => response,
            Ok(None) if !dynamic_hls => streaming_id_error(id),
            Ok(_) => hls_segment_not_found_response(dynamic_hls, include_body),
        };
    };
    let item_id =
        match revalidate_hls_segment_fallback(state, auth, id, media_source_id.as_deref(), &meta)
            .await
        {
            Ok(Some(item_id)) => item_id,
            Ok(None) => return hls_segment_not_found_response(false, include_body),
            Err(response) => return response,
        };
    match state
        .transcode_manager
        .resolve_hls_segment(&item_id.to_string(), &user_id, segment_name)
        .await
    {
        Ok(Some(path)) => {
            serve_hls_segment_file(&path, content_type, dynamic_hls, include_body).await
        }
        Ok(None) => hls_segment_not_found_response(dynamic_hls, include_body),
        Err(error) => error.into_response(),
    }
}

fn missing_dynamic_hls_segment_response(include_body: bool) -> Response {
    if include_body {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/plain")],
            DYNAMIC_HLS_MISSING_SEGMENT_ERROR,
        )
            .into_response();
    }
    // Emby's `hls1` HEAD handler omits the body but retains the length of the
    // matching GET error payload.
    Response::builder()
        .status(StatusCode::BAD_REQUEST)
        .header(header::CONTENT_TYPE, "text/plain")
        .header(
            header::CONTENT_LENGTH,
            DYNAMIC_HLS_MISSING_SEGMENT_ERROR.len().to_string(),
        )
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub(super) const MISSING_HLS_SUBTITLE_SEGMENT_ERROR: &str =
    "Exception of type 'MediaBrowser.Common.Extensions.ResourceNotFoundException' was thrown.";

pub(super) fn missing_hls_subtitle_segment_response(include_body: bool) -> Response {
    if include_body {
        return (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "text/plain")],
            MISSING_HLS_SUBTITLE_SEGMENT_ERROR,
        )
            .into_response();
    }
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CONTENT_TYPE, "text/plain")
        .header(
            header::CONTENT_LENGTH,
            MISSING_HLS_SUBTITLE_SEGMENT_ERROR.len().to_string(),
        )
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn hls_segment_not_found_response(dynamic_hls: bool, include_body: bool) -> Response {
    if dynamic_hls {
        missing_dynamic_hls_segment_response(include_body)
    } else {
        (StatusCode::NOT_FOUND, "Segment not found").into_response()
    }
}
