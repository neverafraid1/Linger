//! DynamicHlsService + VideoService + AudioService route handlers.

use axum::{
    Router,
    body::Body,
    extract::{Extension, OriginalUri, Path, Query, RawQuery, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use emby_core::error::{AppError, AppResult};
use emby_media::{
    command::TranscodeParams,
    strm::{StrmRelayHandler, redact_media_url},
};
use serde::Deserialize;
use serde_json::Value;
use tokio_util::io::ReaderStream;

use crate::media_io::container_to_mime;
use crate::middleware::{auth::AuthenticatedUser, public_ids::resolve_media_resource_id_cached};
use crate::routes::access::require_item_media_source_access;
use crate::routes::range::{OUT_OF_RANGE_MESSAGE, RangeRequest, parse_range_request};
use crate::state::ApiState;

fn query_token(auth: &AuthenticatedUser) -> String {
    urlencoding::encode(&auth.token).into_owned()
}

/// 从 media_items 行解析出实际播放路径。
/// strm 文件的真实路径/URL 存在 extra_data.StrmTarget，普通文件直接用 path。
fn resolve_play_path(row: &emby_db::models::MediaItemRow) -> Option<String> {
    row.play_path().map(str::to_string)
}

fn bitrate_kbps(bits_per_second: Option<u32>) -> Option<u32> {
    bits_per_second.map(|value| value.div_ceil(1_000))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SoftwareEncoderSettings {
    preset: Option<String>,
    constant_rate_factor: Option<u8>,
    use_abr_mode: Option<bool>,
    thread_count: Option<u16>,
    profile_limit: Option<String>,
    x264_options: Option<String>,
}

async fn configured_software_encoder_settings(
    state: &ApiState,
    video_codec: &str,
) -> SoftwareEncoderSettings {
    let setting_key = match video_codec {
        "h264" => "encoding_codec_parameters_libx264",
        "hevc" => "encoding_codec_parameters_libx265",
        _ => return SoftwareEncoderSettings::default(),
    };
    let saved = match emby_db::repo::settings::get(&state.db, setting_key).await {
        Ok(Some(saved)) => saved,
        Ok(None) => return SoftwareEncoderSettings::default(),
        Err(error) => {
            tracing::warn!(
                setting_key,
                %error,
                "Failed to load software encoder settings; falling back to defaults"
            );
            return SoftwareEncoderSettings::default();
        }
    };
    parse_software_encoder_settings(&saved)
}

fn parse_software_encoder_settings(saved: &str) -> SoftwareEncoderSettings {
    match serde_json::from_str::<SoftwareEncoderSettings>(saved) {
        Ok(settings) => settings,
        Err(error) => {
            tracing::warn!(
                %error,
                "Failed to parse software encoder settings JSON; falling back to defaults"
            );
            SoftwareEncoderSettings::default()
        }
    }
}

async fn configured_hardware_acceleration(
    state: &ApiState,
    video_codec: &str,
) -> Option<emby_media::hardware::HardwareAcceleration> {
    if !matches!(video_codec, "h264" | "hevc" | "av1") {
        return None;
    }

    let capabilities = state.transcode_manager.hardware_acceleration().await?;
    capabilities
        .supports_video_codec(video_codec)
        .then_some(capabilities.backend)
}

pub fn router() -> Router<ApiState> {
    Router::new()
        // Video streams (pre-routing NormalizeEmbyPath canonicalizes casing)
        .route(
            "/Videos/{id}/stream",
            get(video_stream).head(video_stream_head),
        )
        .route(
            "/Videos/{id}/stream.{container}",
            get(video_stream_container).head(video_stream_container_head),
        )
        .route(
            "/Videos/{id}/{stream_file_name}",
            get(video_stream_file).head(video_stream_file_head),
        )
        .route(
            "/Videos/{id}/master.m3u8",
            get(hls_master).head(hls_master_head),
        )
        .route("/Videos/{id}/main.m3u8", get(hls_main))
        .route("/Videos/{id}/live.m3u8", get(hls_live))
        .route("/Videos/{id}/subtitles.m3u8", get(hls_subtitles_playlist))
        .route(
            "/Videos/{id}/live_subtitles.m3u8",
            get(hls_subtitles_playlist),
        )
        .route("/Videos/{id}/index.bif", get(video_index_bif))
        .route("/Videos/{id}/{segment_id}/stream.ts", get(hls_segment_ts))
        .route("/Videos/{id}/{segment_id}/stream.aac", get(hls_segment_aac))
        .route(
            "/Videos/{id}/hls1/{playlist_id}/{*segment_file}",
            get(hls_segment_dynamic).head(hls_segment_dynamic_head),
        )
        .route(
            "/Videos/{id}/hls/{playlist_id}/{*segment_file}",
            get(hls_segment_dynamic).head(hls_segment_dynamic_head),
        )
        // Audio streams
        .route("/Audio/{id}/stream", get(audio_stream))
        .route(
            "/Audio/{id}/stream.{container}",
            get(audio_stream_container),
        )
        // Active encodings
        .route(
            "/Videos/ActiveEncodings",
            get(list_active_encodings)
                .head(list_active_encodings_head)
                .delete(cancel_active_encodings_inline),
        )
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct StreamQuery {
    media_source_id: Option<String>,
    device_id: Option<String>,
    play_session_id: Option<String>,
    video_codec: Option<String>,
    audio_codec: Option<String>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    audio_stream_index: Option<i32>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    video_stream_index: Option<i32>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    subtitle_stream_index: Option<i32>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    subtitle_segment_length: Option<i32>,
    #[serde(deserialize_with = "crate::query::empty_u32_as_none")]
    max_width: Option<u32>,
    #[serde(deserialize_with = "crate::query::empty_u32_as_none")]
    max_height: Option<u32>,
    #[serde(deserialize_with = "crate::query::empty_u32_as_none")]
    video_bit_rate: Option<u32>,
    #[serde(deserialize_with = "crate::query::empty_u32_as_none")]
    audio_bit_rate: Option<u32>,
    #[serde(deserialize_with = "crate::query::empty_u32_as_none")]
    audio_channels: Option<u32>,
    #[serde(deserialize_with = "crate::query::empty_u32_as_none")]
    audio_sample_rate: Option<u32>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    start_time_ticks: Option<i64>,
    container: Option<String>,
    #[serde(rename = "Static")]
    static_param: Option<bool>,
}

async fn video_stream(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response {
    let content_type = "video/mp4";
    stream_item(&state, &auth, &id, q, "mp4", content_type, headers, false).await
}

async fn video_stream_head(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
) -> Response {
    stream_item_head(
        &state,
        &auth,
        &id,
        q.media_source_id.as_deref(),
        "video/mp4",
        false,
    )
    .await
}

async fn video_stream_container(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, container)): Path<(String, String)>,
    Query(q): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response {
    let container = ffmpeg_container_name(&container);
    let content_type = container_to_mime(&container);
    stream_item(
        &state,
        &auth,
        &id,
        q,
        &container,
        content_type,
        headers,
        true,
    )
    .await
}

async fn video_stream_container_head(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, container)): Path<(String, String)>,
    Query(q): Query<StreamQuery>,
) -> Response {
    let container = ffmpeg_container_name(&container);
    let content_type = container_to_mime(&container);
    stream_item_head(
        &state,
        &auth,
        &id,
        q.media_source_id.as_deref(),
        content_type,
        true,
    )
    .await
}

async fn video_stream_file(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, stream_file_name)): Path<(String, String)>,
    Query(mut q): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response {
    let container = infer_stream_container(&stream_file_name, q.container.as_deref());
    if stream_file_name
        .split_once('.')
        .is_some_and(|(stem, _)| stem.eq_ignore_ascii_case("original"))
    {
        q.static_param = Some(true);
    }
    let content_type = container_to_mime(&container);
    stream_item(
        &state,
        &auth,
        &id,
        q,
        &container,
        content_type,
        headers,
        true,
    )
    .await
}

async fn video_stream_file_head(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, stream_file_name)): Path<(String, String)>,
    Query(q): Query<StreamQuery>,
) -> Response {
    let container = infer_stream_container(&stream_file_name, q.container.as_deref());
    let content_type = container_to_mime(&container);
    stream_item_head(
        &state,
        &auth,
        &id,
        q.media_source_id.as_deref(),
        content_type,
        true,
    )
    .await
}

