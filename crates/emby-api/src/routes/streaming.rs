//! DynamicHlsService + VideoService + AudioService route handlers.

use std::net::SocketAddr;

use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, Extension, OriginalUri, Path, Query, RawQuery, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use emby_app::direct_link::DirectLinkRequestType;
use emby_core::error::{AppError, AppResult};
use emby_media::{
    command::{HlsClock, TranscodeParams},
    strm::{MediaSource, StrmRelayHandler, redact_media_url},
};
use serde::Deserialize;
use serde_json::Value;
use tokio_util::io::ReaderStream;

use crate::media_io::container_to_mime;
use crate::middleware::auth::AuthenticatedUser;
use crate::resource_ids::{is_well_formed_media_id, parse_media_id};
use crate::routes::access::require_item_media_source_access;
use crate::routes::direct_link::{DirectLinkRequest, try_direct_link_redirect};
use crate::routes::encoding::configured_software_encoder_settings;
use crate::routes::range::{OUT_OF_RANGE_MESSAGE, RangeRequest, parse_range_request};
use crate::routes::subtitles::{self, SubtitleRequest};
use crate::state::ApiState;

fn query_token(auth: &AuthenticatedUser) -> String {
    urlencoding::encode(&auth.token).into_owned()
}

fn resolve_play_path(row: &emby_db::models::MediaItemRow) -> Option<String> {
    row.play_path().map(str::to_string)
}

/// Direct markers and playback reports must refer to the same local STRM target.
pub(crate) fn clouddrive_local_media_path(row: &emby_db::models::MediaItemRow) -> Option<String> {
    row.play_path().and_then(local_clouddrive_target)
}

fn local_clouddrive_target(path: &str) -> Option<String> {
    (!MediaSource::from_resolved_strm_target(path).is_remote()).then(|| path.to_owned())
}

fn bitrate_kbps(bits_per_second: Option<u32>) -> Option<u32> {
    bits_per_second.map(|value| value.div_ceil(1_000))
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
            get(stream_container).head(stream_container_head),
        )
        .route(
            "/Videos/{id}/{stream_file_name}",
            get(video_stream_file).head(video_stream_file_head),
        )
        .route(
            "/Videos/{id}/master.m3u8",
            get(hls_master).head(hls_master_head),
        )
        .route("/Videos/{id}/main.m3u8", get(hls_media_playlist))
        .route("/Videos/{id}/live.m3u8", get(hls_media_playlist))
        .route("/Videos/{id}/subtitles.m3u8", get(hls_subtitles_playlist))
        .route(
            "/Videos/{id}/live_subtitles.m3u8",
            get(hls_subtitles_playlist),
        )
        .route("/Videos/{id}/index.bif", get(video_index_bif))
        .route(
            "/Videos/{id}/{segment_id}/stream.ts",
            get(|s, a, p, q| fixed_hls_segment(s, a, p, q, ".ts", "video/mp2t")),
        )
        .route(
            "/Videos/{id}/{segment_id}/stream.aac",
            get(|s, a, p, q| fixed_hls_segment(s, a, p, q, ".aac", "audio/aac")),
        )
        .route(
            "/Videos/{id}/hls1/{playlist_id}/{*segment_file}",
            get(hls_segment_dynamic).head(hls_segment_dynamic),
        )
        .route(
            "/Videos/{id}/hls/{playlist_id}/{*segment_file}",
            get(hls_segment_dynamic).head(hls_segment_dynamic),
        )
        // Audio streams
        .route(
            "/Audio/{id}/stream",
            get(audio_stream).head(audio_stream_head),
        )
        .route(
            "/Audio/{id}/stream.{container}",
            get(stream_container).head(stream_container_head),
        )
        // Active encodings
        .route(
            "/Videos/ActiveEncodings",
            get(list_active_encodings)
                .head(list_active_encodings)
                .delete(cancel_active_encodings_handler),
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
    current_subtitle_stream_index: Option<i32>,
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
    #[serde(flatten)]
    timing: StreamTiming,
    container: Option<String>,
    #[serde(rename = "Static")]
    static_param: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct StreamTiming {
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    start_time_ticks: Option<i64>,
    #[serde(
        alias = "vttTimestampMap",
        alias = "vtttimestampmap",
        deserialize_with = "crate::query::empty_i64_as_none"
    )]
    vtt_timestamp_map: Option<i64>,
}

impl StreamTiming {
    fn start_time_secs(&self) -> Option<f64> {
        self.start_time_ticks
            .filter(|ticks| *ticks > 0)
            .map(|ticks| ticks as f64 / 10_000_000.0)
    }

    fn hls_clock(&self) -> HlsClock {
        HlsClock::new(self.start_time_secs(), self.vtt_timestamp_map)
    }
}

async fn video_stream(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
    method: Method,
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
        method,
        headers,
        connect_info,
        false,
    )
    .await
}

async fn video_stream_head(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
) -> Response {
    stream_item_head(&state, &auth, &id, &q, "video/mp4", false).await
}

async fn stream_container(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, container)): Path<(String, String)>,
    Query(q): Query<StreamQuery>,
    method: Method,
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
        method,
        headers,
        connect_info,
        true,
    )
    .await
}

async fn stream_container_head(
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

async fn video_stream_file(
    state: State<ApiState>,
    auth: Extension<AuthenticatedUser>,
    Path((id, stream_file_name)): Path<(String, String)>,
    Query(mut q): Query<StreamQuery>,
    method: Method,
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
        method,
        headers,
        connect_info,
    )
    .await
}

async fn video_stream_file_head(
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

async fn audio_stream(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
    method: Method,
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
        method,
        headers,
        connect_info,
        false,
    )
    .await
}

async fn audio_stream_head(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
) -> Response {
    stream_item_head(&state, &auth, &id, &q, "audio/mpeg", false).await
}

async fn feature_policy_denial(
    state: &ApiState,
    user_id: uuid::Uuid,
    policy_field: &str,
    feature_name: &str,
) -> Option<Response> {
    match crate::routes::access::policy_denied_user_name(state, user_id, policy_field).await {
        Ok(Some(user_name)) => Some(
            (
                StatusCode::FORBIDDEN,
                [(header::CONTENT_TYPE, "text/plain")],
                format!("User {user_name} does not have access to {feature_name} feature."),
            )
                .into_response(),
        ),
        Ok(None) => None,
        Err(error) => Some(error.into_response()),
    }
}

async fn media_playback_denial(state: &ApiState, user_id: uuid::Uuid) -> Option<Response> {
    feature_policy_denial(state, user_id, "EnableMediaPlayback", "MediaPlayback").await
}