async fn audio_stream(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response {
    stream_item(&state, &auth, &id, q, "mp3", "audio/mpeg", headers, false).await
}

async fn audio_stream_container(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, container)): Path<(String, String)>,
    Query(q): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response {
    let container = ffmpeg_container_name(&container);
    let content_type = container_to_mime(&container);
    stream_item(
        &state,
        &auth,
        &id,
        q,
        &container,
        content_type,
        headers,
        true,
    )
    .await
}

async fn media_playback_denial(state: &ApiState, user_id: uuid::Uuid) -> Option<Response> {
    match crate::routes::access::policy_denied_user_name(state, user_id, "EnableMediaPlayback")
        .await
    {
        Ok(Some(user_name)) => Some(
            (
                StatusCode::FORBIDDEN,
                [(header::CONTENT_TYPE, "text/plain")],
                format!("User {user_name} does not have access to MediaPlayback feature."),
            )
                .into_response(),
        ),
        Ok(None) => None,
        Err(error) => Some(error.into_response()),
    }
}

async fn stream_item_head(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: &str,
    media_source_id: Option<&str>,
    content_type: &str,
    explicit_container: bool,
) -> Response {
    let (_item_id, row) = match resolve_streaming_item(state, auth, id, media_source_id).await {
        Ok(item) => item,
        Err(response) => return response,
    };
    if let Some(response) = media_playback_denial(state, auth.user_id).await {
        return response;
    }

    let path = match resolve_play_path(&row) {
        Some(p) => p,
        None => return (StatusCode::NOT_FOUND, "Item has no file path").into_response(),
    };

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

async fn stream_item(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: &str,
    q: StreamQuery,
    container: &str,
    content_type: &str,
    headers: HeaderMap,
    explicit_container: bool,
) -> Response {
    let (item_id, row) =
        match resolve_streaming_item(state, auth, id, q.media_source_id.as_deref()).await {
            Ok(item) => item,
            Err(response) => return response,
        };
    let path = match resolve_play_path(&row) {
        Some(p) => p,
        None => return (StatusCode::NOT_FOUND, "Item has no file path").into_response(),
    };

    if let Some(response) = media_playback_denial(state, auth.user_id).await {
        return response;
    }

    // Check if direct play (static=true)
    if q.static_param.unwrap_or(false) {
        let direct_content_type =
            direct_stream_content_type(&row, &path, content_type, explicit_container);
        if is_remote_play_path(&path) {
            return relay_remote_with_range(
                &state.strm_relay,
                &path,
                &direct_content_type,
                headers,
            )
            .await;
        }
        return serve_file_with_range(&path, &direct_content_type, headers).await;
    }

    let video_codec = normalize_requested_video_codec(q.video_codec.as_deref(), "copy");
    let audio_codec = normalize_requested_audio_codec(q.audio_codec.as_deref(), "copy");
    let needs_video_transcode = !video_codec.eq_ignore_ascii_case("copy");
    let needs_audio_transcode = !audio_codec.eq_ignore_ascii_case("copy");
    if needs_video_transcode {
        match crate::routes::access::policy_denied_user_name(
            state,
            auth.user_id,
            "EnableVideoPlaybackTranscoding",
        )
        .await
        {
            Ok(Some(user_name)) => {
                return (
                    StatusCode::FORBIDDEN,
                    [(header::CONTENT_TYPE, "text/plain")],
                    format!(
                        "User {user_name} does not have access to VideoPlaybackTranscoding feature."
                    ),
                )
                    .into_response();
            }
            Ok(None) => {}
            Err(error) => return error.into_response(),
        }
    }
    if needs_audio_transcode {
        match crate::routes::access::policy_denied_user_name(
            state,
            auth.user_id,
            "EnableAudioPlaybackTranscoding",
        )
        .await
        {
            Ok(Some(user_name)) => {
                return (
                    StatusCode::FORBIDDEN,
                    [(header::CONTENT_TYPE, "text/plain")],
                    format!(
                        "User {user_name} does not have access to AudioPlaybackTranscoding feature."
                    ),
                )
                    .into_response();
            }
            Ok(None) => {}
            Err(error) => return error.into_response(),
        }
    }

    let start_secs = q.start_time_ticks.map(|t| t as f64 / 10_000_000.0);
    let session_id = q
        .play_session_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let device_id = q
        .device_id
        .clone()
        .unwrap_or_else(|| auth.device_id.clone());

    let encoder_settings = configured_software_encoder_settings(state, &video_codec).await;
    let hw_accel = configured_hardware_acceleration(state, &video_codec).await;
    let params = TranscodeParams {
        input: path,
        video_codec: Some(video_codec),
        audio_codec: Some(audio_codec),
        max_width: q.max_width,
        max_height: q.max_height,
        video_bitrate: bitrate_kbps(q.video_bit_rate),
        audio_bitrate: bitrate_kbps(q.audio_bit_rate),
        audio_channels: q.audio_channels,
        audio_sample_rate: q.audio_sample_rate,
        container: container.to_string(),
        start_time_secs: start_secs,
        video_stream_index: q.video_stream_index,
        audio_stream_index: q.audio_stream_index,
        subtitle_stream_index: q.subtitle_stream_index,
        video_preset: encoder_settings.preset,
        video_constant_rate_factor: encoder_settings.constant_rate_factor,
        video_use_abr_mode: encoder_settings.use_abr_mode,
        video_thread_count: encoder_settings.thread_count,
        video_profile_limit: encoder_settings.profile_limit,
        video_x264_options: encoder_settings.x264_options,
        source_video_codec: row.video_codec.clone(),
        hw_accel,
        ..Default::default()
    };

    // Clone Arc to avoid lifetime issues with the stream
    let tm = std::sync::Arc::clone(&state.transcode_manager);
    let content_type_owned = content_type.to_string();
    let id_owned = item_id.to_string();

    let stream_result = tm
        .start_stream(params, session_id, device_id, id_owned)
        .await;

    match stream_result {
        Ok(stream) => {
            let body = Body::from_stream(stream);
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type_owned)
                .header(header::TRANSFER_ENCODING, "chunked")
                .body(body)
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(e) => e.into_response(),
    }
}

const OBJECT_REFERENCE_NOT_SET: &str = "Object reference not set to an instance of an object.";
const DYNAMIC_HLS_MISSING_SEGMENT_ERROR: &str = "Value cannot be null. (Parameter 'key')";
const UNRECOGNIZED_GUID_FORMAT: &str = "Unrecognized Guid format.";
const NON_MEDIA_SOURCE_CAST: &str = "Unable to cast object of type 'MediaBrowser.Controller.Entities.AggregateFolder' to type 'MediaBrowser.Controller.Entities.IHasMediaSources'.";

async fn resolve_streaming_item(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: &str,
    media_source_id: Option<&str>,
) -> Result<(uuid::Uuid, emby_db::models::MediaItemRow), Response> {
    let item_id = match resolve_media_resource_id_cached(state, id).await {
        Ok(Some(item_id)) => item_id,
        Ok(None) => return Err(streaming_id_error(id)),
        Err(error) => return Err(error.into_response()),
    };

    let row = require_item_media_source_access(state, auth.user_id, item_id, media_source_id)
        .await
        .map_err(|error| error.into_response())?;
    if !row.is_playable() {
        return Err(plain_streaming_error(NON_MEDIA_SOURCE_CAST));
    }
    Ok((row.id, row))
}

fn streaming_id_error(id: &str) -> Response {
    let well_formed = uuid::Uuid::parse_str(id).is_ok() || id.parse::<i64>().is_ok();
    plain_streaming_error(if well_formed {
        OBJECT_REFERENCE_NOT_SET
    } else {
        UNRECOGNIZED_GUID_FORMAT
    })
}

fn plain_streaming_error(message: &'static str) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(header::CONTENT_TYPE, "text/plain")],
        message,
    )
        .into_response()
}

fn is_remote_play_path(path: &str) -> bool {
    let path = path.to_lowercase();
    path.starts_with("http://")
        || path.starts_with("https://")
        || path.starts_with("rtmp://")
        || path.starts_with("rtsp://")
}

fn infer_stream_container(stream_file_name: &str, query_container: Option<&str>) -> String {
    let container = query_container
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::path::Path::new(stream_file_name)
                .extension()
                .and_then(|v| v.to_str())
        })
        .unwrap_or("mp4")
        .trim_start_matches('.')
        .to_ascii_lowercase();

    ffmpeg_container_name(&container)
}

fn normalize_requested_video_codec(raw: Option<&str>, default: &str) -> String {
    normalize_requested_codec(raw, default, &["copy", "h264", "hevc", "av1", "vp9", "vp8"])
}

fn normalize_requested_audio_codec(raw: Option<&str>, default: &str) -> String {
    normalize_requested_codec(
        raw,
        default,
        &[
            "copy",
            "aac",
            "mp3",
            "libopus",
            "ac3",
            "eac3",
            "flac",
            "libvorbis",
        ],
    )
}

fn normalize_requested_codec(raw: Option<&str>, default: &str, supported: &[&str]) -> String {
    let Some(raw) = raw else {
        return default.to_string();
    };
    let mut first_valid: Option<String> = None;
    for candidate in raw.split(',') {
        let normalized = match candidate.trim().to_ascii_lowercase().as_str() {
            "" => continue,
            "avc" | "x264" => "h264".to_string(),
            "h265" | "x265" => "hevc".to_string(),
            "libmp3lame" => "mp3".to_string(),
            "opus" => "libopus".to_string(),
            "vorbis" => "libvorbis".to_string(),
            other => other.to_string(),
        };
        if supported.iter().any(|s| *s == normalized) {
            return normalized;
        }
        if first_valid.is_none() {
            first_valid = Some(normalized);
        }
    }
    first_valid.unwrap_or_else(|| default.to_string())
}