async fn transcode_policy_denial(
    state: &ApiState,
    user_id: uuid::Uuid,
    video_codec: &str,
    audio_codec: &str,
) -> Option<Response> {
    if !video_codec.eq_ignore_ascii_case("copy")
        && let Some(response) = feature_policy_denial(
            state,
            user_id,
            "EnableVideoPlaybackTranscoding",
            "VideoPlaybackTranscoding",
        )
        .await
    {
        return Some(response);
    }
    if !audio_codec.eq_ignore_ascii_case("copy")
        && let Some(response) = feature_policy_denial(
            state,
            user_id,
            "EnableAudioPlaybackTranscoding",
            "AudioPlaybackTranscoding",
        )
        .await
    {
        return Some(response);
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn build_transcode_params_without_item(
    state: &ApiState,
    q: &StreamQuery,
    video_codec: String,
    audio_codec: String,
    container: String,
    hls_segment_duration: Option<u32>,
    play_session_id: Option<String>,
) -> TranscodeParams {
    let encoder_settings = configured_software_encoder_settings(state, &video_codec).await;
    let hw_accel = configured_hardware_acceleration(state, &video_codec).await;
    let (start_time_secs, hls_timestamp_map) = if hls_segment_duration.is_some() {
        let clock = q.timing.hls_clock();
        (clock.start_time_secs(), Some(clock.mpegts))
    } else {
        (q.timing.start_time_secs(), None)
    };
    let mut params = TranscodeParams {
        input: String::new(),
        video_codec: Some(video_codec),
        audio_codec: Some(audio_codec),
        max_width: q.max_width,
        max_height: q.max_height,
        video_bitrate: bitrate_kbps(q.video_bit_rate),
        audio_bitrate: bitrate_kbps(q.audio_bit_rate),
        audio_channels: q.audio_channels,
        audio_sample_rate: q.audio_sample_rate,
        container,
        start_time_secs,
        hls_timestamp_map,
        video_stream_index: q.video_stream_index,
        audio_stream_index: q.audio_stream_index,
        subtitle_stream_index: q.subtitle_stream_index,
        hls_segment_duration,
        play_session_id,
        source_video_codec: None,
        hw_accel,
        ..Default::default()
    };
    if let Some(settings) = encoder_settings {
        settings.apply_to(&mut params);
    }
    params
}

#[allow(clippy::too_many_arguments)]
async fn build_transcode_params(
    state: &ApiState,
    row: &emby_db::models::MediaItemRow,
    input: String,
    q: &StreamQuery,
    video_codec: String,
    audio_codec: String,
    container: String,
    hls_segment_duration: Option<u32>,
    play_session_id: Option<String>,
) -> TranscodeParams {
    let mut params = build_transcode_params_without_item(
        state,
        q,
        video_codec,
        audio_codec,
        container,
        hls_segment_duration,
        play_session_id,
    )
    .await;
    params.input = input;
    params.source_video_codec = row.video_codec.clone();
    params
}

async fn stream_item_head(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: &str,
    q: &StreamQuery,
    content_type: &str,
    explicit_container: bool,
) -> Response {
    let (_item_id, row) =
        match resolve_streaming_item(state, auth, id, q.media_source_id.as_deref()).await {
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

    if q.static_param == Some(false) {
        let video_codec = normalize_requested_video_codec(q.video_codec.as_deref(), "copy");
        let audio_codec = normalize_requested_audio_codec(q.audio_codec.as_deref(), "copy");
        if let Some(response) =
            transcode_policy_denial(state, auth.user_id, &video_codec, &audio_codec).await
        {
            return response;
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
    method: Method,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    explicit_container: bool,
) -> Response {
    if method == Method::HEAD {
        return stream_item_head(state, auth, id, &q, content_type, explicit_container).await;
    }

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
    if let Some(response) =
        transcode_policy_denial(state, auth.user_id, &video_codec, &audio_codec).await
    {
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

async fn start_transcode_stream_body(
    tm: &emby_media::transcode::TranscodeManager,
    params: TranscodeParams,
    session_id: String,
    device_id: String,
    item_id: String,
    allow_hw_fallback: bool,
) -> AppResult<Body> {
    use futures_util::StreamExt;

    if !allow_hw_fallback || params.hw_accel.is_none() {
        let stream = tm
            .start_stream(params, session_id, device_id, item_id)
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
                    .start_stream(sw_params, session_id, device_id, item_id)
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
                    .start_stream(sw_params, session_id, device_id, item_id)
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

const OBJECT_REFERENCE_NOT_SET: &str = "Object reference not set to an instance of an object.";
const DYNAMIC_HLS_MISSING_SEGMENT_ERROR: &str = "Value cannot be null. (Parameter 'key')";
const UNRECOGNIZED_GUID_FORMAT: &str = "Unrecognized Guid format.";
const NON_MEDIA_SOURCE_CAST: &str = "Unable to cast object of type 'MediaBrowser.Controller.Entities.AggregateFolder' to type 'MediaBrowser.Controller.Entities.IHasMediaSources'.";

#[allow(clippy::result_large_err)]
async fn resolve_streaming_item(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: &str,
    media_source_id: Option<&str>,
) -> Result<(i64, emby_db::models::MediaItemRow), Response> {
    let Some(item_id) = parse_media_id(id) else {
        return Err(streaming_id_error(id));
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
    plain_streaming_error(if is_well_formed_media_id(id) {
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
    query_container
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::path::Path::new(stream_file_name)
                .extension()
                .and_then(|v| v.to_str())
        })
        .unwrap_or("mp4")
        .trim_start_matches('.')
        .to_ascii_lowercase()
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

fn media_io_error_response(path: &str, op: &'static str, error: std::io::Error) -> Response {
    crate::media_io::file_io_error_response(
        path,
        "media",
        op,
        || (StatusCode::NOT_FOUND, "File not found").into_response(),
        error,
    )
}

struct RangePlan {
    file_size: u64,
    // An explicit range starting at zero still needs a 206 and a bounded read.
    start: Option<u64>,
    length: u64,
}

impl RangePlan {
    fn from_headers(headers: &HeaderMap, file_size: u64) -> Result<Self, impl IntoResponse> {
        let request = headers
            .get(header::RANGE)
            .and_then(|value| value.to_str().ok())
            .map(|value| parse_range_request(value, file_size))
            .unwrap_or(RangeRequest::Ignore);
        let (start, length) = match request {
            RangeRequest::Ignore => (None, file_size),
            RangeRequest::Valid { start, end } => (Some(start), end - start + 1),
            RangeRequest::OutOfRange => {
                return Err((
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [(header::CONTENT_TYPE, "text/plain")],
                    OUT_OF_RANGE_MESSAGE,
                ));
            }
        };
        Ok(Self {
            file_size,
            start,
            length,
        })
    }

    fn response(self, content_type: &str, body: Body) -> Response {
        let builder = Response::builder()
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, self.length.to_string());
        let builder = if let Some(start) = self.start {
            let end = start + self.length - 1;
            builder.status(StatusCode::PARTIAL_CONTENT).header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{}", self.file_size),
            )
        } else {
            builder.status(StatusCode::OK)
        };
        builder
            .header(header::ACCEPT_RANGES, "bytes")
            .body(body)
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    }
}

/// 支持 Range 请求的文件服务（断点续传）
pub(crate) async fn serve_file_with_range(
    path: &str,
    content_type: &str,
    headers: HeaderMap,
) -> Response {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    let file_size = match tokio::fs::metadata(path).await {
        Ok(metadata) => metadata.len(),
        Err(error) => return media_io_error_response(path, "metadata", error),
    };
    let plan = match RangePlan::from_headers(&headers, file_size) {
        Ok(plan) => plan,
        Err(error) => return error.into_response(),
    };
    let mut file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(error) => {
            let op = if plan.start.is_some() {
                "open_range"
            } else {
                "open"
            };
            return media_io_error_response(path, op, error);
        }
    };
    let capacity = crate::media_io::MEDIA_STREAM_BUFFER_BYTES;
    let body = if let Some(start) = plan.start {
        if let Err(error) = file.seek(std::io::SeekFrom::Start(start)).await {
            tracing::warn!(path, start, %error, "Media file seek failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        Body::from_stream(ReaderStream::with_capacity(
            file.take(plan.length),
            capacity,
        ))
    } else {
        Body::from_stream(ReaderStream::with_capacity(file, capacity))
    };
    plan.response(content_type, body)
}

fn serve_bif_bytes(bytes: Vec<u8>, headers: HeaderMap) -> Response {
    let plan = match RangePlan::from_headers(&headers, bytes.len() as u64) {
        Ok(plan) => plan,
        Err(error) => return error.into_response(),
    };
    let body = match plan.start {
        Some(start) => Body::from(bytes[start as usize..(start + plan.length) as usize].to_vec()),
        None => Body::from(bytes),
    };
    plan.response("application/octet-stream", body)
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
    let content = build_hls_master_playlist(&row, &auth, video_transcoding_enabled, &q);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
        .body(Body::from(content))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

struct HlsPlayback {
    session_id: String,
    device_id: String,
    video_codec: String,
    audio_codec: String,
}

fn hls_playback(q: &StreamQuery, auth: &AuthenticatedUser, item_id: i64) -> HlsPlayback {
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

fn hls_session_id(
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

fn normalized_media_source_id(q: &StreamQuery) -> Option<String> {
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

async fn hls_playlist_response(
    handle: emby_media::transcode::HlsSessionHandle,
    session_id: &str,
    item_id: &str,
    auth: &AuthenticatedUser,
    media_source_id: Option<&str>,
) -> Response {
    match wait_for_playlist(
        &handle.playlist_path,
        handle.exit_rx,
        std::time::Duration::from_secs(12),
    )
    .await
    {
        Ok(content) => hls_playlist_ok_response(&content, auth, media_source_id),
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

#[allow(clippy::too_many_arguments)]
async fn start_hls_playlist_with_optional_fallback(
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
    match tm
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
        Ok(handle) => {
            match wait_for_playlist(
                &handle.playlist_path,
                handle.exit_rx,
                std::time::Duration::from_secs(12),
            )
            .await
            {
                Ok(content) => hls_playlist_ok_response(&content, auth, media_source_id),
                Err(error) => {
                    if let Some(hw_params) = fallback_params
                        && handle
                            .exit_failed
                            .load(std::sync::atomic::Ordering::Acquire)
                    {
                        tracing::warn!(
                            session_id = %session_id,
                            item_id = %item_id,
                            hw_accel = ?hw_params.hw_accel,
                            %error,
                            "Hardware HLS transcode exited before playlist became ready; retrying once with software encoding"
                        );
                        return match tm
                            .start_hls_software_fallback(
                                hw_params,
                                session_id.clone(),
                                device_id,
                                item_id.clone(),
                                user_id,
                                request_meta,
                            )
                            .await
                        {
                            Ok(sw_handle) => {
                                hls_playlist_response(
                                    sw_handle,
                                    &session_id,
                                    &item_id,
                                    auth,
                                    media_source_id,
                                )
                                .await
                            }
                            Err(e) => e.into_response(),
                        };
                    }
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

enum FastHlsReuseOutcome {
    Served(Response),
    FallThrough { force_software_fallback: bool },
}

async fn try_reuse_fast_hls_playlist(
    state: &ApiState,
    auth: &AuthenticatedUser,
    q: &StreamQuery,
    parsed_id: i64,
    media_source_id: &Option<String>,
    user_id_str: &str,
) -> FastHlsReuseOutcome {
    let candidate = hls_playback(q, auth, parsed_id);
    if !state
        .transcode_manager
        .has_hls_session(&candidate.session_id)
    {
        return FastHlsReuseOutcome::FallThrough {
            force_software_fallback: false,
        };
    }
    if let Some(response) = media_playback_denial(state, auth.user_id).await {
        return FastHlsReuseOutcome::Served(response);
    }
    if let Some(response) = transcode_policy_denial(
        state,
        auth.user_id,
        &candidate.video_codec,
        &candidate.audio_codec,
    )
    .await
    {
        return FastHlsReuseOutcome::Served(response);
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
        return FastHlsReuseOutcome::FallThrough {
            force_software_fallback: false,
        };
    };
    match wait_for_playlist(
        &handle.playlist_path,
        handle.exit_rx,
        std::time::Duration::from_secs(12),
    )
    .await
    {
        Ok(content) => FastHlsReuseOutcome::Served(hls_playlist_ok_response(
            &content,
            auth,
            q.media_source_id.as_deref(),
        )),
        Err(error) => {
            let allow_hw_fallback = candidate_params.hw_accel.is_some()
                && state
                    .runtime_config
                    .read()
                    .await
                    .allow_hw_transcode_software_fallback;
            if allow_hw_fallback
                && handle
                    .exit_failed
                    .load(std::sync::atomic::Ordering::Acquire)
            {
                tracing::debug!(
                    session_id = %candidate.session_id,
                    item_id = %request_meta.requested_item_id,
                    %error,
                    "Hardware HLS session failed during fast-path reuse; switching directly to software fallback"
                );
                FastHlsReuseOutcome::FallThrough {
                    force_software_fallback: true,
                }
            } else {
                tracing::warn!(
                    session_id = %candidate.session_id,
                    item_id = %request_meta.requested_item_id,
                    playlist = %handle.playlist_path.display(),
                    %error,
                    "HLS playlist did not become ready"
                );
                FastHlsReuseOutcome::Served(
                    (StatusCode::SERVICE_UNAVAILABLE, "Playlist not ready yet").into_response(),
                )
            }
        }
    }
}

async fn hls_media_playlist(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
) -> Response {
    let media_source_id = normalized_media_source_id(&q);
    let user_id_str = auth.user_id.to_string();
    let mut force_software_fallback = false;

    // Fast path for repeated `main.m3u8` refreshes on an already-authorized HLS
    // session: reuse in memory with zero PG queries as long as permissions,
    // catalog epochs, and transcode/encoder parameters are unchanged.
    if let Some(parsed_id) = parse_media_id(&id) {
        match try_reuse_fast_hls_playlist(
            &state,
            &auth,
            &q,
            parsed_id,
            &media_source_id,
            &user_id_str,
        )
        .await
        {
            FastHlsReuseOutcome::Served(response) => return response,
            FastHlsReuseOutcome::FallThrough {
                force_software_fallback: fallback,
            } => {
                force_software_fallback = fallback;
            }
        }
    }

    let access_epoch = state.visible_library_ids_epoch();
    let catalog_epoch = state.media_read_cache_epoch();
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

    let HlsPlayback {
        session_id,
        device_id,
        video_codec,
        audio_codec,
    } = hls_playback(&q, &auth, item_id);
    if let Some(response) =
        transcode_policy_denial(&state, auth.user_id, &video_codec, &audio_codec).await
    {
        return response;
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

    let request_meta = emby_media::transcode::HlsRequestMetadata {
        requested_item_id: parse_media_id(&id).unwrap_or(item_id).to_string(),
        media_source_id,
        access_epoch,
        catalog_epoch,
    };

    if force_software_fallback {
        let item_id_str = item_id.to_string();
        return match state
            .transcode_manager
            .start_hls_software_fallback(
                params,
                session_id.clone(),
                device_id,
                item_id_str.clone(),
                user_id_str,
                request_meta,
            )
            .await
        {
            Ok(sw_handle) => {
                hls_playlist_response(
                    sw_handle,
                    &session_id,
                    &item_id_str,
                    &auth,
                    q.media_source_id.as_deref(),
                )
                .await
            }
            Err(e) => e.into_response(),
        };
    }

    let allow_hw_fallback = params.hw_accel.is_some()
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
        allow_hw_fallback,
    )
    .await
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
    auth: &AuthenticatedUser,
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
    let direct_stream_attributes = if !video_transcoding_enabled {
        hls_direct_stream_attributes(row)
    } else {
        Default::default()
    };

    let media_url = hls_media_playlist_url(q, auth, row.id);
    format!(
        "#EXTM3U\n\
         #EXT-X-VERSION:3\n\
         #EXT-X-INDEPENDENT-SEGMENTS\n\
         #EXT-X-STREAM-INF:BANDWIDTH={bandwidth},AVERAGE-BANDWIDTH={average_bandwidth}{direct_stream_attributes},RESOLUTION={width}x{height},FRAME-RATE={frame_rate:.3}\n\
         {media_url}\n"
    )
}

fn hls_media_playlist_url(q: &StreamQuery, auth: &AuthenticatedUser, item_id: i64) -> String {
    let playback = hls_playback(q, auth, item_id);
    let mut query_parts = vec![
        format!("api_key={}", query_token(auth)),
        "SegmentContainer=ts".to_string(),
        format!(
            "PlaySessionId={}",
            urlencoding::encode(&playback.session_id)
        ),
    ];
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
    if let Some(v) = q.timing.start_time_ticks {
        query_parts.push(format!("StartTimeTicks={v}"));
    }
    query_parts.push(format!("VttTimestampMap={}", q.timing.hls_clock().mpegts));

    format!("main.m3u8?{}", query_parts.join("&"))
}

/// Emby advertises source codec capabilities in the HLS master only when the
/// user's policy disallows video transcoding. Clients use this to decide if
/// direct HLS is possible before requesting the media playlist.
fn hls_direct_stream_attributes(row: &emby_db::models::MediaItemRow) -> String {
    hls_direct_stream_attributes_for_streams(&row.media_streams)
}

fn streams_of_type<'a>(media_streams: &'a Value, kind: &'a str) -> impl Iterator<Item = &'a Value> {
    media_streams
        .as_array()
        .into_iter()
        .flatten()
        .filter(move |stream| {
            stream
                .get("Type")
                .and_then(Value::as_str)
                .is_some_and(|value| value.eq_ignore_ascii_case(kind))
        })
}

fn hls_direct_stream_attributes_for_streams(media_streams: &Value) -> String {
    let video = streams_of_type(media_streams, "Video").next();
    let audio = streams_of_type(media_streams, "Audio").next();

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
    let stream_bitrate = streams_of_type(&row.media_streams, "Video")
        .find_map(|stream| stream.get("BitRate").and_then(Value::as_u64));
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
        _ => streams_of_type(&row.media_streams, "Video").find_map(|stream| {
            let width = i32::try_from(stream.get("Width")?.as_i64()?).ok()?;
            let height = i32::try_from(stream.get("Height")?.as_i64()?).ok()?;
            (width > 0 && height > 0).then_some((width, height))
        }),
    }
}

fn hls_frame_rate(row: &emby_db::models::MediaItemRow) -> Option<f32> {
    row.average_frame_rate.filter(|fps| *fps > 0.0).or_else(|| {
        streams_of_type(&row.media_streams, "Video").find_map(|stream| {
            stream
                .get("AverageFrameRate")
                .and_then(Value::as_f64)
                .filter(|fps| *fps > 0.0)
                .map(|fps| fps as f32)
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

async fn hls_subtitles_playlist(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(timing): Query<StreamTiming>,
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
        return plain_streaming_error(OBJECT_REFERENCE_NOT_SET);
    };
    let (_, row) =
        match resolve_streaming_item(&state, &auth, &id, Some(media_source_id.as_str())).await {
            Ok(item) => item,
            Err(response) => return response,
        };
    if !subtitles::media_source_id_matches(&row.media_sources, row.id, &media_source_id) {
        return plain_streaming_error(OBJECT_REFERENCE_NOT_SET);
    }
    let manifest_subtitles =
        crate::query::parse_emby_string_query_parameter(raw_query.as_deref(), "ManifestSubtitles")
            .unwrap_or_default();
    let play_session_id =
        crate::query::parse_emby_string_query_parameter(raw_query.as_deref(), "PlaySessionId")
            .unwrap_or_default();
    let playlist = hls_subtitle_playlist(SubtitlePlaylist {
        media_source_id: &media_source_id,
        current_subtitle_stream_index,
        subtitle_segment_length: segment_length,
        runtime_ticks: hls_subtitle_runtime_ticks(&row, &media_source_id),
        manifest_subtitles: &manifest_subtitles,
        play_session_id: &play_session_id,
        encoded_token: &query_token(&auth),
        clock: timing.hls_clock(),
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
        .body(Body::from(playlist))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[derive(Default)]
struct SubtitlePlaylist<'a> {
    media_source_id: &'a str,
    current_subtitle_stream_index: i32,
    subtitle_segment_length: i32,
    runtime_ticks: Option<i64>,
    manifest_subtitles: &'a str,
    play_session_id: &'a str,
    encoded_token: &'a str,
    clock: HlsClock,
}

fn hls_subtitle_playlist(request: SubtitlePlaylist<'_>) -> String {
    const TICKS_PER_SECOND: i64 = 10_000_000;
    let SubtitlePlaylist {
        media_source_id,
        current_subtitle_stream_index,
        subtitle_segment_length,
        runtime_ticks,
        manifest_subtitles,
        play_session_id,
        encoded_token,
        clock,
    } = request;
    let start_ticks = (clock.local_ms as i64).saturating_mul(10_000);
    let runtime_ticks = runtime_ticks
        .unwrap_or_default()
        .saturating_sub(start_ticks)
        .max(0);
    let mut timing_query = format!("VttTimestampMap={}", clock.mpegts);
    if start_ticks > 0 {
        timing_query.push_str(&format!("&StartTimeTicks={start_ticks}"));
    }
    let mut playlist = String::from("#EXTM3U\n");

    if subtitle_segment_length <= 0 {
        let manifest_subtitles = if manifest_subtitles.is_empty() {
            "vtt"
        } else {
            manifest_subtitles
        };
        let duration = runtime_ticks.saturating_add(TICKS_PER_SECOND - 1) / TICKS_PER_SECOND;
        let mut direct_query = format!("AddVttTimeMap=true&{timing_query}");
        if !encoded_token.is_empty() {
            direct_query.push_str("&api_key=");
            direct_query.push_str(encoded_token);
        }
        playlist.push_str(&format!(
            "#EXT-X-TARGETDURATION:{duration}\n\
             #EXT-X-VERSION:3\n\
             #EXT-X-MEDIA-SEQUENCE:0\n\
             #EXT-X-PLAYLIST-TYPE:VOD\n\
             #EXTINF:{duration},\n\
             {media_source_id}/Subtitles/{current_subtitle_stream_index}/Stream.{manifest_subtitles}?{direct_query}\n\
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
    // Each segment URL must be independently usable, including on a
    // different connection from the original manifest request.
    let mut segment_query = format!(
        "PlaySessionId={}&{timing_query}&CurrentSubtitleStreamIndex={current_subtitle_stream_index}&SubtitleSegmentLength={subtitle_segment_length}&MediaSourceId={}",
        urlencoding::encode(play_session_id),
        urlencoding::encode(media_source_id),
    );
    if !encoded_token.is_empty() {
        segment_query.push_str("&api_key=");
        segment_query.push_str(encoded_token);
    }
    let mut remaining_ticks = runtime_ticks;
    let mut segment_index = 0_u64;
    while remaining_ticks > 0 {
        let duration_ticks = remaining_ticks.min(segment_ticks);
        playlist.push_str(&format!(
            "#EXTINF:{},\n\
             hls1/subs/{segment_index}.vtt?{segment_query}\n",
            hls_subtitle_duration_text(duration_ticks),
        ));
        remaining_ticks -= duration_ticks;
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
    let canonical_primary_id = format!("mediasource_{}", row.id);
    selected_media_source_runtime_ticks(&row.media_sources, &canonical_primary_id, media_source_id)
        .or(row.run_time_ticks)
}

fn selected_media_source_runtime_ticks(
    media_sources: &serde_json::Value,
    canonical_primary_id: &str,
    media_source_id: &str,
) -> Option<i64> {
    subtitles::selected_media_source(media_sources, canonical_primary_id, media_source_id)
        .and_then(|source| source.get("RunTimeTicks").and_then(|value| value.as_i64()))
        .filter(|ticks| *ticks >= 0)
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
    let asset = crate::bif::accessible_bif_asset(&state, auth.user_id, &id, width).await;
    match asset {
        Ok(Some(asset)) => {
            let path = asset.bif_path.to_string_lossy().to_string();
            serve_file_with_range(&path, "application/octet-stream", headers).await
        }
        Ok(None) => serve_bif_bytes(crate::bif::empty_bif_bytes(), headers),
        Err(error) => error.into_response(),
    }
}

#[allow(clippy::result_large_err)]
async fn resolve_segment_item_id(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: &str,
    query: &StreamQuery,
) -> Result<Option<i64>, Response> {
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
    Ok(parse_media_id(id))
}

async fn fixed_hls_segment(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, segment_id)): Path<(String, String)>,
    Query(q): Query<StreamQuery>,
    extension: &str,
    content_type: &str,
) -> Response {
    let user_id = auth.user_id.to_string();
    if let Some(parsed_id) = parse_media_id(&id) {
        let segment_name = format!("{segment_id}{extension}");
        let media_source_id = normalized_media_source_id(&q);
        match state
            .transcode_manager
            .resolve_hls_segment_for_request(
                &parsed_id.to_string(),
                media_source_id.as_deref(),
                &user_id,
                state.visible_library_ids_epoch(),
                &segment_name,
            )
            .await
        {
            Ok(Some(path)) => {
                return serve_hls_segment_file(&path, content_type, false, true).await;
            }
            Ok(None) => {}
            Err(error) => return error.into_response(),
        }
    }
    let item_id = match resolve_segment_item_id(&state, &auth, &id, &q).await {
        Ok(Some(item_id)) => item_id,
        Ok(None) => return streaming_id_error(&id),
        Err(response) => return response,
    };
    serve_hls_segment(
        &state,
        &item_id.to_string(),
        &user_id,
        &segment_id,
        extension,
        content_type,
        false,
        true,
    )
    .await
}

fn subtitle_segment_window(
    segment_file: &str,
    length: i32,
    runtime_ticks: Option<i64>,
    clock: HlsClock,
) -> Option<subtitles::HlsSubtitleWindow> {
    let (index, extension) = split_hls_segment_file(segment_file)?;
    if !extension.eq_ignore_ascii_case("vtt") {
        return None;
    }
    subtitles::HlsSubtitleWindow::at_clock(index.parse().ok()?, length, runtime_ticks?, clock)
}

async fn serve_hls_subtitle_segment(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: &str,
    segment_file: &str,
    q: &StreamQuery,
    include_body: bool,
) -> Response {
    let Some(length) = q.subtitle_segment_length.filter(|length| *length > 0) else {
        return AppError::ValidationError("Expected a positive SubtitleSegmentLength".into())
            .into_response();
    };
    let source = q.media_source_id.as_deref();
    let (_, row) = match resolve_streaming_item(state, auth, id, source).await {
        Ok(item) => item,
        Err(response) => return response,
    };
    let primary = format!("mediasource_{}", row.id);
    let source = source.unwrap_or(&primary);
    let runtime = hls_subtitle_runtime_ticks(&row, source);
    let Some(window) = subtitle_segment_window(segment_file, length, runtime, q.timing.hls_clock())
    else {
        return missing_hls_subtitle_segment_response(include_body);
    };
    let index = q
        .current_subtitle_stream_index
        .or(q.subtitle_stream_index)
        .unwrap_or_default();
    let response = subtitles::serve_resolved_subtitle(
        state,
        &row,
        source,
        index,
        SubtitleRequest::Hls(window),
        include_body,
    )
    .await;
    if response.status() == StatusCode::NOT_FOUND {
        return missing_hls_subtitle_segment_response(include_body);
    }
    response
}

async fn hls_segment_dynamic(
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
    let (segment_id, segment_container) = match split_hls_segment_file(&segment_file) {
        Some(parts) => parts,
        None => {
            return match resolve_segment_item_id(&state, &auth, &id, &q).await {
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
    let ext = format!(".{}", segment_container.trim_start_matches('.'));
    let content_type = container_to_mime(segment_container);
    let user_id = auth.user_id.to_string();

    // Fast path: verify opaque 32-hex storage_id + user + requested item/source
    // + permission epoch purely in memory (0 PG queries per 3-second segment).
    if let Some(parsed_id) = parse_media_id(&id) {
        let segment_name = format!("{segment_id}{ext}");
        let media_source_id = normalized_media_source_id(&q);
        match state
            .transcode_manager
            .resolve_hls_segment_for_request(
                &parsed_id.to_string(),
                media_source_id.as_deref(),
                &user_id,
                state.visible_library_ids_epoch(),
                &segment_name,
            )
            .await
        {
            Ok(Some(path)) => {
                return serve_hls_segment_file(&path, content_type, true, include_body).await;
            }
            Ok(None) => {}
            Err(error) => return error.into_response(),
        }
    }

    let item_id = match resolve_segment_item_id(&state, &auth, &id, &q).await {
        Ok(Some(item_id)) => item_id,
        Ok(None) => return missing_dynamic_hls_segment_response(include_body),
        Err(response) => return response,
    };
    serve_hls_segment(
        &state,
        &item_id.to_string(),
        &user_id,
        segment_id,
        &ext,
        content_type,
        true,
        include_body,
    )
    .await
}

fn split_hls_segment_file(segment_file: &str) -> Option<(&str, &str)> {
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
    item_id: &str,
    user_id: &str,
    segment_id: &str,
    ext: &str,
    content_type: &str,
    dynamic_hls: bool,
    include_body: bool,
) -> Response {
    match find_hls_segment_path(state, item_id, user_id, segment_id, ext).await {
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

const MISSING_HLS_SUBTITLE_SEGMENT_ERROR: &str =
    "Exception of type 'MediaBrowser.Common.Extensions.ResourceNotFoundException' was thrown.";

fn missing_hls_subtitle_segment_response(include_body: bool) -> Response {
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

#[cfg(test)]
mod tests {
    use super::*;
    use emby_media::command::ffmpeg_container_name;
    use serde_json::json;

    #[test]
    fn clouddrive_excludes_remote_targets_and_preserves_local_paths() {
        for remote in [
            "ftp://example.com/a.mkv",
            "mms://example.com/a.mkv",
            "s3://bucket/a.mkv",
            "http://example.com/a.mkv",
            "https://example.com/a.mkv",
            "rtmp://example.com/a.mkv",
            "rtsp://example.com/a.mkv",
        ] {
            assert_eq!(local_clouddrive_target(remote), None, "{remote}");
        }
        for local in [
            "/CloudNAS/movie.mkv",
            r"C:\media\movie.mkv",
            r"\\nas\share\movie.mkv",
        ] {
            assert_eq!(local_clouddrive_target(local).as_deref(), Some(local));
        }
    }

    #[tokio::test]
    async fn file_and_bif_byte_ranges_match() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("index.bif");
        let bytes = b"abcdef";
        tokio::fs::write(&path, bytes).await?;
        let mime = "application/octet-stream";
        for (range, status, content_range, expected) in [
            (None, 200, None, "abcdef"),
            (Some("bytes=3-1"), 200, None, "abcdef"),
            (Some("bytes=0-5"), 206, Some("bytes 0-5/6"), "abcdef"),
            (Some("bytes=2-3"), 206, Some("bytes 2-3/6"), "cd"),
            (Some("bytes=4-"), 206, Some("bytes 4-5/6"), "ef"),
            (Some("bytes=6-"), 416, None, OUT_OF_RANGE_MESSAGE),
        ] {
            let mut headers = HeaderMap::new();
            if let Some(range) = range {
                headers.insert(header::RANGE, range.parse()?);
            }
            let file = serve_file_with_range(&path.to_string_lossy(), mime, headers.clone()).await;
            let bif = serve_bif_bytes(bytes.to_vec(), headers);
            assert_eq!(file.headers(), bif.headers());
            for response in [file, bif] {
                assert_eq!(response.status().as_u16(), status);
                let headers = response.headers();
                assert_eq!(
                    headers
                        .get(header::CONTENT_RANGE)
                        .and_then(|v| v.to_str().ok()),
                    content_range
                );
                if status == 416 {
                    assert_eq!(headers[header::CONTENT_TYPE], "text/plain");
                } else {
                    assert_eq!(headers[header::CONTENT_TYPE], mime);
                    assert_eq!(headers[header::ACCEPT_RANGES], "bytes");
                    assert_eq!(
                        headers[header::CONTENT_LENGTH].to_str()?.parse::<usize>()?,
                        expected.len()
                    );
                }
                let body = axum::body::to_bytes(response.into_body(), 1024).await?;
                assert_eq!(&body[..], expected.as_bytes());
            }
        }
        Ok(())
    }

    fn hls_auth() -> AuthenticatedUser {
        AuthenticatedUser {
            user_id: uuid::Uuid::nil(),
            user_name: None,
            is_admin: false,
            is_api_key: false,
            device_id: "phone".into(),
            client_name: None,
            token: "token".into(),
            session_id: "client".into(),
        }
    }

    #[test]
    fn master_refreshes_and_direct_media_requests_share_the_same_session() {
        let auth = hls_auth();
        let master: StreamQuery = serde_urlencoded::from_str(
            "VideoCodec=AVC&AudioCodec=opus&MediaSourceId=version%202&DeviceId=%20phone%20\
             &VideoBitRate=999999&StartTimeTicks=300000000&VttTimestampMap=112500",
        )
        .unwrap();
        let direct: StreamQuery = serde_urlencoded::from_str(
            "MediaSourceId=version%202&AudioCodec=libopus&VideoBitRate=1000000\
             &StartTimeTicks=300000000&VttTimestampMap=112500",
        )
        .unwrap();
        let expected = hls_playback(&direct, &auth, 42).session_id;
        assert!(expected.starts_with("implicit-"));
        for _ in 0..2 {
            let url = hls_media_playlist_url(&master, &auth, 42);
            let query = url.strip_prefix("main.m3u8?").unwrap();
            let mut media: StreamQuery = serde_urlencoded::from_str(query).unwrap();
            assert_eq!(media.play_session_id.take().unwrap(), expected);
            assert_eq!(
                media.timing.hls_clock(),
                HlsClock::new(Some(30.0), Some(112_500))
            );
            assert_eq!(hls_playback(&media, &auth, 42).session_id, expected);
            media.timing.vtt_timestamp_map = None;
            assert_ne!(hls_playback(&media, &auth, 42).session_id, expected);
        }
    }

    #[test]
    fn direct_hls_refreshes_share_only_the_same_normalized_playback() {
        let auth = hls_auth();
        let key = |item, device, query: &str| {
            let q: StreamQuery = serde_urlencoded::from_str(query).unwrap();
            hls_session_id(
                &q,
                &auth,
                item,
                device,
                &normalize_requested_video_codec(q.video_codec.as_deref(), "h264"),
                &normalize_requested_audio_codec(q.audio_codec.as_deref(), "aac"),
            )
        };
        let first = key(1, "phone", "MediaSourceId=a&VideoCodec=AVC");
        assert!(first.starts_with("implicit-"));
        assert_eq!(first, key(1, "phone", "VideoCodec=h264&MediaSourceId=a"));
        assert_eq!(first, key(1, "phone", "MediaSourceId=a&PlaySessionId="));
        assert_ne!(first, key(2, "phone", "MediaSourceId=a"));
        assert_ne!(first, key(1, "tv", "MediaSourceId=a"));
        assert_ne!(first, key(1, "phone", "MediaSourceId=b"));
        assert_ne!(
            first,
            key(1, "phone", "MediaSourceId=a&VideoBitRate=900000")
        );
        assert_ne!(first, key(1, "phone", "MediaSourceId=a&AudioStreamIndex=2"));
        assert_eq!(key(1, "phone", "PlaySessionId=explicit"), "explicit");
    }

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
    fn stream_extensions_select_http_mime_independently_of_muxer() {
        for (file, mime, muxer) in [
            ("stream.ts", "video/mp2t", "mpegts"),
            ("stream.mkv", "video/x-matroska", "matroska"),
            ("stream.AAC", "audio/aac", "adts"),
            ("stream.M4A", "audio/mp4", "mp4"),
        ] {
            let container = infer_stream_container(file, None);
            assert_eq!(container_to_mime(&container), mime);
            assert_eq!(ffmpeg_container_name(&container), muxer);
        }
        assert_eq!(infer_stream_container("stream.bin", Some("ts")), "ts");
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

    #[tokio::test]
    async fn hls_subtitle_urls_serve_the_advertised_vtt_windows() {
        let runtime = Some(125_120_000);
        let manifest = hls_subtitle_playlist(SubtitlePlaylist {
            media_source_id: "source & 1",
            current_subtitle_stream_index: 3,
            subtitle_segment_length: 4,
            runtime_ticks: runtime,
            play_session_id: "session + 1",
            encoded_token: "token",
            ..Default::default()
        });
        let urls: Vec<_> = manifest
            .lines()
            .filter(|line| !line.starts_with('#'))
            .collect();
        assert_eq!(urls.len(), 4);
        let file = std::env::temp_dir().join(format!("linlang-{}.srt", uuid::Uuid::new_v4()));
        tokio::fs::write(
            &file,
            "1\n00:00:01,000 --> 00:00:04,000\nFirst\n\n\
             2\n00:00:03,500 --> 00:00:05,000\nAcross\n\n\
             3\n00:00:04,000 --> 00:00:08,000\nSecond\n\n\
             4\n00:00:12,001 --> 00:00:12,512\nLast\n\n\
             5\n00:00:12,512 --> 00:00:13,000\nOutside\n",
        )
        .await
        .unwrap();
        let expected = [
            vec!["First", "Across"],
            vec!["Across", "Second"],
            vec![],
            vec!["Last"],
        ];
        for (url, cues) in urls.into_iter().zip(expected) {
            let (file_name, query) = url
                .strip_prefix("hls1/subs/")
                .unwrap()
                .split_once('?')
                .unwrap();
            let parsed: StreamQuery = serde_urlencoded::from_str(query).unwrap();
            assert_eq!(parsed.current_subtitle_stream_index, Some(3));
            assert_eq!(parsed.media_source_id.as_deref(), Some("source & 1"));
            assert_eq!(parsed.play_session_id.as_deref(), Some("session + 1"));
            assert!(query.contains("api_key=token"));
            let window = subtitle_segment_window(
                file_name,
                parsed.subtitle_segment_length.unwrap(),
                runtime,
                parsed.timing.hls_clock(),
            )
            .unwrap();
            let response = subtitles::serve_subtitle_file(
                file.to_str().unwrap(),
                SubtitleRequest::Hls(window),
                true,
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "text/vtt; charset=utf-8"
            );
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let text = std::str::from_utf8(&bytes).unwrap();
            assert!(text.starts_with("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:0,LOCAL:00:00:00.000\n\n"));
            let actual: Vec<_> = text
                .split("\n\n")
                .filter(|block| block.contains("-->"))
                .filter_map(|block| block.lines().last())
                .collect();
            assert_eq!(actual, cues);
            if cues.contains(&"Across") {
                assert!(text.contains("00:00:03.500 --> 00:00:05.000"));
            }
        }
        for missing in ["4.vtt", "18446744073709551615.vtt"] {
            assert!(subtitle_segment_window(missing, 4, runtime, HlsClock::default()).is_none());
        }
        tokio::fs::remove_file(file).await.unwrap();
    }

    #[test]
    fn hls_subtitle_seek_advertises_the_remaining_windows_and_their_clock() {
        let timing: StreamTiming = serde_urlencoded::from_str("StartTimeTicks=300000000").unwrap();
        let manifest = hls_subtitle_playlist(SubtitlePlaylist {
            media_source_id: "source",
            subtitle_segment_length: 3,
            runtime_ticks: Some(345_000_000),
            clock: timing.hls_clock(),
            ..Default::default()
        });
        assert_eq!(manifest.matches("#EXTINF:").count(), 2);
        assert!(manifest.contains("#EXTINF:1.5,"));
        assert_eq!(
            manifest
                .matches("VttTimestampMap=2700000&StartTimeTicks=300000000")
                .count(),
            2
        );
    }

    #[test]
    fn hls_subtitle_manifest_includes_source_and_positive_segment_lengths() {
        assert_eq!(
            hls_subtitle_playlist(SubtitlePlaylist {
                media_source_id: "mediasource_42",
                current_subtitle_stream_index: 3,
                subtitle_segment_length: 6,
                runtime_ticks: Some(125_120_000),
                manifest_subtitles: "vtt",
                play_session_id: "play-session",
                ..Default::default()
            }),
            "#EXTM3U\n\
             #EXT-X-TARGETDURATION:6\n\
             #EXT-X-VERSION:3\n\
             #EXT-X-MEDIA-SEQUENCE:0\n\
             #EXT-X-PLAYLIST-TYPE:VOD\n\
             #EXTINF:6,\n\
             hls1/subs/0.vtt?PlaySessionId=play-session&VttTimestampMap=0&CurrentSubtitleStreamIndex=3&SubtitleSegmentLength=6&MediaSourceId=mediasource_42\n\
             #EXTINF:6,\n\
             hls1/subs/1.vtt?PlaySessionId=play-session&VttTimestampMap=0&CurrentSubtitleStreamIndex=3&SubtitleSegmentLength=6&MediaSourceId=mediasource_42\n\
             #EXTINF:0.512,\n\
             hls1/subs/2.vtt?PlaySessionId=play-session&VttTimestampMap=0&CurrentSubtitleStreamIndex=3&SubtitleSegmentLength=6&MediaSourceId=mediasource_42\n\
             #EXT-X-ENDLIST\n"
        );
    }

    #[test]
    fn hls_subtitle_manifest_uses_direct_relative_stream_for_non_positive_lengths() {
        assert_eq!(
            hls_subtitle_playlist(SubtitlePlaylist {
                media_source_id: "mediasource_42",
                current_subtitle_stream_index: 3,
                subtitle_segment_length: -1,
                runtime_ticks: Some(15_725_120_000),
                manifest_subtitles: "vtt",
                clock: HlsClock::new(None, Some(112_500)),
                ..Default::default()
            }),
            "#EXTM3U\n\
             #EXT-X-TARGETDURATION:1573\n\
             #EXT-X-VERSION:3\n\
             #EXT-X-MEDIA-SEQUENCE:0\n\
             #EXT-X-PLAYLIST-TYPE:VOD\n\
             #EXTINF:1573,\n\
             mediasource_42/Subtitles/3/Stream.vtt?AddVttTimeMap=true&VttTimestampMap=112500\n\
             #EXT-X-ENDLIST\n"
        );
        assert_eq!(hls_subtitle_duration_text(12_500_000), "1.25");

        let with_token = hls_subtitle_playlist(SubtitlePlaylist {
            media_source_id: "mediasource_42",
            current_subtitle_stream_index: 3,
            subtitle_segment_length: 0,
            runtime_ticks: Some(15_725_120_000),
            manifest_subtitles: "vtt",
            encoded_token: "tok123",
            clock: HlsClock::new(None, Some(112_500)),
            ..Default::default()
        });
        assert!(with_token.contains(
            "mediasource_42/Subtitles/3/Stream.vtt?AddVttTimeMap=true&VttTimestampMap=112500&api_key=tok123"
        ));

        let head_missing = missing_hls_subtitle_segment_response(false);
        assert_eq!(head_missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            head_missing.headers()[header::CONTENT_LENGTH],
            MISSING_HLS_SUBTITLE_SEGMENT_ERROR.len().to_string()
        );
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
            {"Type":"aUdIo","Codec":"dts","Profile":"DTS-HD MA"},
            {"Type":"Audio","Codec":"aac","Profile":"LC"}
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

    #[tokio::test]
    async fn hls_playlist_refresh_and_segment_fetch_with_media_source_id_avoid_db_queries() {
        use axum::body::to_bytes;
        use tower::ServiceExt;

        let root =
            std::env::temp_dir().join(format!("linlang-hls-zero-db-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let config = emby_core::config::AppConfig {
            database_url: "postgres://localhost/unused".into(),
            database_max_connections: 1,
            redis_url: None,
            redis_key_prefix: "test".into(),
            server_host: "127.0.0.1".into(),
            server_port: 0,
            ffmpeg_path: "/bin/true".into(),
            ffprobe_path: "/bin/true".into(),
            transcode_dir: root.clone(),
            cache_dir: root.clone(),
            config_dir: root.clone(),
            data_dir: root.clone(),
            server_id: "hls-zero-db".into(),
            web_dir: None,
        };
        let pool = emby_db::PgPool::connect_lazy(&config.database_url).unwrap();
        pool.close().await;
        let tm = std::sync::Arc::new(emby_media::transcode::TranscodeManager::new(
            &config.ffmpeg_path,
            &config.transcode_dir,
        ));
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let (app_state, _, _) = emby_core::state::AppState::new(pool, config, tx, None);
        let state = ApiState::new(app_state, std::sync::Arc::clone(&tm));

        let user_id = uuid::Uuid::new_v4();
        let auth = AuthenticatedUser {
            user_id,
            user_name: Some("alice".into()),
            is_admin: false,
            is_api_key: false,
            device_id: "phone".into(),
            client_name: Some("Emby".into()),
            token: "tok".into(),
            session_id: "sess".into(),
        };
        // Pre-populate cached user policy & software encoder settings (steady-state after first request).
        state
            .cache_user_policy(
                user_id,
                json!({
                    "EnableMediaPlayback": true,
                    "EnableVideoPlaybackTranscoding": true,
                    "EnableAudioPlaybackTranscoding": true,
                }),
            )
            .await;
        let default_h264 = configured_software_encoder_settings(&state, "h264")
            .await
            .unwrap();
        state.software_encoder_settings.insert(
            "V-E-libx264",
            (state.global_cache_epoch(), default_h264.clone()),
        );

        let mut params = TranscodeParams {
            input: "/media/movie.mkv".into(),
            video_codec: Some("h264".into()),
            audio_codec: Some("aac".into()),
            container: "hls".into(),
            hls_segment_duration: Some(3),
            play_session_id: Some("ps-hot".into()),
            hls_timestamp_map: Some(0),
            ..Default::default()
        };
        default_h264.apply_to(&mut params);

        let request_meta = emby_media::transcode::HlsRequestMetadata {
            requested_item_id: "42".into(),
            media_source_id: Some("mediasource_99".into()),
            access_epoch: state.visible_library_ids_epoch(),
            catalog_epoch: state.media_read_cache_epoch(),
        };
        let mut handle = tm
            .start_hls(
                params,
                "ps-hot".into(),
                "phone".into(),
                "99".into(),
                user_id.to_string(),
                request_meta,
            )
            .await
            .unwrap();
        let _ = handle.exit_rx.wait_for(|done| *done).await;

        let output_dir = handle.playlist_path.parent().unwrap().to_path_buf();
        let storage_id = output_dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let seg_name = format!("{storage_id}_00000.ts");
        tokio::fs::write(
            &handle.playlist_path,
            format!("#EXTM3U\n#EXTINF:3.0,\n{seg_name}\n#EXT-X-ENDLIST\n"),
        )
        .await
        .unwrap();
        tokio::fs::write(output_dir.join(&seg_name), b"ts-bytes")
            .await
            .unwrap();

        let routes = router().with_state(state.clone()).layer(Extension(auth));

        // 1) Repeated `main.m3u8` refresh reuses the session with 0 DB queries.
        let req = axum::http::Request::get(
            "/Videos/42/main.m3u8?PlaySessionId=ps-hot&MediaSourceId=mediasource_99&VideoCodec=h264&AudioCodec=aac",
        )
        .body(Body::empty())
        .unwrap();
        let resp = routes.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body =
            String::from_utf8(to_bytes(resp.into_body(), 4096).await.unwrap().to_vec()).unwrap();
        assert!(body.contains(&format!("hls1/main/{seg_name}")));

        // 2) `.ts` segment fetch with `MediaSourceId` resolves in memory with 0 DB queries.
        let seg_req = axum::http::Request::get(format!(
            "/Videos/42/hls1/main/{seg_name}?MediaSourceId=mediasource_99"
        ))
        .body(Body::empty())
        .unwrap();
        let seg_resp = routes.oneshot(seg_req).await.unwrap();
        assert_eq!(seg_resp.status(), StatusCode::OK);
        assert_eq!(seg_resp.headers()[header::CONTENT_LENGTH], "8");
        let seg_bytes = to_bytes(seg_resp.into_body(), 4096).await.unwrap();
        assert_eq!(&seg_bytes[..], b"ts-bytes");

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn opt_in_hw_transcode_software_fallback_recovers_direct_stream_and_hls() {
        use axum::body::to_bytes;
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("linlang-hw-fb-api-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let fake_ffmpeg = root.join("fake-ffmpeg.sh");
        let script = r#"#!/bin/sh
for arg in "$@"; do
  case "$arg" in
    *vaapi*|*qsv*|*cuda*|*nvenc*)
      echo "simulated hardware encoder failure" >&2
      exit 1
      ;;
  esac
done
# Last argument is either pipe:1 (direct stream) or <dir>/<storage>.m3u8 (HLS).
for last in "$@"; do :; done
case "$last" in
  *.m3u8)
    printf '#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-ENDLIST\n' > "$last"
    exit 0
    ;;
  *)
    printf 'software-stream-ok'
    exit 0
    ;;
esac
"#;
        tokio::fs::write(&fake_ffmpeg, script).await.unwrap();
        let mut perms = tokio::fs::metadata(&fake_ffmpeg)
            .await
            .unwrap()
            .permissions();
        perms.set_mode(0o755);
        tokio::fs::set_permissions(&fake_ffmpeg, perms)
            .await
            .unwrap();

        let tm = emby_media::transcode::TranscodeManager::new(&fake_ffmpeg, &root);
        let auth = hls_auth();

        // 1. Direct stream: disabled -> no fallback (empty body); enabled -> falls back once to software.
        let direct_hw = TranscodeParams {
            input: "/media/movie.mkv".into(),
            video_codec: Some("h264".into()),
            audio_codec: Some("aac".into()),
            container: "mp4".into(),
            hw_accel: Some(emby_media::hardware::HardwareAcceleration::Vaapi),
            ..Default::default()
        };
        let body_disabled = start_transcode_stream_body(
            &tm,
            direct_hw.clone(),
            "direct-off".into(),
            "dev".into(),
            "1".into(),
            false,
        )
        .await
        .unwrap();
        assert!(
            to_bytes(body_disabled, 4096).await.unwrap().is_empty(),
            "disabled fallback must not retry software transcode"
        );
        let body_enabled = start_transcode_stream_body(
            &tm,
            direct_hw,
            "direct-on".into(),
            "dev".into(),
            "1".into(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            &to_bytes(body_enabled, 4096).await.unwrap()[..],
            b"software-stream-ok"
        );

        // 2. HLS: disabled -> 503; enabled -> retries once with software and returns 200 #EXTM3U.
        let hls_hw = TranscodeParams {
            input: "/media/movie.mkv".into(),
            video_codec: Some("h264".into()),
            audio_codec: Some("aac".into()),
            container: "hls".into(),
            hls_segment_duration: Some(3),
            hw_accel: Some(emby_media::hardware::HardwareAcceleration::Vaapi),
            ..Default::default()
        };
        let meta = emby_media::transcode::HlsRequestMetadata {
            requested_item_id: "1".into(),
            media_source_id: None,
            access_epoch: 0,
            catalog_epoch: 0,
        };
        let resp_disabled = start_hls_playlist_with_optional_fallback(
            &tm,
            hls_hw.clone(),
            "hls-off".into(),
            "dev".into(),
            "1".into(),
            auth.user_id.to_string(),
            meta.clone(),
            &auth,
            None,
            false,
        )
        .await;
        assert_eq!(resp_disabled.status(), StatusCode::SERVICE_UNAVAILABLE);

        let resp_enabled = start_hls_playlist_with_optional_fallback(
            &tm,
            hls_hw,
            "hls-on".into(),
            "dev".into(),
            "1".into(),
            auth.user_id.to_string(),
            meta,
            &auth,
            None,
            true,
        )
        .await;
        assert_eq!(resp_enabled.status(), StatusCode::OK);
        let playlist = String::from_utf8(
            to_bytes(resp_enabled.into_body(), 4096)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(playlist.contains("#EXTM3U"));

        let _ = tokio::fs::remove_dir_all(&root).await;
    }
}