fn ffmpeg_container_name(container: &str) -> String {
    let normalized = container.trim_start_matches('.').to_ascii_lowercase();
    match normalized.as_str() {
        // Emby clients commonly encode output containers by file extension
        // (`.ts`, `.mkv`, `.m4v`), while FFmpeg expects muxer names.
        "ts" | "m2ts" | "mts" => "mpegts".to_string(),
        "mkv" => "matroska".to_string(),
        "m4v" => "mp4".to_string(),
        _ => normalized,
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
    // 获取文件元数据
    let metadata = match tokio::fs::metadata(path).await {
        Ok(m) => m,
        Err(error) => return media_io_error_response(path, "metadata", error),
    };
    let file_size = metadata.len();

    // 解析 Range 头
    let range_header = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    if let Some(range_str) = range_header {
        match parse_range_request(&range_str, file_size) {
            RangeRequest::OutOfRange => {
                return (
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [(header::CONTENT_TYPE, "text/plain")],
                    OUT_OF_RANGE_MESSAGE,
                )
                    .into_response();
            }
            RangeRequest::Valid { start, end } => {
                let length = end - start + 1;

                let file = match tokio::fs::File::open(path).await {
                    Ok(f) => f,
                    Err(error) => return media_io_error_response(path, "open_range", error),
                };

                use tokio::io::AsyncSeekExt;
                let mut file = file;
                if let Err(error) = file.seek(std::io::SeekFrom::Start(start)).await {
                    tracing::warn!(path, start, %error, "Media file seek failed");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }

                let limited = tokio::io::AsyncReadExt::take(file, length);
                let stream = ReaderStream::with_capacity(
                    limited,
                    crate::media_io::MEDIA_STREAM_BUFFER_BYTES,
                );
                let body = Body::from_stream(stream);

                return Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_TYPE, content_type)
                    .header(header::CONTENT_LENGTH, length.to_string())
                    .header(
                        header::CONTENT_RANGE,
                        format!("bytes {start}-{end}/{file_size}"),
                    )
                    .header(header::ACCEPT_RANGES, "bytes")
                    .body(body)
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
            RangeRequest::Ignore => {}
        }
    }

    // 无 Range 头，返回完整文件
    match tokio::fs::File::open(path).await {
        Ok(file) => {
            let stream =
                ReaderStream::with_capacity(file, crate::media_io::MEDIA_STREAM_BUFFER_BYTES);
            let body = Body::from_stream(stream);
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CONTENT_LENGTH, file_size.to_string())
                .header(header::ACCEPT_RANGES, "bytes")
                .body(body)
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(error) => media_io_error_response(path, "open", error),
    }
}

fn serve_bif_bytes(bytes: Vec<u8>, headers: HeaderMap) -> Response {
    let file_size = bytes.len() as u64;
    let range_header = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok());
    if let Some(range_header) = range_header {
        match parse_range_request(range_header, file_size) {
            RangeRequest::OutOfRange => {
                return (
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [(header::CONTENT_TYPE, "text/plain")],
                    OUT_OF_RANGE_MESSAGE,
                )
                    .into_response();
            }
            RangeRequest::Valid { start, end } => {
                let start = start as usize;
                let end = end as usize;
                let length = end - start + 1;
                return Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .header(header::CONTENT_LENGTH, length.to_string())
                    .header(
                        header::CONTENT_RANGE,
                        format!("bytes {start}-{end}/{file_size}"),
                    )
                    .header(header::ACCEPT_RANGES, "bytes")
                    .body(Body::from(bytes[start..=end].to_vec()))
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
            RangeRequest::Ignore => {}
        }
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, file_size.to_string())
        .header(header::ACCEPT_RANGES, "bytes")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn relay_remote_with_range(
    relay: &StrmRelayHandler,
    url: &str,
    fallback_content_type: &str,
    headers: HeaderMap,
) -> Response {
    let range_header = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    match relay.relay(url, range_header).await {
        Ok(remote) => {
            let status = StatusCode::from_u16(remote.status).unwrap_or(StatusCode::OK);
            let content_type = if remote.content_type.trim().is_empty() {
                fallback_content_type.to_string()
            } else {
                remote.content_type
            };
            let mut builder = Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::ACCEPT_RANGES, "bytes");
            if let Some(len) = remote.content_length {
                builder = builder.header(header::CONTENT_LENGTH, len.to_string());
            }
            if let Some(range) = remote.content_range {
                builder = builder.header(header::CONTENT_RANGE, range);
            }
            builder
                .body(Body::from_stream(remote.stream))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(err) => {
            tracing::warn!(
                "Remote STRM direct relay failed for {}: {err}",
                redact_media_url(url)
            );
            (StatusCode::BAD_GATEWAY, "Remote STRM source unavailable").into_response()
        }
    }
}

async fn hls_master(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
) -> Response {
    let (_, row) =
        match resolve_streaming_item(&state, &auth, &id, q.media_source_id.as_deref()).await {
            Ok(item) => item,
            Err(response) => return response,
        };
    let path = match resolve_play_path(&row) {
        Some(p) => p,
        None => return (StatusCode::NOT_FOUND, "Item has no file path").into_response(),
    };

    if path.trim().is_empty() {
        return (StatusCode::NOT_FOUND, "Item has no file path").into_response();
    }

    if let Some(response) = media_playback_denial(&state, auth.user_id).await {
        return response;
    }

    let video_transcoding_enabled = crate::routes::access::policy_denied_user_name(
        &state,
        auth.user_id,
        "EnableVideoPlaybackTranscoding",
    )
    .await
    .map(|denied| denied.is_none());
    let video_transcoding_enabled = match video_transcoding_enabled {
        Ok(enabled) => enabled,
        Err(error) => return error.into_response(),
    };
    let token = query_token(&auth);
    let content = build_hls_master_playlist(&row, &token, video_transcoding_enabled, &q);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
        .body(Body::from(content))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn hls_media_playlist(
    state: ApiState,
    auth: AuthenticatedUser,
    id: String,
    q: StreamQuery,
) -> Response {
    let (item_id, row) =
        match resolve_streaming_item(&state, &auth, &id, q.media_source_id.as_deref()).await {
            Ok(item) => item,
            Err(response) => return response,
        };
    let path = match resolve_play_path(&row) {
        Some(p) => p,
        None => return (StatusCode::NOT_FOUND, "Item has no file path").into_response(),
    };

    if let Some(response) = media_playback_denial(&state, auth.user_id).await {
        return response;
    }

    let session_id = q
        .play_session_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let device_id = q
        .device_id
        .clone()
        .unwrap_or_else(|| auth.device_id.clone());

    let video_codec = normalize_requested_video_codec(q.video_codec.as_deref(), "h264");
    let audio_codec = normalize_requested_audio_codec(q.audio_codec.as_deref(), "aac");
    if !video_codec.eq_ignore_ascii_case("copy") {
        match crate::routes::access::policy_denied_user_name(
            &state,
            auth.user_id,
            "EnableVideoPlaybackTranscoding",
        )
        .await
        {
            Ok(Some(user_name)) => {
                return (
                    StatusCode::FORBIDDEN,
                    [(header::CONTENT_TYPE, "text/plain")],
                    format!(
                        "User {user_name} does not have access to VideoPlaybackTranscoding feature."
                    ),
                )
                    .into_response();
            }
            Ok(None) => {}
            Err(error) => return error.into_response(),
        }
    }
    if !audio_codec.eq_ignore_ascii_case("copy") {
        match crate::routes::access::policy_denied_user_name(
            &state,
            auth.user_id,
            "EnableAudioPlaybackTranscoding",
        )
        .await
        {
            Ok(Some(user_name)) => {
                return (
                    StatusCode::FORBIDDEN,
                    [(header::CONTENT_TYPE, "text/plain")],
                    format!(
                        "User {user_name} does not have access to AudioPlaybackTranscoding feature."
                    ),
                )
                    .into_response();
            }
            Ok(None) => {}
            Err(error) => return error.into_response(),
        }
    }

    let encoder_settings = configured_software_encoder_settings(&state, &video_codec).await;
    let hw_accel = configured_hardware_acceleration(&state, &video_codec).await;
    let params = TranscodeParams {
        input: path,
        video_codec: Some(video_codec),
        audio_codec: Some(audio_codec),
        max_width: q.max_width,
        max_height: q.max_height,
        video_bitrate: bitrate_kbps(q.video_bit_rate),
        audio_bitrate: bitrate_kbps(q.audio_bit_rate),
        audio_channels: q.audio_channels,
        audio_sample_rate: q.audio_sample_rate,
        container: "hls".into(),
        start_time_secs: q.start_time_ticks.map(|ticks| ticks as f64 / 10_000_000.0),
        video_stream_index: q.video_stream_index,
        audio_stream_index: q.audio_stream_index,
        subtitle_stream_index: q.subtitle_stream_index,
        hls_segment_duration: Some(3),
        play_session_id: Some(session_id.clone()),
        video_preset: encoder_settings.preset,
        video_constant_rate_factor: encoder_settings.constant_rate_factor,
        video_use_abr_mode: encoder_settings.use_abr_mode,
        video_thread_count: encoder_settings.thread_count,
        video_profile_limit: encoder_settings.profile_limit,
        video_x264_options: encoder_settings.x264_options,
        source_video_codec: row.video_codec.clone(),
        hw_accel,
        ..Default::default()
    };

    match state
        .transcode_manager
        .start_hls(
            params,
            session_id.clone(),
            device_id,
            item_id.to_string(),
            auth.user_id.to_string(),
        )
        .await
    {
        Ok(handle) => {
            match wait_for_playlist(
                &handle.playlist_path,
                handle.exit_rx,
                std::time::Duration::from_secs(12),
            )
            .await
            {
                Ok(content) => {
                    let token = query_token(&auth);
                    let content =
                        rewrite_hls_playlist_urls(&content, &token, q.media_source_id.as_deref());
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
                        .body(Body::from(content))
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
                }
                Err(error) => {
                    tracing::warn!(
                        session_id = %session_id,
                        item_id = %item_id,
                        playlist = %handle.playlist_path.display(),
                        %error,
                        "HLS playlist did not become ready"
                    );
                    (StatusCode::SERVICE_UNAVAILABLE, "Playlist not ready yet").into_response()
                }
            }
        }
        Err(e) => e.into_response(),
    }
}

async fn hls_master_head(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
) -> Response {
    if let Err(response) =
        resolve_streaming_item(&state, &auth, &id, q.media_source_id.as_deref()).await
    {
        return response;
    }
    if let Some(response) = media_playback_denial(&state, auth.user_id).await {
        return response;
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn wait_for_playlist(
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

fn build_hls_master_playlist(
    row: &emby_db::models::MediaItemRow,
    token: &str,
    video_transcoding_enabled: bool,
    q: &StreamQuery,
) -> String {
    let bandwidth = q
        .video_bit_rate
        .map(u64::from)
        .unwrap_or_else(|| hls_bandwidth(row));
    let average_bandwidth = (bandwidth as f64 * 0.85).round() as u64;
    let (width, height) = hls_resolution(row).unwrap_or((1920, 1080));
    let frame_rate = hls_frame_rate(row).unwrap_or(24.0);
    let direct_stream_attributes = (!video_transcoding_enabled)
        .then(|| hls_direct_stream_attributes(row))
        .unwrap_or_default();

    let mut query_parts = vec![
        format!("api_key={token}"),
        "SegmentContainer=ts".to_string(),
    ];
    let play_session_id = q
        .play_session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
    query_parts.push(format!(
        "PlaySessionId={}",
        urlencoding::encode(&play_session_id)
    ));
    if let Some(value) = q.device_id.as_deref().filter(|v| !v.is_empty()) {
        query_parts.push(format!("DeviceId={}", urlencoding::encode(value)));
    }
    if let Some(value) = q.media_source_id.as_deref().filter(|v| !v.is_empty()) {
        query_parts.push(format!("MediaSourceId={}", urlencoding::encode(value)));
    }
    if let Some(value) = q.video_codec.as_deref().filter(|v| !v.is_empty()) {
        query_parts.push(format!("VideoCodec={}", urlencoding::encode(value)));
    }
    if let Some(value) = q.audio_codec.as_deref().filter(|v| !v.is_empty()) {
        query_parts.push(format!("AudioCodec={}", urlencoding::encode(value)));
    }
    if let Some(v) = q.video_stream_index {
        query_parts.push(format!("VideoStreamIndex={v}"));
    }
    if let Some(v) = q.audio_stream_index {
        query_parts.push(format!("AudioStreamIndex={v}"));
    }
    if let Some(v) = q.subtitle_stream_index {
        query_parts.push(format!("SubtitleStreamIndex={v}"));
    }
    if let Some(v) = q.max_width {
        query_parts.push(format!("MaxWidth={v}"));
    }
    if let Some(v) = q.max_height {
        query_parts.push(format!("MaxHeight={v}"));
    }
    if let Some(v) = q.video_bit_rate {
        query_parts.push(format!("VideoBitRate={v}"));
    }
    if let Some(v) = q.audio_bit_rate {
        query_parts.push(format!("AudioBitRate={v}"));
    }
    if let Some(v) = q.audio_channels {
        query_parts.push(format!("AudioChannels={v}"));
    }
    if let Some(v) = q.audio_sample_rate {
        query_parts.push(format!("AudioSampleRate={v}"));
    }
    if let Some(v) = q.start_time_ticks {
        query_parts.push(format!("StartTimeTicks={v}"));
    }

    format!(
        "#EXTM3U\n\
         #EXT-X-VERSION:3\n\
         #EXT-X-INDEPENDENT-SEGMENTS\n\
         #EXT-X-STREAM-INF:BANDWIDTH={bandwidth},AVERAGE-BANDWIDTH={average_bandwidth}{direct_stream_attributes},RESOLUTION={width}x{height},FRAME-RATE={frame_rate:.3}\n\
         main.m3u8?{}\n",
        query_parts.join("&")
    )
}

/// Emby advertises source codec capabilities in the HLS master only when the
/// user's policy disallows video transcoding. Clients use this to decide if
/// direct HLS is possible before requesting the media playlist.
fn hls_direct_stream_attributes(row: &emby_db::models::MediaItemRow) -> String {
    hls_direct_stream_attributes_for_streams(&row.media_streams)
}

fn hls_direct_stream_attributes_for_streams(media_streams: &Value) -> String {
    let streams = media_streams.as_array();
    let video = streams.and_then(|streams| {
        streams.iter().find(|stream| {
            stream
                .get("Type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.eq_ignore_ascii_case("Video"))
        })
    });
    let audio = streams.and_then(|streams| {
        streams.iter().find(|stream| {
            stream
                .get("Type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.eq_ignore_ascii_case("Audio"))
        })
    });

    let mut attributes = String::new();
    if video
        .and_then(|stream| stream.get("ColorTransfer"))
        .and_then(Value::as_str)
        .is_some_and(|transfer| transfer.eq_ignore_ascii_case("smpte2084"))
    {
        attributes.push_str(",VIDEO-RANGE=PQ");
    }
    if let (Some(video_codec), Some(audio_codec)) = (
        video.and_then(hls_video_codec),
        audio.and_then(hls_audio_codec),
    ) {
        attributes.push_str(&format!(",CODECS=\"{video_codec},{audio_codec}\""));
    }
    attributes
}

fn hls_video_codec(stream: &Value) -> Option<String> {
    let codec = stream.get("Codec")?.as_str()?.to_ascii_lowercase();
    let profile = stream.get("Profile")?.as_str()?;
    match codec.as_str() {
        "h264" | "avc" => hls_h264_codec(profile, hls_stream_level(stream)),
        "hevc" | "h265" => hls_hevc_codec(profile),
        _ => None,
    }
}

fn hls_stream_level(stream: &Value) -> Option<i64> {
    let level = stream.get("Level")?;
    level.as_i64().or_else(|| {
        level.as_f64().and_then(|value| {
            (value.is_finite() && value.fract() == 0.0 && value >= 0.0 && value <= i64::MAX as f64)
                .then_some(value as i64)
        })
    })
}

fn hls_h264_codec(profile: &str, level: Option<i64>) -> Option<String> {
    let profile = match profile.to_ascii_lowercase().as_str() {
        "baseline" | "constrained baseline" => "42",
        "main" => "4d",
        "extended" => "58",
        "high" => "64",
        "high 10" => "6e",
        "high 4:2:2" => "7a",
        "high 4:4:4 predictive" => "f4",
        _ => return None,
    };
    let level = u8::try_from(level?).ok()?;
    Some(format!("avc1.{profile}00{level:02x}"))
}

fn hls_hevc_codec(profile: &str) -> Option<String> {
    match profile.to_ascii_lowercase().as_str() {
        // These strings are the profile-level identifiers emitted by Emby for
        // HLS direct-stream planning, not a direct copy of FFprobe's level.
        "main" => Some("hvc1.1.4.L126.B0".into()),
        "main 10" => Some("hvc1.2.4.L150.B0".into()),
        _ => None,
    }
}

fn hls_audio_codec(stream: &Value) -> Option<&'static str> {
    let codec = stream.get("Codec")?.as_str()?;
    let profile = stream.get("Profile")?.as_str()?;
    (codec.eq_ignore_ascii_case("aac") && profile.eq_ignore_ascii_case("LC")).then_some("mp4a.40.2")
}

fn hls_bandwidth(row: &emby_db::models::MediaItemRow) -> u64 {
    let stream_bitrate = row.media_streams.as_array().and_then(|streams| {
        streams
            .iter()
            .filter(|stream| {
                stream
                    .get("Type")
                    .and_then(|v| v.as_str())
                    .is_some_and(|t| t.eq_ignore_ascii_case("Video"))
            })
            .find_map(|stream| stream.get("BitRate").and_then(|v| v.as_u64()))
    });
    stream_bitrate
        .or_else(|| {
            let size = row.size? as f64;
            let duration = row.run_time_ticks? as f64 / 10_000_000.0;
            (duration > 0.0).then(|| ((size * 8.0) / duration).round() as u64)
        })
        .unwrap_or(8_000_000)
        .max(64_000)
}

fn hls_resolution(row: &emby_db::models::MediaItemRow) -> Option<(i32, i32)> {
    match (row.width, row.height) {
        (Some(width), Some(height)) if width > 0 && height > 0 => Some((width, height)),
        _ => row.media_streams.as_array().and_then(|streams| {
            streams
                .iter()
                .filter(|stream| {
                    stream
                        .get("Type")
                        .and_then(|v| v.as_str())
                        .is_some_and(|t| t.eq_ignore_ascii_case("Video"))
                })
                .find_map(|stream| {
                    let width =
                        i32::try_from(stream.get("Width").and_then(|v| v.as_i64())?).ok()?;
                    let height =
                        i32::try_from(stream.get("Height").and_then(|v| v.as_i64())?).ok()?;
                    (width > 0 && height > 0).then_some((width, height))
                })
        }),
    }
}

fn hls_frame_rate(row: &emby_db::models::MediaItemRow) -> Option<f32> {
    row.average_frame_rate.filter(|fps| *fps > 0.0).or_else(|| {
        row.media_streams.as_array().and_then(|streams| {
            streams
                .iter()
                .filter(|stream| {
                    stream
                        .get("Type")
                        .and_then(|v| v.as_str())
                        .is_some_and(|t| t.eq_ignore_ascii_case("Video"))
                })
                .find_map(|stream| {
                    stream
                        .get("AverageFrameRate")
                        .and_then(|v| v.as_f64())
                        .filter(|fps| *fps > 0.0)
                        .map(|fps| fps as f32)
                })
        })
    })
}

fn rewrite_hls_playlist_urls(content: &str, token: &str, media_source_id: Option<&str>) -> String {
    let media_source_query = media_source_id
        .filter(|value| !value.is_empty())
        .map(|value| format!("&MediaSourceId={}", urlencoding::encode(value)))
        .unwrap_or_default();
    content
        .lines()
        .map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.contains("api_key=") {
                line.to_string()
            } else if is_hls_segment_reference(trimmed) && !trimmed.contains('/') {
                format!(
                    "{}{}",
                    append_hls_api_key(&format!("hls1/main/{trimmed}"), token),
                    media_source_query
                )
            } else if trimmed.contains('?') {
                format!("{line}&api_key={token}{media_source_query}")
            } else {
                format!("{line}?api_key={token}{media_source_query}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_hls_segment_reference(line: &str) -> bool {
    let path = line.split('?').next().unwrap_or(line).to_ascii_lowercase();
    path.ends_with(".ts") || path.ends_with(".aac") || path.ends_with(".m4s")
}

fn append_hls_api_key(url: &str, token: &str) -> String {
    if url.contains('?') {
        format!("{url}&api_key={token}")
    } else {
        format!("{url}?api_key={token}")
    }
}

async fn hls_main(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
) -> Response {
    hls_media_playlist(state, auth, id, q).await
}

async fn hls_live(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
) -> Response {
    hls_media_playlist(state, auth, id, q).await
}

async fn hls_subtitles_playlist(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let segment_length = match crate::query::parse_emby_optional_i32_query_parameter(
        raw_query.as_deref(),
        "SubtitleSegmentLength",
    ) {
        Ok(length) => length.unwrap_or_default(),
        Err(error) => return error.into_response(),
    };
    let current_subtitle_stream_index = match crate::query::parse_emby_optional_i32_query_parameter(
        raw_query.as_deref(),
        "CurrentSubtitleStreamIndex",
    ) {
        Ok(index) => index.unwrap_or_default(),
        Err(error) => return error.into_response(),
    };
    let Some(media_source_id) =
        crate::query::parse_emby_string_query_parameter(raw_query.as_deref(), "MediaSourceId")
            .filter(|value| !value.is_empty())
    else {
        return hls_subtitle_object_reference_response();
    };
    let (_, row) =
        match resolve_streaming_item(&state, &auth, &id, Some(media_source_id.as_str())).await {
            Ok(item) => item,
            Err(response) => return response,
        };
    if !crate::routes::subtitles::media_source_id_matches(
        &row.media_sources,
        row.public_id,
        &media_source_id,
    ) {
        return hls_subtitle_object_reference_response();
    }
    let manifest_subtitles =
        crate::query::parse_emby_string_query_parameter(raw_query.as_deref(), "ManifestSubtitles")
            .unwrap_or_default();
    let play_session_id =
        crate::query::parse_emby_string_query_parameter(raw_query.as_deref(), "PlaySessionId")
            .unwrap_or_default();
    let playlist = hls_subtitle_playlist(
        &media_source_id,
        current_subtitle_stream_index,
        segment_length,
        hls_subtitle_runtime_ticks(&row, &media_source_id),
        &manifest_subtitles,
        &play_session_id,
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
        .body(Body::from(playlist))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn hls_subtitle_playlist(
    media_source_id: &str,
    current_subtitle_stream_index: i32,
    subtitle_segment_length: i32,
    runtime_ticks: Option<i64>,
    manifest_subtitles: &str,
    play_session_id: &str,
) -> String {
    const TICKS_PER_SECOND: i64 = 10_000_000;
    let runtime_ticks = runtime_ticks.unwrap_or_default().max(0);
    let mut playlist = String::from("#EXTM3U\n");

    if subtitle_segment_length <= 0 {
        let duration = runtime_ticks.saturating_add(TICKS_PER_SECOND - 1) / TICKS_PER_SECOND;
        playlist.push_str(&format!(
            "#EXT-X-TARGETDURATION:{duration}\n\
             #EXT-X-VERSION:3\n\
             #EXT-X-MEDIA-SEQUENCE:0\n\
             #EXT-X-PLAYLIST-TYPE:VOD\n\
             #EXTINF:{duration},\n\
             {media_source_id}/Subtitles/{current_subtitle_stream_index}/Stream.{manifest_subtitles}?AddVttTimeMap=true&VttTimestampMap=900000\n\
             #EXT-X-ENDLIST\n"
        ));
        return playlist;
    }

    let segment_ticks = i64::from(subtitle_segment_length).saturating_mul(TICKS_PER_SECOND);
    playlist.push_str(&format!(
        "#EXT-X-TARGETDURATION:{subtitle_segment_length}\n\
         #EXT-X-VERSION:3\n\
         #EXT-X-MEDIA-SEQUENCE:0\n\
         #EXT-X-PLAYLIST-TYPE:VOD\n"
    ));
    let mut start_ticks = 0;
    let mut segment_index = 0_u64;
    while start_ticks < runtime_ticks {
        let duration_ticks = (runtime_ticks - start_ticks).min(segment_ticks);
        playlist.push_str(&format!(
            "#EXTINF:{},\n\
             hls1/subs/{segment_index}.{manifest_subtitles}?PlaySessionId={play_session_id}&VttTimestampMap=900000&CurrentSubtitleStreamIndex={current_subtitle_stream_index}\n",
            hls_subtitle_duration_text(duration_ticks),
        ));
        start_ticks = start_ticks.saturating_add(segment_ticks);
        segment_index += 1;
    }
    playlist.push_str("#EXT-X-ENDLIST\n");
    playlist
}

fn hls_subtitle_duration_text(ticks: i64) -> String {
    const TICKS_PER_SECOND: i64 = 10_000_000;
    let ticks = ticks.max(0);
    let whole_seconds = ticks / TICKS_PER_SECOND;
    let fractional_ticks = ticks % TICKS_PER_SECOND;
    if fractional_ticks == 0 {
        return whole_seconds.to_string();
    }
    let fractional = format!("{fractional_ticks:07}");
    format!("{whole_seconds}.{}", fractional.trim_end_matches('0'))
}

/// HLS subtitle manifests are bound to a concrete source. A library item's
/// cached duration can predate a probe, while the selected media source holds
/// the current duration used by Emby's HLS manifest generator.
fn hls_subtitle_runtime_ticks(
    row: &emby_db::models::MediaItemRow,
    media_source_id: &str,
) -> Option<i64> {
    let canonical_primary_id = format!("mediasource_{}", row.public_id);
    selected_media_source_runtime_ticks(&row.media_sources, &canonical_primary_id, media_source_id)
        .or(row.run_time_ticks)
}

fn selected_media_source_runtime_ticks(
    media_sources: &serde_json::Value,
    canonical_primary_id: &str,
    media_source_id: &str,
) -> Option<i64> {
    media_sources
        .as_array()
        .and_then(|sources| {
            sources
                .iter()
                .find(|source| {
                    source.get("Id").and_then(|value| value.as_str()) == Some(media_source_id)
                })
                .or_else(|| {
                    (media_source_id == canonical_primary_id)
                        .then(|| sources.first())
                        .flatten()
                })
        })
        .and_then(|source| source.get("RunTimeTicks").and_then(|value| value.as_i64()))
        .filter(|ticks| *ticks >= 0)
}

fn hls_subtitle_object_reference_response() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(header::CONTENT_TYPE, "text/plain")],
        OBJECT_REFERENCE_NOT_SET,
    )
        .into_response()
}

async fn video_index_bif(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let width = match crate::query::parse_emby_optional_i32_query_parameter(
        raw_query.as_deref(),
        "Width",
    ) {
        Ok(width) => width,
        Err(error) => return error.into_response(),
    };
    match crate::bif::accessible_bif_item(&state, auth.user_id, &id).await {
        Ok(Some(row)) => match crate::bif::cached_bif_asset(&state.inner, &row, width).await {
            Some(asset) => {
                let path = asset.bif_path.to_string_lossy().to_string();
                serve_file_with_range(&path, "application/octet-stream", headers).await
            }
            None => serve_bif_bytes(crate::bif::empty_bif_bytes(), headers),
        },
        Ok(None) => serve_bif_bytes(crate::bif::empty_bif_bytes(), headers),
        Err(error) => error.into_response(),
    }
}

async fn resolve_segment_item_id(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: &str,
    query: &StreamQuery,
) -> Result<Option<uuid::Uuid>, Response> {
    if let Some(source) = query
        .media_source_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        return resolve_streaming_item(state, auth, id, Some(source))
            .await
            .map(|(version_id, _)| Some(version_id));
    }
    // Without a source override the URL already identifies the physical version.
    resolve_media_resource_id_cached(state, id)
        .await
        .map_err(IntoResponse::into_response)
}

async fn hls_segment_ts(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, segment_id)): Path<(String, String)>,
    Query(q): Query<StreamQuery>,
) -> Response {
    let item_id = match resolve_segment_item_id(&state, &auth, &id, &q).await {
        Ok(Some(item_id)) => item_id,
        Ok(None) => return streaming_id_error(&id),
        Err(response) => return response,
    };
    serve_hls_segment(
        &state,
        &item_id.to_string(),
        &auth.user_id.to_string(),
        &segment_id,
        ".ts",
        "video/mp2t",
        false,
    )
    .await
}

async fn hls_segment_aac(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, segment_id)): Path<(String, String)>,
    Query(q): Query<StreamQuery>,
) -> Response {
    let item_id = match resolve_segment_item_id(&state, &auth, &id, &q).await {
        Ok(Some(item_id)) => item_id,
        Ok(None) => return streaming_id_error(&id),
        Err(response) => return response,
    };
    serve_hls_segment(
        &state,
        &item_id.to_string(),
        &auth.user_id.to_string(),
        &segment_id,
        ".aac",
        "audio/aac",
        false,
    )
    .await
}

async fn hls_segment_dynamic(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    OriginalUri(uri): OriginalUri,
    Path((id, playlist_id, segment_file)): Path<(String, String, String)>,
    Query(q): Query<StreamQuery>,
) -> Response {
    let item_id = match resolve_segment_item_id(&state, &auth, &id, &q).await {
        Ok(Some(item_id)) => item_id,
        Ok(None) => return missing_dynamic_hls_segment_response(),
        Err(response) => return response,
    };
    // A subtitle manifest alone never materializes a dynamic HLS subtitle
    // stream. Emby reports this distinct missing-resource shape for `subs`.
    if playlist_id.eq_ignore_ascii_case("subs") {
        return missing_hls_subtitle_segment_response();
    }
    let (segment_id, segment_container) = match split_hls_segment_file(&segment_file) {
        Some(parts) => parts,
        None => return crate::router::emby_file_not_found_response(uri.path()),
    };
    let ext = format!(".{}", segment_container.trim_start_matches('.'));
    let content_type = container_to_mime(segment_container);
    serve_hls_segment(
        &state,
        &item_id.to_string(),
        &auth.user_id.to_string(),
        segment_id,
        &ext,
        content_type,
        true,
    )
    .await
}

async fn hls_segment_dynamic_head(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    OriginalUri(uri): OriginalUri,
    Path((id, playlist_id, segment_file)): Path<(String, String, String)>,
    Query(q): Query<StreamQuery>,
) -> Response {
    let item_id = match resolve_segment_item_id(&state, &auth, &id, &q).await {
        Ok(Some(item_id)) => item_id,
        Ok(None) => return missing_dynamic_hls_segment_head_response(),
        Err(response) => return response,
    };
    if playlist_id.eq_ignore_ascii_case("subs") {
        return missing_hls_subtitle_segment_head_response();
    }
    let (segment_id, segment_container) = match split_hls_segment_file(&segment_file) {
        Some(parts) => parts,
        None => return crate::router::emby_file_not_found_head_response(uri.path()),
    };
    let ext = format!(".{}", segment_container.trim_start_matches('.'));
    let content_type = container_to_mime(segment_container);
    serve_hls_segment_head(
        &state,
        &item_id.to_string(),
        &auth.user_id.to_string(),
        segment_id,
        &ext,
        content_type,
        true,
    )
    .await
}

fn split_hls_segment_file(segment_file: &str) -> Option<(&str, &str)> {
    if segment_file.contains('/') {
        return None;
    }
    segment_file.rsplit_once('.')
}

async fn serve_hls_segment(
    state: &ApiState,
    item_id: &str,
    user_id: &str,
    segment_id: &str,
    ext: &str,
    content_type: &str,
    dynamic_hls: bool,
) -> Response {
    match find_hls_segment_path(state, item_id, user_id, segment_id, ext).await {
        Ok(Some(path)) => match tokio::fs::File::open(&path).await {
            Ok(file) => {
                let stream =
                    ReaderStream::with_capacity(file, crate::media_io::MEDIA_STREAM_BUFFER_BYTES);
                let body = Body::from_stream(stream);
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, content_type)
                    .body(body)
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                hls_segment_not_found_response(dynamic_hls)
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "Failed to open HLS segment");
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        },
        Ok(None) => hls_segment_not_found_response(dynamic_hls),
        Err(error) => error.into_response(),
    }
}

async fn serve_hls_segment_head(
    state: &ApiState,
    item_id: &str,
    user_id: &str,
    segment_id: &str,
    ext: &str,
    content_type: &str,
    dynamic_hls: bool,
) -> Response {
    match find_hls_segment_path(state, item_id, user_id, segment_id, ext).await {
        Ok(Some(path)) => {
            let len = match tokio::fs::metadata(&path).await {
                Ok(metadata) => metadata.len(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return hls_segment_head_not_found_response(dynamic_hls);
                }
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "Failed to inspect HLS segment");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            };
            let builder = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CONTENT_LENGTH, len.to_string());
            builder
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Ok(None) => hls_segment_head_not_found_response(dynamic_hls),
        Err(error) => error.into_response(),
    }
}

fn missing_dynamic_hls_segment_response() -> Response {
    (
        StatusCode::BAD_REQUEST,
        [(header::CONTENT_TYPE, "text/plain")],
        DYNAMIC_HLS_MISSING_SEGMENT_ERROR,
    )
        .into_response()
}

fn missing_dynamic_hls_segment_head_response() -> Response {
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

fn missing_hls_subtitle_segment_response() -> Response {
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "text/plain")],
        "Exception of type 'MediaBrowser.Common.Extensions.ResourceNotFoundException' was thrown.",
    )
        .into_response()
}

fn missing_hls_subtitle_segment_head_response() -> Response {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CONTENT_TYPE, "text/plain")
        .header(header::CONTENT_LENGTH, "230")
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn hls_segment_not_found_response(dynamic_hls: bool) -> Response {
    if dynamic_hls {
        missing_dynamic_hls_segment_response()
    } else {
        (StatusCode::NOT_FOUND, "Segment not found").into_response()
    }
}

fn hls_segment_head_not_found_response(dynamic_hls: bool) -> Response {
    if dynamic_hls {
        missing_dynamic_hls_segment_head_response()
    } else {
        (StatusCode::NOT_FOUND, "Segment not found").into_response()
    }
}

async fn find_hls_segment_path(
    state: &ApiState,
    item_id: &str,
    user_id: &str,
    segment_id: &str,
    ext: &str,
) -> AppResult<Option<std::path::PathBuf>> {
    let segment_name = format!("{segment_id}{ext}");
    state
        .transcode_manager
        .resolve_hls_segment(item_id, user_id, &segment_name)
        .await
}

async fn list_active_encodings(
    Extension(_auth): Extension<AuthenticatedUser>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    crate::router::emby_file_not_found_response(uri.path())
}

async fn list_active_encodings_head(
    Extension(_auth): Extension<AuthenticatedUser>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    crate::router::emby_file_not_found_head_response(uri.path())
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(crate) struct CancelEncodingsQuery {
    pub(crate) device_id: Option<String>,
    pub(crate) play_session_id: Option<String>,
}

pub(crate) async fn cancel_active_encodings(
    state: &ApiState,
    auth: &AuthenticatedUser,
    q: &CancelEncodingsQuery,
) -> AppResult<StatusCode> {
    if let Some(session_id) = q
        .play_session_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        if !auth.is_admin
            && state
                .transcode_manager
                .session_owned_by_other_device(session_id, &auth.device_id)
        {
            return Err(AppError::Forbidden(
                "Cannot cancel another device's transcode".into(),
            ));
        }
        if auth.is_admin {
            state.transcode_manager.cancel(session_id);
            state.transcode_manager.cleanup_hls(session_id).await;
        } else {
            state
                .transcode_manager
                .stop_for_device(session_id, &auth.device_id)
                .await;
        }
    } else if let Some(device_id) = q.device_id.as_deref().filter(|s| !s.trim().is_empty()) {
        if !auth.is_admin && device_id != auth.device_id {
            return Err(AppError::Forbidden(
                "Cannot cancel another device's transcodes".into(),
            ));
        }
        state.transcode_manager.stop_all_for_device(device_id).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn cancel_active_encodings_inline(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<CancelEncodingsQuery>,
) -> AppResult<StatusCode> {
    cancel_active_encodings(&state, &auth, &q).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rewrite_hls_playlist_urls_prefixes_bare_segments() {
        let playlist = "#EXTM3U\n#EXTINF:3.0,\nabc_00000.ts\nnested/abc_00001.ts?x=1\n";
        let rewritten = rewrite_hls_playlist_urls(playlist, "tok", None);

        assert!(rewritten.contains("hls1/main/abc_00000.ts?api_key=tok"));
        assert!(rewritten.contains("nested/abc_00001.ts?x=1&api_key=tok"));
    }

    #[test]
    fn segment_queries_preserve_the_selected_media_source() {
        for source in ["mediasource_42", "alternate + & version"] {
            let segment = rewrite_hls_playlist_urls("abc_00000.ts", "tok", Some(source));
            let (path, query) = segment.split_once('?').unwrap();
            assert_eq!(path, "hls1/main/abc_00000.ts");
            let parsed: StreamQuery = serde_urlencoded::from_str(query).unwrap();
            assert_eq!(parsed.media_source_id.as_deref(), Some(source));
        }
    }

    #[test]
    fn rewrite_hls_playlist_urls_leaves_comments_and_existing_keys() {
        let playlist = "#EXTM3U\n#EXT-X-ENDLIST\nabc_00000.ts?api_key=old\n";
        let rewritten = rewrite_hls_playlist_urls(playlist, "tok", None);

        assert!(rewritten.contains("#EXT-X-ENDLIST"));
        assert!(rewritten.contains("abc_00000.ts?api_key=old"));
        assert!(!rewritten.contains("api_key=old&api_key=tok"));
    }

    #[test]
    fn emby_bitrate_is_converted_from_bits_to_kilobits() {
        assert_eq!(bitrate_kbps(Some(500_000)), Some(500));
        assert_eq!(bitrate_kbps(Some(128_001)), Some(129));
        assert_eq!(bitrate_kbps(None), None);
    }

    #[test]
    fn stream_extensions_use_ffmpegs_actual_muxer_names() {
        assert_eq!(infer_stream_container("stream.ts", None), "mpegts");
        assert_eq!(infer_stream_container("stream.bin", Some("ts")), "mpegts");
        assert_eq!(ffmpeg_container_name(".TS"), "mpegts");
        assert_eq!(infer_stream_container("stream.mkv", None), "matroska");
    }

    #[test]
    fn configured_software_encoder_options_keep_all_transcode_fields() {
        let settings = parse_software_encoder_settings(
            r#"{
                "Preset":"slow",
                "ConstantRateFactor":20,
                "UseAbrMode":false,
                "ThreadCount":4,
                "ProfileLimit":"AvcProfileHigh",
                "X264Options":"aq-mode=3"
            }"#,
        );
        assert_eq!(settings.preset.as_deref(), Some("slow"));
        assert_eq!(settings.constant_rate_factor, Some(20));
        assert_eq!(settings.use_abr_mode, Some(false));
        assert_eq!(settings.thread_count, Some(4));
        assert_eq!(settings.profile_limit.as_deref(), Some("AvcProfileHigh"));
        assert_eq!(settings.x264_options.as_deref(), Some("aq-mode=3"));
    }

    #[test]
    fn selected_hardware_backend_must_support_the_requested_video_codec() {
        use emby_media::hardware::HardwareAcceleration;

        assert_eq!(
            HardwareAcceleration::VideoToolbox.encoder_for("h264"),
            Some("h264_videotoolbox")
        );
        assert_eq!(HardwareAcceleration::VideoToolbox.encoder_for("av1"), None);
    }

    #[test]
    fn hls_subtitle_manifest_matches_emby_for_positive_segment_lengths() {
        assert_eq!(
            hls_subtitle_playlist(
                "mediasource_42",
                3,
                6,
                Some(125_120_000),
                "vtt",
                "play-session",
            ),
            "#EXTM3U\n\
             #EXT-X-TARGETDURATION:6\n\
             #EXT-X-VERSION:3\n\
             #EXT-X-MEDIA-SEQUENCE:0\n\
             #EXT-X-PLAYLIST-TYPE:VOD\n\
             #EXTINF:6,\n\
             hls1/subs/0.vtt?PlaySessionId=play-session&VttTimestampMap=900000&CurrentSubtitleStreamIndex=3\n\
             #EXTINF:6,\n\
             hls1/subs/1.vtt?PlaySessionId=play-session&VttTimestampMap=900000&CurrentSubtitleStreamIndex=3\n\
             #EXTINF:0.512,\n\
             hls1/subs/2.vtt?PlaySessionId=play-session&VttTimestampMap=900000&CurrentSubtitleStreamIndex=3\n\
             #EXT-X-ENDLIST\n"
        );
    }

    #[test]
    fn hls_subtitle_manifest_uses_direct_relative_stream_for_non_positive_lengths() {
        assert_eq!(
            hls_subtitle_playlist(
                "mediasource_42",
                3,
                -1,
                Some(15_725_120_000),
                "vtt",
                "ignored",
            ),
            "#EXTM3U\n\
             #EXT-X-TARGETDURATION:1573\n\
             #EXT-X-VERSION:3\n\
             #EXT-X-MEDIA-SEQUENCE:0\n\
             #EXT-X-PLAYLIST-TYPE:VOD\n\
             #EXTINF:1573,\n\
             mediasource_42/Subtitles/3/Stream.vtt?AddVttTimeMap=true&VttTimestampMap=900000\n\
             #EXT-X-ENDLIST\n"
        );
        assert_eq!(hls_subtitle_duration_text(12_500_000), "1.25");
    }

    #[test]
    fn hls_subtitle_manifest_prefers_the_selected_media_source_duration() {
        let sources = json!([
            {"Id":"legacy-primary","RunTimeTicks":15_725_120_000i64},
            {"Id":"alternate-source","RunTimeTicks":42i64}
        ]);
        assert_eq!(
            selected_media_source_runtime_ticks(&sources, "mediasource_14", "mediasource_14",),
            Some(15_725_120_000)
        );
        assert_eq!(
            selected_media_source_runtime_ticks(&sources, "mediasource_14", "alternate-source"),
            Some(42)
        );
    }

    #[test]
    fn hls_direct_stream_codecs_match_emby_h264_and_hevc_samples() {
        assert_eq!(
            hls_h264_codec("High", Some(51)).as_deref(),
            Some("avc1.640033")
        );
        assert_eq!(
            hls_h264_codec("Main", Some(30)).as_deref(),
            Some("avc1.4d001e")
        );
        assert_eq!(hls_stream_level(&json!({"Level": 41.0})), Some(41));
        assert_eq!(hls_hevc_codec("Main").as_deref(), Some("hvc1.1.4.L126.B0"));
        assert_eq!(
            hls_hevc_codec("Main 10").as_deref(),
            Some("hvc1.2.4.L150.B0")
        );
    }

    #[test]
    fn hls_direct_stream_attributes_only_emit_complete_supported_codec_sets() {
        let hdr_aac = json!([
            {"Type":"Video","Codec":"hevc","Profile":"Main 10","ColorTransfer":"smpte2084"},
            {"Type":"Audio","Codec":"aac","Profile":"LC"}
        ]);
        assert_eq!(
            hls_direct_stream_attributes_for_streams(&hdr_aac),
            ",VIDEO-RANGE=PQ,CODECS=\"hvc1.2.4.L150.B0,mp4a.40.2\""
        );

        let unsupported_audio = json!([
            {"Type":"Video","Codec":"h264","Profile":"High","Level":41},
            {"Type":"Audio","Codec":"dts","Profile":"DTS-HD MA"}
        ]);
        assert_eq!(
            hls_direct_stream_attributes_for_streams(&unsupported_audio),
            ""
        );
    }

    #[tokio::test]
    async fn wait_for_playlist_fails_fast_when_ffmpeg_exits_early() {
        let missing = std::env::temp_dir().join(format!(
            "linlang-missing-playlist-{}.m3u8",
            uuid::Uuid::new_v4()
        ));
        let (exit_tx, exit_rx) = tokio::sync::watch::channel(false);
        let started = std::time::Instant::now();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            let _ = exit_tx.send(true);
        });

        let result = wait_for_playlist(&missing, exit_rx, std::time::Duration::from_secs(12)).await;
        assert!(result.is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[tokio::test]
    async fn wait_for_playlist_serves_completed_playlist_after_fast_exit() {
        let playlist = std::env::temp_dir().join(format!(
            "linlang-ready-playlist-{}.m3u8",
            uuid::Uuid::new_v4()
        ));
        let (exit_tx, exit_rx) = tokio::sync::watch::channel(false);
        let playlist_writer = playlist.clone();
        tokio::spawn(async move {
            tokio::fs::write(&playlist_writer, "#EXTM3U\n#EXT-X-ENDLIST\n")
                .await
                .unwrap();
            let _ = exit_tx.send(true);
        });

        let content = wait_for_playlist(&playlist, exit_rx, std::time::Duration::from_secs(5))
            .await
            .unwrap();
        assert!(content.contains("#EXTM3U"));
        let _ = tokio::fs::remove_file(&playlist).await;
    }

    #[test]
    fn ffmpeg_container_and_codec_normalization_handles_extensions_lists_and_casing() {
        assert_eq!(ffmpeg_container_name("mkv"), "matroska");
        assert_eq!(ffmpeg_container_name(".MKV"), "matroska");
        assert_eq!(ffmpeg_container_name("ts"), "mpegts");
        assert_eq!(ffmpeg_container_name("m2ts"), "mpegts");
        assert_eq!(ffmpeg_container_name("m4v"), "mp4");
        assert_eq!(
            normalize_requested_video_codec(Some("H264,HEVC"), "copy"),
            "h264"
        );
        assert_eq!(
            normalize_requested_video_codec(Some("avc,hevc"), "copy"),
            "h264"
        );
        assert_eq!(
            normalize_requested_audio_codec(Some("opus,aac"), "copy"),
            "libopus"
        );
        assert_eq!(
            normalize_requested_audio_codec(Some("Vorbis"), "copy"),
            "libvorbis"
        );
        assert_eq!(
            normalize_requested_audio_codec(Some("AAC,MP3"), "copy"),
            "aac"
        );
    }
}
