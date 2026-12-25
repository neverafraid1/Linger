//! SubtitleService route handlers.

use axum::{
    Json, Router,
    body::Body,
    extract::{Extension, Path, Query, State},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use emby_core::{
    concurrency::lock_unpoisoned,
    error::{AppError, AppResult},
    state::non_empty_config_value,
};
use emby_media::{
    command::{HlsClock, REMOTE_IO_TIMEOUT_MICROS, supports_rw_timeout},
    process::force_direct_media_network,
    strm::redact_media_urls_in_text,
    subtitle::{
        HlsSubtitleSegment, SubtitleCue, SubtitleFormat, convert_file, embedded_delivery_extension,
        subtitle_mime,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex as StdMutex},
    time::SystemTime,
};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use crate::media_io::TempFileGuard;
use crate::middleware::auth::AuthenticatedUser;
use crate::opensubtitles::{OpenSubtitlesClient, OpenSubtitlesConfig, OpenSubtitlesSearch};
use crate::resource_ids::parse_media_id;
use crate::routes::access::{require_admin, require_item_media_source_access};
use crate::state::ApiState;

pub fn router() -> Router<ApiState> {
    // build.rs scans literal .route(...) paths to canonicalize case before Axum
    // dispatch. Keep both full templates visible and bind their methods once.
    macro_rules! subtitle_aliases {
        ($($methods:expr => .route($videos:literal).route($items:literal)),+ $(,)?) => {{
            let mut router = Router::new();
            for prefix in ["/Videos", "/Items"] {
                $(
                    let path = if prefix == "/Videos" { $videos } else { $items };
                    router = router.route(path, $methods);
                )+
            }
            router
        }};
    }

    let router = subtitle_aliases! {
        get(get_subtitle_stream).head(get_subtitle_stream) =>
            .route("/Videos/{id}/{media_source_id}/Subtitles/{index}/Stream.{format}")
            .route("/Items/{id}/{media_source_id}/Subtitles/{index}/Stream.{format}"),
        get(get_subtitle_stream_with_offset).head(get_subtitle_stream_with_offset) =>
            .route("/Videos/{id}/{media_source_id}/Subtitles/{index}/{start_ticks}/Stream.{format}")
            .route("/Items/{id}/{media_source_id}/Subtitles/{index}/{start_ticks}/Stream.{format}"),
        post(upload_subtitle) =>
            .route("/Videos/{id}/Subtitles")
            .route("/Items/{id}/Subtitles"),
        delete(delete_subtitle) =>
            .route("/Videos/{id}/MediaSources/{media_source_id}/Subtitles/{index}")
            .route("/Items/{id}/MediaSources/{media_source_id}/Subtitles/{index}"),
        delete(delete_subtitle_by_index) =>
            .route("/Videos/{id}/Subtitles/{index}")
            .route("/Items/{id}/Subtitles/{index}"),
        post(delete_subtitle_by_index) =>
            .route("/Videos/{id}/Subtitles/{index}/Delete")
            .route("/Items/{id}/Subtitles/{index}/Delete"),
    };
    router
        .route(
            "/Videos/{id}/{media_source_id}/Attachments/{index}/Stream",
            get(get_attachment_stream),
        )
        .route(
            "/Items/{id}/RemoteSearch/Subtitles/{subtitle_id}",
            get(search_remote_subtitles).post(download_remote_subtitle),
        )
        .route(
            "/Providers/Subtitles/Subtitles/{subtitle_id}",
            get(download_provider_subtitle),
        )
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct SubtitleStreamQuery {
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    start_position_ticks: Option<i64>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    start_time_ticks: Option<i64>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    end_position_ticks: Option<i64>,
    copy_timestamps: Option<bool>,
    add_vtt_time_map: Option<bool>,
    #[serde(
        alias = "vttTimestampMap",
        alias = "vtttimestampmap",
        deserialize_with = "crate::query::empty_i64_as_none"
    )]
    vtt_timestamp_map: Option<i64>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct SubtitleWindow {
    start_ticks: Option<i64>,
    end_ticks: Option<i64>,
    copy_timestamps: bool,
    vtt_time_map_mpegts: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct HlsSubtitleWindow {
    start_ms: u64,
    end_ms: u64,
    clock: HlsClock,
}

impl HlsSubtitleWindow {
    pub(super) fn at_clock(
        index: u64,
        length_seconds: i32,
        runtime_ticks: i64,
        clock: HlsClock,
    ) -> Option<Self> {
        let _validated = HlsSubtitleSegment::at_clock(index, length_seconds, runtime_ticks, clock)?;
        let duration_ms = u64::try_from(length_seconds).ok()? * 1_000;
        let start_ms = clock
            .local_ms
            .checked_add(index.checked_mul(duration_ms)?)?;
        let runtime_ms = u64::try_from(runtime_ticks).ok()?.div_ceil(10_000);
        if duration_ms == 0 || start_ms >= runtime_ms {
            return None;
        }
        Some(Self {
            start_ms,
            end_ms: (start_ms + duration_ms).min(runtime_ms),
            clock,
        })
    }
}

pub(super) enum SubtitleRequest {
    Direct {
        format: String,
        window: SubtitleWindow,
    },
    Hls(HlsSubtitleWindow),
}

impl SubtitleRequest {
    fn format(&self) -> &str {
        match self {
            Self::Direct { format, .. } => format,
            Self::Hls(_) => "vtt",
        }
    }

    fn render_direct(
        format: String,
        window: SubtitleWindow,
        path: &str,
        data: Vec<u8>,
    ) -> AppResult<(Vec<u8>, &'static str)> {
        let data = convert_file(data, path, &format)?;
        let data = apply_subtitle_window(data, &format, window);
        let data = apply_vtt_timestamp_map(data, &format, window.vtt_time_map_mpegts);
        Ok((data, subtitle_mime(&format)))
    }
}

impl SubtitleStreamQuery {
    fn window(&self, path_start_ticks: Option<i64>) -> SubtitleWindow {
        let start_ticks = self
            .start_position_ticks
            .or(self.start_time_ticks)
            .or(path_start_ticks);
        let vtt_time_map_mpegts = self.add_vtt_time_map.unwrap_or(false).then(|| {
            let start_secs = start_ticks
                .filter(|&ticks| ticks > 0)
                .map(|ticks| ticks as f64 / 10_000_000.0);
            HlsClock::new(start_secs, self.vtt_timestamp_map)
                .mpegts
                .max(0) as u64
        });
        SubtitleWindow {
            start_ticks,
            end_ticks: self.end_position_ticks,
            copy_timestamps: self.copy_timestamps.unwrap_or(false),
            vtt_time_map_mpegts,
        }
    }
}

async fn get_subtitle_stream(
    method: Method,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, media_source_id, index, format)): Path<(String, String, i32, String)>,
    Query(q): Query<SubtitleStreamQuery>,
) -> Response {
    serve_subtitle(
        &state,
        auth.user_id,
        &id,
        &media_source_id,
        index,
        &format,
        q.window(None),
        method != Method::HEAD,
    )
    .await
}

async fn get_subtitle_stream_with_offset(
    method: Method,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, media_source_id, index, start_ticks, format)): Path<(
        String,
        String,
        i32,
        i64,
        String,
    )>,
    Query(q): Query<SubtitleStreamQuery>,
) -> Response {
    serve_subtitle(
        &state,
        auth.user_id,
        &id,
        &media_source_id,
        index,
        &format,
        q.window(Some(start_ticks)),
        method != Method::HEAD,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn serve_subtitle(
    state: &ApiState,
    user_id: Uuid,
    id: &str,
    media_source_id: &str,
    index: i32,
    format: &str,
    window: SubtitleWindow,
    include_body: bool,
) -> Response {
    let Some(item_id) = parse_media_id(id) else {
        return (StatusCode::BAD_REQUEST, "Invalid item ID").into_response();
    };

    // Look up subtitle stream from media_streams JSONB
    let row = match require_item_media_source_access(state, user_id, item_id, Some(media_source_id))
        .await
    {
        Ok(row) => row,
        Err(e) => return e.into_response(),
    };
    if !media_source_id_matches(&row.media_sources, row.id, media_source_id) {
        return empty_subtitle_response(format);
    }

    let request = SubtitleRequest::Direct {
        format: format.to_owned(),
        window,
    };
    serve_resolved_subtitle(state, &row, media_source_id, index, request, include_body).await
}

pub(super) async fn serve_resolved_subtitle(
    state: &ApiState,
    row: &emby_db::models::MediaItemRow,
    media_source_id: &str,
    index: i32,
    request: SubtitleRequest,
    include_body: bool,
) -> Response {
    let path =
        match resolve_subtitle_path(state, row, media_source_id, index, request.format()).await {
            Ok(path) => path,
            Err(error) => return error.into_response(),
        };
    serve_subtitle_file(&path, request, include_body).await
}

pub(super) async fn serve_subtitle_file(
    path: &str,
    request: SubtitleRequest,
    include_body: bool,
) -> Response {
    let (data, mime) = match read_subtitle_payload(path, request).await {
        Ok(payload) => payload,
        Err(AppError::IoError(error)) => {
            return subtitle_io_error_response(path, "Subtitle file not found", error);
        }
        Err(error) => return error.into_response(),
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, data.len())
        .body(if include_body {
            Body::from(data)
        } else {
            Body::empty()
        })
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub(super) fn selected_media_source<'a>(
    media_sources: &'a Value,
    canonical_primary_id: &str,
    requested_id: &str,
) -> Option<&'a Value> {
    let sources = media_sources.as_array()?;
    sources
        .iter()
        .find(|source| source.get("Id").and_then(Value::as_str) == Some(requested_id))
        .or_else(|| {
            (requested_id == canonical_primary_id)
                .then(|| sources.first())
                .flatten()
        })
}

pub(crate) fn media_source_id_matches(
    media_sources: &Value,
    item_id: i64,
    requested_id: &str,
) -> bool {
    if requested_id == format!("mediasource_{item_id}") {
        return true;
    }
    media_sources
        .as_array()
        .into_iter()
        .flatten()
        .any(|source| source.get("Id").and_then(Value::as_str) == Some(requested_id))
}

fn empty_subtitle_response(format: &str) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, subtitle_mime(format))
        .header(header::CONTENT_LENGTH, "0")
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn get_attachment_stream(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, media_source_id, index)): Path<(String, String, i32)>,
) -> Response {
    let Some(item_id) = parse_media_id(&id) else {
        return (StatusCode::BAD_REQUEST, "Invalid item ID").into_response();
    };
    let row = match require_item_media_source_access(
        &state,
        auth.user_id,
        item_id,
        Some(&media_source_id),
    )
    .await
    {
        Ok(row) => row,
        Err(e) => return e.into_response(),
    };

    let filename = attachment_file_name(&row, index);
    if let Some(path) = find_media_stream_path(&row, index, "Attachment") {
        return serve_attachment_file(&path, &filename).await;
    }
    match extract_attachment_to_cache(&state, &row, index, &filename).await {
        Ok(path) => serve_attachment_file(&path.to_string_lossy(), &filename).await,
        Err(AppError::NotFound(_)) => {
            (StatusCode::NOT_FOUND, "Attachment stream not found").into_response()
        }
        Err(error) => {
            tracing::warn!(item_id = %id, index, %error, "Attachment stream extraction failed");
            error.into_response()
        }
    }
}

fn find_media_stream_path(
    row: &emby_db::models::MediaItemRow,
    index: i32,
    stream_type: &str,
) -> Option<String> {
    row.media_streams.as_array()?.iter().find_map(|stream| {
        let stream_index = stream.get("Index").and_then(|v| v.as_i64()).unwrap_or(-1);
        let current_type = stream.get("Type").and_then(|v| v.as_str()).unwrap_or("");
        if stream_index == index as i64 && current_type.eq_ignore_ascii_case(stream_type) {
            stream
                .get("Path")
                .and_then(|v| v.as_str())
                .filter(|v| !v.is_empty())
                .map(String::from)
        } else {
            None
        }
    })
}

async fn resolve_subtitle_path(
    state: &ApiState,
    row: &emby_db::models::MediaItemRow,
    media_source_id: &str,
    index: i32,
    requested_format: &str,
) -> AppResult<String> {
    let streams = selected_media_source(
        &row.media_sources,
        &format!("mediasource_{}", row.id),
        media_source_id,
    )
    .and_then(|source| source.get("MediaStreams"))
    .and_then(Value::as_array)
    .filter(|streams| !streams.is_empty())
    .or_else(|| row.media_streams.as_array());
    let stream = streams
        .into_iter()
        .flatten()
        .find(|stream| {
            stream.get("Index").and_then(Value::as_i64) == Some(i64::from(index))
                && stream
                    .get("Type")
                    .and_then(Value::as_str)
                    .is_some_and(|value| value.eq_ignore_ascii_case("Subtitle"))
        })
        .ok_or_else(|| AppError::NotFound("Subtitle stream not found".into()))?;
    if let Some(path) = stream
        .get("Path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Ok(path.to_owned());
    }
    if stream.get("IsExternal").and_then(Value::as_bool) == Some(true) {
        return Err(AppError::NotFound("Subtitle file not found".into()));
    }
    if !is_text_subtitle_stream(stream) {
        return Err(AppError::ValidationError(
            "Unsupported embedded subtitle codec".into(),
        ));
    }
    let path = extract_embedded_subtitle_to_cache(state, row, index, requested_format).await?;
    Ok(path.to_string_lossy().into_owned())
}

async fn extract_embedded_subtitle_to_cache(
    state: &ApiState,
    row: &emby_db::models::MediaItemRow,
    index: i32,
    requested_format: &str,
) -> AppResult<std::path::PathBuf> {
    if !state.runtime_config.read().await.enable_subtitle_extraction {
        return Err(AppError::NotFound(
            "On-the-fly embedded subtitle extraction is disabled".into(),
        ));
    }
    let (extension, encoder, muxer) = subtitle_output_format(requested_format)?;
    let input = resolve_play_path(row)
        .ok_or_else(|| AppError::NotFound(format!("Item {} has no file path", row.id)))?;
    if emby_media::strm::MediaSource::from_resolved_strm_target(input.clone()).is_remote() {
        return Err(AppError::NotFound(
            "Embedded subtitle extraction is not supported for remote media streams".into(),
        ));
    }
    let dir = state
        .config
        .cache_dir
        .join("subtitles")
        .join(row.id.to_string());
    tokio::fs::create_dir_all(&dir).await.map_err(|error| {
        AppError::IoError(std::io::Error::new(
            error.kind(),
            format!("Cannot create embedded subtitle cache: {error}"),
        ))
    })?;
    let output_path = dir.join(format!("embedded-{index}.{extension}"));
    let cache_lock =
        state.media_extraction_lock(format!("subtitle:{}:{}:{}", row.id, index, extension));
    let _cache_lock_guard = cache_lock.lock().await;
    match tokio::fs::metadata(&output_path).await {
        Ok(metadata) if metadata.len() > 0 => return Ok(output_path),
        Ok(_) => {
            let _ = tokio::fs::remove_file(&output_path).await;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(AppError::IoError(error)),
    }

    if !input.contains("://") && !tokio::fs::try_exists(&input).await? {
        return Err(AppError::NotFound("Subtitle source file not found".into()));
    }
    let _extraction_permit = state.acquire_media_extraction_permit().await?;
    let temp_path = dir.join(format!(".embedded-{index}-{}.tmp", Uuid::new_v4().simple()));
    let mut temp_guard = TempFileGuard::new(temp_path.clone());
    let map = format!("0:{index}");
    let mut command = tokio::process::Command::new(&state.config.ffmpeg_path);
    command.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y"]);
    if supports_rw_timeout(&input) {
        command.args(["-rw_timeout", REMOTE_IO_TIMEOUT_MICROS]);
    }
    force_direct_media_network(
        command
            .args(["-i", &input, "-map", &map, "-c:s", encoder, "-f", muxer])
            .arg(&temp_path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true),
    );
    let output = tokio::time::timeout(std::time::Duration::from_secs(60), command.output())
        .await
        .map_err(|_| AppError::GatewayTimeout("提取内嵌字幕超时（60 秒）".into()))?
        .map_err(|error| {
            AppError::InternalError(format!("ffmpeg subtitle extraction failed: {error}"))
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let redacted = redact_media_urls_in_text(stderr.trim());
        return Err(AppError::InternalError(format!(
            "ffmpeg subtitle extraction exited with {}: {}",
            output.status, redacted
        )));
    }
    // A successful extraction of a track with no cues is still a valid
    // WebVTT resource. Cache its header so later windows can reuse it.
    match (tokio::fs::metadata(&temp_path).await?.len(), extension) {
        (0, "vtt") => tokio::fs::write(&temp_path, b"WEBVTT\n\n").await?,
        (0, _) => {
            return Err(AppError::TranscodeError(
                "Embedded subtitle extraction produced no data".into(),
            ));
        }
        _ => {}
    }
    tokio::fs::rename(&temp_path, &output_path).await?;
    temp_guard.disarm();
    Ok(output_path)
}

fn is_text_subtitle_stream(stream: &Value) -> bool {
    stream
        .get("Codec")
        .and_then(Value::as_str)
        .and_then(embedded_delivery_extension)
        .is_some()
}

fn subtitle_output_format(format: &str) -> AppResult<(&'static str, &'static str, &'static str)> {
    SubtitleFormat::from_extension(format)
        .map(SubtitleFormat::ffmpeg_output)
        .ok_or_else(|| AppError::ValidationError(format!("Unsupported subtitle format: {format}")))
}

fn subtitle_io_error_response(
    path: &str,
    not_found_message: &'static str,
    error: std::io::Error,
) -> Response {
    crate::media_io::file_io_error_response(
        path,
        "subtitle",
        "read",
        || (StatusCode::NOT_FOUND, not_found_message).into_response(),
        error,
    )
}

async fn serve_attachment_file(path: &str, filename: &str) -> Response {
    match tokio::fs::File::open(path).await {
        Ok(file) => {
            let metadata = match file.metadata().await {
                Ok(metadata) => metadata,
                Err(error) => {
                    return subtitle_io_error_response(path, "Attachment file not found", error);
                }
            };
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, attachment_mime(path))
                .header(
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{filename}\""),
                )
                .header(header::CONTENT_LENGTH, metadata.len().to_string())
                .body(Body::from_stream(tokio_util::io::ReaderStream::new(file)))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(error) => subtitle_io_error_response(path, "Attachment file not found", error),
    }
}

async fn extract_attachment_to_cache(
    state: &ApiState,
    row: &emby_db::models::MediaItemRow,
    index: i32,
    filename: &str,
) -> AppResult<std::path::PathBuf> {
    if !state
        .runtime_config
        .read()
        .await
        .enable_on_the_fly_attachment_extraction
    {
        return Err(AppError::NotFound(
            "On-the-fly attachment extraction is disabled".into(),
        ));
    }
    let input = resolve_play_path(row)
        .ok_or_else(|| AppError::NotFound(format!("Item {} has no file path", row.id)))?;
    if emby_media::strm::MediaSource::from_resolved_strm_target(input.clone()).is_remote() {
        return Err(AppError::NotFound(
            "Attachment extraction is not supported for remote media streams".into(),
        ));
    }
    let dir = state
        .config
        .cache_dir
        .join("attachments")
        .join(row.id.to_string());
    tokio::fs::create_dir_all(&dir).await.map_err(|e| {
        AppError::IoError(std::io::Error::new(
            e.kind(),
            format!("Cannot create attachment cache directory: {e}"),
        ))
    })?;
    let output_path = dir.join(attachment_cache_name(index, filename));
    let cache_lock = state.media_extraction_lock(format!("attachment:{}:{index}", row.id));
    let _cache_lock_guard = cache_lock.lock().await;
    match tokio::fs::metadata(&output_path).await {
        Ok(metadata) if metadata.len() > 0 => return Ok(output_path),
        Ok(_) => {
            let _ = tokio::fs::remove_file(&output_path).await;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(AppError::IoError(error)),
    }

    let _extraction_permit = state.acquire_media_extraction_permit().await?;

    let extension = output_path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("bin");
    let temp_path = dir.join(format!(
        ".attachment-{index}-{}.{}",
        Uuid::new_v4().simple(),
        extension
    ));
    let mut temp_guard = TempFileGuard::new(temp_path.clone());
    // FFmpeg dumps attachments while opening the input. With no normal
    // output specified it can then exit nonzero despite a complete dump.
    for dump in [true, false] {
        let mut command = tokio::process::Command::new(&state.config.ffmpeg_path);
        command.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y"]);
        if supports_rw_timeout(&input) {
            command.args(["-rw_timeout", REMOTE_IO_TIMEOUT_MICROS]);
        }
        if dump {
            command
                .arg(format!("-dump_attachment:{index}"))
                .arg(&temp_path)
                .args(["-i", &input]);
        } else {
            command
                .args(["-i", &input, "-map", &format!("0:{index}"), "-c", "copy"])
                .arg(&temp_path);
        }
        force_direct_media_network(&mut command)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let status = tokio::time::timeout(std::time::Duration::from_secs(60), command.status())
            .await
            .map_err(|_| AppError::GatewayTimeout("提取内嵌附件超时（60 秒）".into()))??;
        if (dump || status.success()) && has_attachment_data(&temp_path).await? {
            tokio::fs::rename(&temp_path, &output_path).await?;
            temp_guard.disarm();
            return Ok(output_path);
        }
    }
    temp_guard.remove_now().await;
    Err(AppError::NotFound(
        "Attachment stream could not be extracted".into(),
    ))
}

async fn has_attachment_data(path: &std::path::Path) -> std::io::Result<bool> {
    match tokio::fs::metadata(path).await {
        Ok(metadata) => Ok(metadata.is_file() && metadata.len() > 0),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn resolve_play_path(row: &emby_db::models::MediaItemRow) -> Option<String> {
    row.play_path().map(str::to_string)
}

fn attachment_file_name(row: &emby_db::models::MediaItemRow, index: i32) -> String {
    let candidate = row.media_streams.as_array().and_then(|streams| {
        streams.iter().find_map(|stream| {
            let stream_index = stream.get("Index").and_then(|v| v.as_i64()).unwrap_or(-1);
            let stream_type = stream.get("Type").and_then(|v| v.as_str()).unwrap_or("");
            if stream_index == index as i64 && stream_type.eq_ignore_ascii_case("Attachment") {
                stream
                    .get("Path")
                    .and_then(|v| v.as_str())
                    .and_then(|path| std::path::Path::new(path).file_name()?.to_str())
                    .or_else(|| stream.get("Title").and_then(|v| v.as_str()))
                    .or_else(|| stream.get("DisplayTitle").and_then(|v| v.as_str()))
                    .map(String::from)
            } else {
                None
            }
        })
    });
    sanitize_attachment_filename(candidate.as_deref().unwrap_or("attachment.bin"))
}

fn attachment_cache_name(index: i32, filename: &str) -> String {
    format!("{index}_{filename}")
}

fn sanitize_attachment_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            ch if ch.is_control() => '_',
            ch => ch,
        })
        .collect();
    let trimmed = cleaned.trim_matches('.').trim();
    if trimmed.is_empty() {
        "attachment.bin".into()
    } else {
        trimmed.to_string()
    }
}

fn attachment_mime(path: &str) -> &'static str {
    match std::path::Path::new(path)
        .extension()
        .and_then(|v| v.to_str())
        .map(|v| v.to_lowercase())
        .as_deref()
    {
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("png") => "image/png",
        _ => "application/octet-stream",
    }
}

const MAX_SUBTITLE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_PARSED_SUBTITLE_CACHE_ENTRIES: usize = 32;
const MAX_PARSED_SUBTITLE_CACHE_BYTES: usize = 32 * 1024 * 1024;

type ParsedSubtitleKey = (PathBuf, Option<SystemTime>, u64);

#[derive(Clone)]
struct CachedParsedSubtitle {
    cues: Arc<Vec<SubtitleCue>>,
    prefix_max_end: Arc<Vec<u64>>,
    approx_bytes: usize,
    last_used: u64,
}

#[derive(Default)]
struct ParsedSubtitleLru {
    entries: HashMap<ParsedSubtitleKey, CachedParsedSubtitle>,
    total_bytes: usize,
    sequence: u64,
}

type IndexedSubtitleCues = (Arc<Vec<SubtitleCue>>, Arc<Vec<u64>>);

impl ParsedSubtitleLru {
    fn get(&mut self, key: &ParsedSubtitleKey) -> Option<IndexedSubtitleCues> {
        let entry = self.entries.get_mut(key)?;
        self.sequence += 1;
        entry.last_used = self.sequence;
        Some((Arc::clone(&entry.cues), Arc::clone(&entry.prefix_max_end)))
    }

    fn insert(
        &mut self,
        key: ParsedSubtitleKey,
        cues: Arc<Vec<SubtitleCue>>,
        prefix_max_end: Arc<Vec<u64>>,
    ) {
        let approx_bytes = cues
            .iter()
            .map(|c| std::mem::size_of::<SubtitleCue>() + c.text.len())
            .sum::<usize>()
            .saturating_add(prefix_max_end.len() * std::mem::size_of::<u64>())
            .max(64);
        if approx_bytes > MAX_PARSED_SUBTITLE_CACHE_BYTES {
            return;
        }
        if let Some(prev) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.approx_bytes);
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= MAX_PARSED_SUBTITLE_CACHE_ENTRIES
                || self.total_bytes.saturating_add(approx_bytes) > MAX_PARSED_SUBTITLE_CACHE_BYTES)
        {
            let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes);
            }
        }
        self.sequence += 1;
        self.total_bytes = self.total_bytes.saturating_add(approx_bytes);
        self.entries.insert(
            key,
            CachedParsedSubtitle {
                cues,
                prefix_max_end,
                approx_bytes,
                last_used: self.sequence,
            },
        );
    }
}

static PARSED_SUBTITLE_CACHE: LazyLock<StdMutex<ParsedSubtitleLru>> =
    LazyLock::new(StdMutex::default);

async fn read_bounded_subtitle_bytes(path: &str) -> AppResult<Vec<u8>> {
    use tokio::io::AsyncReadExt;

    let file = tokio::fs::File::open(path).await?;
    let mut data = Vec::new();
    file.take(MAX_SUBTITLE_BYTES + 1)
        .read_to_end(&mut data)
        .await?;
    if data.len() as u64 > MAX_SUBTITLE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "subtitle file exceeds the 32 MiB response limit",
        )
        .into());
    }
    Ok(data)
}

fn parse_and_index_cues_for_hls(path: &str, data: &[u8]) -> AppResult<IndexedSubtitleCues> {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .ok_or_else(|| AppError::ValidationError("Unsupported WebVTT conversion".into()))?;
    let from = SubtitleFormat::from_extension(ext)
        .ok_or_else(|| AppError::ValidationError("Unsupported WebVTT conversion".into()))?;
    let text = std::str::from_utf8(data)
        .map_err(|_| AppError::ValidationError("Subtitle conversion requires UTF-8".into()))?;
    let vtt = if from == SubtitleFormat::Vtt {
        std::borrow::Cow::Borrowed(text)
    } else {
        std::borrow::Cow::Owned(emby_media::subtitle::convert(
            text,
            from,
            SubtitleFormat::Vtt,
        )?)
    };
    let mut cues = parse_webvtt_cues(&vtt)?;
    cues.retain(|cue| cue.start_ms < cue.end_ms);
    cues.sort_by(|a, b| {
        a.start_ms
            .cmp(&b.start_ms)
            .then_with(|| a.index.cmp(&b.index))
    });
    let mut prefix_max_end = Vec::with_capacity(cues.len());
    let mut running_max = 0_u64;
    for cue in &cues {
        running_max = running_max.max(cue.end_ms);
        prefix_max_end.push(running_max);
    }
    Ok((Arc::new(cues), Arc::new(prefix_max_end)))
}

fn parse_webvtt_cues(content: &str) -> AppResult<Vec<SubtitleCue>> {
    let normalized = content
        .strip_prefix('\u{feff}')
        .unwrap_or(content)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut lines = normalized.lines().peekable();
    if lines
        .peek()
        .is_some_and(|line| line.trim_start().starts_with("WEBVTT"))
    {
        lines.next();
        while lines.peek().is_some_and(|line| !line.trim().is_empty()) {
            lines.next();
        }
    }
    let mut cues = Vec::new();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if ["NOTE", "STYLE", "REGION"].iter().any(|prefix| {
            trimmed == *prefix
                || trimmed
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with([' ', '\t']))
        }) {
            while lines.peek().is_some_and(|l| !l.trim().is_empty()) {
                lines.next();
            }
            continue;
        }
        let timing_line = if trimmed.contains("-->") {
            trimmed
        } else {
            match lines.next() {
                Some(candidate) if candidate.contains("-->") => candidate.trim(),
                _ => continue,
            }
        };
        let (start_ms, end_ms) = parse_webvtt_cue_timing_ms(timing_line)?;
        let text = lines
            .by_ref()
            .take_while(|l| !l.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        cues.push(SubtitleCue {
            index: cues.len() + 1,
            start_ms,
            end_ms,
            text,
        });
    }
    Ok(cues)
}

fn parse_webvtt_cue_timing_ms(line: &str) -> AppResult<(u64, u64)> {
    let invalid = || AppError::ValidationError(format!("Invalid WebVTT timestamp '{line}'"));
    let (start_raw, end_and_settings) = line.split_once("-->").ok_or_else(invalid)?;
    let end_raw = end_and_settings
        .split_ascii_whitespace()
        .next()
        .ok_or_else(invalid)?;
    Ok((
        parse_strict_vtt_ts_ms(start_raw.trim()).ok_or_else(invalid)?,
        parse_strict_vtt_ts_ms(end_raw).ok_or_else(invalid)?,
    ))
}

fn parse_strict_vtt_ts_ms(ts: &str) -> Option<u64> {
    let parts: Vec<&str> = ts.split(':').collect();
    let (hours, minutes, sec_and_frac) = match parts.as_slice() {
        [m, s] => (0_u64, m.parse::<u64>().ok()?, *s),
        [h, m, s] => (h.parse::<u64>().ok()?, m.parse::<u64>().ok()?, *s),
        _ => return None,
    };
    let (sec_str, frac_str) = sec_and_frac.split_once('.')?;
    let seconds = sec_str.parse::<u64>().ok()?;
    if minutes > 59
        || seconds > 59
        || frac_str.is_empty()
        || !frac_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let digits = &frac_str[..frac_str.len().min(3)];
    let raw_ms = digits.parse::<u64>().ok()?;
    let millis = match digits.len() {
        1 => raw_ms * 100,
        2 => raw_ms * 10,
        _ => raw_ms,
    };
    hours
        .checked_mul(3_600_000)?
        .checked_add(minutes * 60_000)?
        .checked_add(seconds * 1_000)?
        .checked_add(millis)
}

fn format_vtt_ms(ms: u64) -> String {
    let h = ms / 3_600_000;
    let m = (ms % 3_600_000) / 60_000;
    let s = (ms % 60_000) / 1_000;
    let millis = ms % 1_000;
    format!("{h:02}:{m:02}:{s:02}.{millis:03}")
}

fn render_hls_window_from_cached_cues(
    cues: &[SubtitleCue],
    prefix_max_end: &[u64],
    window: HlsSubtitleWindow,
) -> Vec<u8> {
    let upper = cues.partition_point(|cue| cue.start_ms < window.end_ms);
    let lower = prefix_max_end[..upper].partition_point(|&max_end| max_end <= window.start_ms);
    let mut matched: Vec<&SubtitleCue> = cues[lower..upper]
        .iter()
        .filter(|cue| cue.end_ms > window.start_ms)
        .collect();
    if matched.len() > 1
        && !matched
            .windows(2)
            .all(|pair| pair[0].index <= pair[1].index)
    {
        matched.sort_by_key(|cue| cue.index);
    }

    let mut out = format!(
        "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:{},LOCAL:{}\n\n",
        window.clock.mpegts,
        format_vtt_ms(window.clock.local_ms)
    );
    for (idx, cue) in matched.into_iter().enumerate() {
        out.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            idx + 1,
            format_vtt_ms(cue.start_ms),
            format_vtt_ms(cue.end_ms),
            cue.text
        ));
    }
    out.into_bytes()
}

async fn read_subtitle_payload(
    path: &str,
    request: SubtitleRequest,
) -> AppResult<(Vec<u8>, &'static str)> {
    match request {
        SubtitleRequest::Direct { format, window } => {
            let data = read_bounded_subtitle_bytes(path).await?;
            let path = path.to_owned();
            tokio::task::spawn_blocking(move || {
                SubtitleRequest::render_direct(format, window, &path, data)
            })
            .await
            .map_err(|error| AppError::InternalError(format!("Subtitle task failed: {error}")))?
        }
        SubtitleRequest::Hls(window) => {
            let meta = tokio::fs::metadata(path).await?;
            if meta.len() > MAX_SUBTITLE_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "subtitle file exceeds the 32 MiB response limit",
                )
                .into());
            }
            let cache_key: ParsedSubtitleKey =
                (PathBuf::from(path), meta.modified().ok(), meta.len());
            let cached = lock_unpoisoned(&PARSED_SUBTITLE_CACHE).get(&cache_key);
            let (cues, prefix_max_end) = match cached {
                Some(hit) => hit,
                None => {
                    let data = read_bounded_subtitle_bytes(path).await?;
                    let path_owned = path.to_owned();
                    let parsed = tokio::task::spawn_blocking(move || {
                        parse_and_index_cues_for_hls(&path_owned, &data)
                    })
                    .await
                    .map_err(|error| {
                        AppError::InternalError(format!("Subtitle task failed: {error}"))
                    })??;
                    lock_unpoisoned(&PARSED_SUBTITLE_CACHE).insert(
                        cache_key,
                        Arc::clone(&parsed.0),
                        Arc::clone(&parsed.1),
                    );
                    parsed
                }
            };
            Ok((
                render_hls_window_from_cached_cues(&cues, &prefix_max_end, window),
                "text/vtt; charset=utf-8",
            ))
        }
    }
}

fn apply_vtt_timestamp_map(
    data: Vec<u8>,
    requested_format: &str,
    vtt_time_map_mpegts: Option<u64>,
) -> Vec<u8> {
    let Some(mpegts) = vtt_time_map_mpegts else {
        return data;
    };
    if !matches!(
        requested_format.to_ascii_lowercase().as_str(),
        "vtt" | "webvtt"
    ) {
        return data;
    }
    let text = match String::from_utf8(data) {
        Ok(text) => text,
        Err(error) => return error.into_bytes(),
    };
    let normalized = text
        .strip_prefix('\u{feff}')
        .unwrap_or(&text)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let map_line = format!("X-TIMESTAMP-MAP=MPEGTS:{mpegts},LOCAL:00:00:00.000");
    let (header_block, body_opt) = match normalized.split_once("\n\n") {
        Some((header, body)) => (header, Some(body)),
        None => (normalized.trim_end_matches('\n'), None),
    };
    let mut header_lines = header_block.lines();
    let first_line = header_lines
        .next()
        .filter(|line| line.trim_start().starts_with("WEBVTT"))
        .unwrap_or("WEBVTT");
    let mut out = String::with_capacity(normalized.len() + map_line.len() + 4);
    out.push_str(first_line);
    out.push('\n');
    out.push_str(&map_line);
    for extra in header_lines {
        if !extra.trim_start().starts_with("X-TIMESTAMP-MAP=") {
            out.push('\n');
            out.push_str(extra);
        }
    }
    out.push_str("\n\n");
    if let Some(body) = body_opt {
        out.push_str(body);
    }
    out.into_bytes()
}

#[derive(Debug, Clone, Copy)]
struct SubtitleTimestampShape {
    components: usize,
    separator: char,
    fraction_digits: usize,
}

fn apply_subtitle_window(data: Vec<u8>, requested_format: &str, window: SubtitleWindow) -> Vec<u8> {
    if window.start_ticks.is_none() && window.end_ticks.is_none() {
        return data;
    }
    if !matches!(
        requested_format.to_ascii_lowercase().as_str(),
        "vtt" | "webvtt" | "srt" | "subrip"
    ) {
        return data;
    }
    let text = match String::from_utf8(data) {
        Ok(text) => text,
        Err(error) => return error.into_bytes(),
    };

    let normalized = text
        .strip_prefix('\u{feff}')
        .unwrap_or(&text)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let start_ticks = window.start_ticks.unwrap_or(0).max(0);
    let end_ticks = window
        .end_ticks
        .map(|duration| start_ticks.saturating_add(duration.max(0)));
    let mut output = Vec::new();

    for block in normalized.split("\n\n") {
        let Some((timestamp_line_index, start, end, start_shape, end_shape)) = block
            .lines()
            .enumerate()
            .find_map(|(index, line)| {
                parse_subtitle_timestamp_line(line).map(|range| (index, range))
            })
            .map(|(index, (start, end, start_shape, end_shape))| {
                (index, start, end, start_shape, end_shape)
            })
        else {
            output.push(block.to_string());
            continue;
        };

        if start < start_ticks || end_ticks.is_some_and(|limit| start >= limit) {
            continue;
        }

        let mut lines: Vec<String> = block.lines().map(str::to_string).collect();
        if !window.copy_timestamps {
            lines[timestamp_line_index] = format_subtitle_timestamp_line(
                &lines[timestamp_line_index],
                start.saturating_sub(start_ticks),
                end.saturating_sub(start_ticks),
                start_shape,
                end_shape,
            );
        }
        output.push(lines.join("\n"));
    }

    let mut rendered = output.join("\n\n");
    if normalized.ends_with('\n') {
        rendered.push('\n');
    }
    rendered.into_bytes()
}

fn parse_subtitle_timestamp_line(
    line: &str,
) -> Option<(i64, i64, SubtitleTimestampShape, SubtitleTimestampShape)> {
    let (raw_start, raw_end) = line.split_once("-->")?;
    let (start, start_shape) = parse_subtitle_timestamp(raw_start.trim())?;
    let end_token = raw_end.split_whitespace().next()?;
    let (end, end_shape) = parse_subtitle_timestamp(end_token)?;
    Some((start, end, start_shape, end_shape))
}

fn parse_subtitle_timestamp(value: &str) -> Option<(i64, SubtitleTimestampShape)> {
    let value = value.trim();
    let separator = if value.contains('.') { '.' } else { ',' };
    let (whole, fraction) = value.split_once(separator).unwrap_or((value, ""));
    let parts: Vec<_> = whole.split(':').collect();
    let (hours, minutes, seconds) = match parts.as_slice() {
        [minutes, seconds] => (
            0_i64,
            minutes.parse::<i64>().ok()?,
            seconds.parse::<i64>().ok()?,
        ),
        [hours, minutes, seconds] => (
            hours.parse::<i64>().ok()?,
            minutes.parse::<i64>().ok()?,
            seconds.parse::<i64>().ok()?,
        ),
        _ => return None,
    };
    let fraction_digits = fraction.len().clamp(1, 3);
    let mut millis = fraction.chars().take(3).collect::<String>();
    while millis.len() < 3 {
        millis.push('0');
    }
    let millis: i64 = millis.parse().ok()?;
    let total_millis: i64 = (((hours * 60 + minutes) * 60 + seconds) * 1_000) + millis;
    Some((
        total_millis.saturating_mul(10_000),
        SubtitleTimestampShape {
            components: parts.len(),
            separator,
            fraction_digits,
        },
    ))
}

fn format_subtitle_timestamp_line(
    original: &str,
    start_ticks: i64,
    end_ticks: i64,
    start_shape: SubtitleTimestampShape,
    end_shape: SubtitleTimestampShape,
) -> String {
    let Some((raw_start, raw_end)) = original.split_once("-->") else {
        return original.to_string();
    };
    let leading = raw_start
        .find(|character: char| !character.is_whitespace())
        .unwrap_or(raw_start.len());
    let trailing = raw_end
        .trim_start()
        .find(char::is_whitespace)
        .map(|index| &raw_end.trim_start()[index..])
        .unwrap_or("");
    format!(
        "{}{} --> {}{}",
        &raw_start[..leading],
        format_subtitle_timestamp(start_ticks, start_shape),
        format_subtitle_timestamp(end_ticks, end_shape),
        trailing
    )
}

fn format_subtitle_timestamp(ticks: i64, shape: SubtitleTimestampShape) -> String {
    let total_millis = ticks.max(0) / 10_000;
    let hours = total_millis / 3_600_000;
    let minutes = (total_millis / 60_000) % 60;
    let seconds = (total_millis / 1_000) % 60;
    let millis = total_millis % 1_000;
    let fraction = format!("{millis:03}");
    let fraction = &fraction[..shape.fraction_digits];
    if shape.components == 3 {
        format!(
            "{hours:02}:{minutes:02}:{seconds:02}{}{fraction}",
            shape.separator
        )
    } else {
        format!(
            "{:02}:{seconds:02}{}{fraction}",
            hours * 60 + minutes,
            shape.separator
        )
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct UploadSubtitleRequest {
    language: Option<String>,
    format: Option<String>,
    is_forced: Option<bool>,
    is_hearing_impaired: Option<bool>,
    data: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct SubtitleDeleteQuery {
    media_source_id: Option<String>,
}

fn sanitize_subtitle_format(raw: Option<&str>) -> String {
    let ext = raw
        .unwrap_or("srt")
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    match ext.as_str() {
        "srt" | "vtt" | "webvtt" | "ass" | "ssa" | "sub" | "smi" | "sami" | "ttml" => ext,
        _ => "srt".into(),
    }
}

fn decode_uploaded_subtitle(body: &[u8]) -> AppResult<(Vec<u8>, String, String, bool, bool)> {
    // Emby/Jellyfin UploadSubtitle submits JSON `{ Language, Format, IsForced,
    // IsHearingImpaired, Data: "<base64>" }`. Also accept raw subtitle bytes
    // for simple curl/tool uploads.
    if let Ok(req) = serde_json::from_slice::<UploadSubtitleRequest>(body)
        && let Some(encoded) = req.data.as_deref()
    {
        use base64::Engine as _;
        let cleaned: String = encoded.chars().filter(|c| !c.is_whitespace()).collect();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(cleaned)
            .map_err(|error| {
                AppError::ValidationError(format!("Invalid base64 subtitle Data: {error}"))
            })?;
        let format = sanitize_subtitle_format(req.format.as_deref());
        let language = req
            .language
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or("und")
            .to_string();
        return Ok((
            bytes,
            format,
            language,
            req.is_forced.unwrap_or(false),
            req.is_hearing_impaired.unwrap_or(false),
        ));
    }
    Ok((body.to_vec(), "srt".into(), "und".into(), false, false))
}

async fn upload_subtitle(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let item_id =
        parse_media_id(&id).ok_or_else(|| AppError::ValidationError("Invalid item ID".into()))?;
    let row = emby_db::repo::items::get_by_id(&state.db, item_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Item {id} not found")))?;
    let (subtitle_bytes, format, language, is_forced, is_hearing_impaired) =
        decode_uploaded_subtitle(&body)?;
    let file_name = format!(
        "uploaded-{}.{format}",
        chrono::Utc::now().timestamp_millis()
    );
    let (path, next_index) = save_managed_subtitle(
        &state,
        item_id,
        ManagedSubtitle {
            data: &subtitle_bytes,
            display_title: &file_name,
            format: &format,
            language: &language,
            is_forced,
            is_hearing_impaired,
        },
    )
    .await?;
    Ok(Json(json!({
        "Result": "Success",
        "ItemId": row.id.to_string(),
        "SubtitleStreamIndex": next_index,
        "Path": path.to_string_lossy(),
    })))
}

async fn delete_subtitle(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, media_source_id, index)): Path<(String, String, i32)>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    delete_subtitle_stream(&state, auth.user_id, &id, Some(&media_source_id), index).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_subtitle_by_index(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, index)): Path<(String, i32)>,
    Query(q): Query<SubtitleDeleteQuery>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    delete_subtitle_stream(
        &state,
        auth.user_id,
        &id,
        q.media_source_id.as_deref(),
        index,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct RemoteSubtitleQuery {
    media_source_id: Option<String>,
    is_perfect_match: Option<bool>,
    is_forced: Option<bool>,
    is_hearing_impaired: Option<bool>,
}

async fn require_subtitle_downloading(state: &ApiState, user_id: Uuid) -> AppResult<()> {
    if let Some(user_name) =
        crate::routes::access::policy_denied_user_name(state, user_id, "EnableSubtitleDownloading")
            .await?
    {
        return Err(AppError::Forbidden(format!(
            "User {user_name} does not have access to SubtitleDownloading feature."
        )));
    }
    Ok(())
}

async fn download_remote_subtitle(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, subtitle_id)): Path<(String, String)>,
    Query(q): Query<RemoteSubtitleQuery>,
) -> AppResult<impl IntoResponse> {
    require_subtitle_downloading(&state, auth.user_id).await?;
    let item_id = parse_media_id(&id).ok_or_else(|| AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Unrecognized Guid format.".into(),
    })?;
    // Emby validates the provider identifier before resolving a requested
    // media source. Clients rely on this precedence: an invalid provider id
    // returns the provider's legacy plain-text error even when MediaSourceId
    // is stale or absent.
    if !valid_remote_subtitle_id(&subtitle_id) || !opensubtitles_is_configured(&state).await {
        return Err(unavailable_remote_subtitle_error());
    }
    let row = require_item_media_source_access(
        &state,
        auth.user_id,
        item_id,
        q.media_source_id.as_deref(),
    )
    .await?;
    let client = build_opensubtitles_client(&state).await?;
    let downloaded = client.download(&subtitle_id).await?;
    let (path, next_index) = save_managed_subtitle(
        &state,
        row.id,
        ManagedSubtitle {
            data: &downloaded.data,
            display_title: &downloaded.file_name,
            format: &downloaded.format,
            language: "und",
            is_forced: q.is_forced.unwrap_or(false),
            is_hearing_impaired: q.is_hearing_impaired.unwrap_or(false),
        },
    )
    .await?;

    Ok(Json(json!({
        "Result": "Success",
        "ItemId": row.id.to_string(),
        "MediaSourceId": q.media_source_id.unwrap_or_else(|| row.id.to_string()),
        "SubtitleStreamIndex": next_index,
        "Path": path.to_string_lossy(),
    })))
}

async fn download_provider_subtitle(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(subtitle_id): Path<String>,
) -> AppResult<Response> {
    require_subtitle_downloading(&state, auth.user_id).await?;
    if !valid_remote_subtitle_id(&subtitle_id) || !opensubtitles_is_configured(&state).await {
        return Err(unavailable_remote_subtitle_error());
    }
    let client = build_opensubtitles_client(&state).await?;
    let downloaded = client.download(&subtitle_id).await?;
    let mime = subtitle_mime(&downloaded.format);
    let file_name = sanitize_attachment_filename(&downloaded.file_name);
    let response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{file_name}\""),
        )
        .body(Body::from(downloaded.data))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    Ok(response)
}

struct ManagedSubtitle<'a> {
    data: &'a [u8],
    display_title: &'a str,
    format: &'a str,
    language: &'a str,
    is_forced: bool,
    is_hearing_impaired: bool,
}

async fn subtitle_mutation_guard(
    state: &ApiState,
    item_id: i64,
) -> tokio::sync::OwnedMutexGuard<()> {
    state
        .media_extraction_lock(format!("subtitle-mutation:{item_id}"))
        .lock_owned()
        .await
}

/// Give each save an exclusive storage identity independent of its display title.
async fn write_managed_subtitle(
    dir: &std::path::Path,
    subtitle: &ManagedSubtitle<'_>,
) -> AppResult<(std::path::PathBuf, TempFileGuard)> {
    tokio::fs::create_dir_all(dir).await?;
    let extension = sanitize_subtitle_format(Some(subtitle.format));
    let path = dir.join(format!("{}.{extension}", Uuid::new_v4().simple()));
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .await?;
    let cleanup = TempFileGuard::new(path.clone());
    file.write_all(subtitle.data).await?;
    file.flush().await?;
    Ok((path, cleanup))
}

async fn save_managed_subtitle(
    state: &ApiState,
    item_id: i64,
    subtitle: ManagedSubtitle<'_>,
) -> AppResult<(std::path::PathBuf, i64)> {
    let _guard = subtitle_mutation_guard(state, item_id).await;
    let dir = state
        .config
        .data_dir
        .join("subtitles")
        .join(item_id.to_string());
    let (path, mut cleanup) = write_managed_subtitle(&dir, &subtitle).await?;
    // Allocate the index inside the same row lock as probes and scanner edits.
    let index = emby_db::repo::items::edit_media_streams(&state.db, item_id, |streams| {
        let index = streams
            .iter()
            .filter_map(|stream| stream.get("Index").and_then(Value::as_i64))
            .max()
            .unwrap_or(-1)
            .checked_add(1)
            .ok_or_else(|| AppError::InternalError("No available subtitle stream index".into()))?;
        streams.push(json!({
            "Index": index,
            "Type": "Subtitle",
            "Codec": subtitle.format,
            "DisplayTitle": subtitle.display_title,
            "Path": path.to_string_lossy(),
            "IsExternal": true,
            "LinlangManaged": true,
            "IsForced": subtitle.is_forced,
            "IsHearingImpaired": subtitle.is_hearing_impaired,
            "IsTextSubtitleStream": true,
            "Language": subtitle.language,
        }));
        Ok(index)
    })
    .await?;
    cleanup.disarm();
    state.invalidate_media_read_cache().await;
    Ok((path, index))
}

async fn delete_subtitle_stream(
    state: &ApiState,
    user_id: Uuid,
    id: &str,
    media_source_id: Option<&str>,
    index: i32,
) -> AppResult<()> {
    let item_id =
        parse_media_id(id).ok_or_else(|| AppError::ValidationError("Invalid item ID".into()))?;
    let selected =
        require_item_media_source_access(state, user_id, item_id, media_source_id).await?;
    let _guard = subtitle_mutation_guard(state, selected.id).await;
    let delete_path = emby_db::repo::items::edit_media_streams(&state.db, selected.id, |streams| {
        let (position, path) =
            external_subtitle_path(streams, index).ok_or_else(|| AppError::PlainText {
                status: StatusCode::BAD_REQUEST,
                message: "Value cannot be null. (Parameter 'path')".into(),
            })?;
        streams.remove(position);
        // Older concurrent downloads may still share a single managed file.
        let shared = streams.iter().any(|stream| {
            stream
                .get("Path")
                .and_then(Value::as_str)
                .map(std::path::Path::new)
                == Some(path.as_path())
        });
        Ok((!shared).then_some(path))
    })
    .await?;
    state.invalidate_media_read_cache().await;
    let Some(delete_path) = delete_path else {
        return Ok(());
    };
    match tokio::fs::remove_file(&delete_path).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(
                path = %delete_path.display(),
                %error,
                "Failed to remove deleted external subtitle file from disk"
            );
        }
    }
    Ok(())
}

fn external_subtitle_path(streams: &[Value], index: i32) -> Option<(usize, std::path::PathBuf)> {
    streams.iter().enumerate().find_map(|(position, stream)| {
        let stream_index = stream.get("Index").and_then(Value::as_i64)?;
        let stream_type = stream.get("Type").and_then(Value::as_str)?;
        (stream_index == i64::from(index) && stream_type.eq_ignore_ascii_case("Subtitle"))
            .then(|| stream.get("Path").and_then(Value::as_str))
            .flatten()
            .filter(|path| !path.is_empty())
            .map(|path| (position, std::path::PathBuf::from(path)))
    })
}

async fn search_remote_subtitles(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, language)): Path<(String, String)>,
    Query(q): Query<RemoteSubtitleQuery>,
) -> AppResult<impl IntoResponse> {
    let item_id =
        parse_media_id(&id).ok_or_else(|| AppError::ValidationError("Invalid item ID".into()))?;
    let row = require_item_media_source_access(
        &state,
        auth.user_id,
        item_id,
        q.media_source_id.as_deref(),
    )
    .await?;
    if !opensubtitles_is_configured(&state).await {
        return Ok(Json(Vec::<Value>::new()));
    }
    let provider_ids = row.provider_ids.as_object();
    let client = build_opensubtitles_client(&state).await?;
    let languages = emby_language_to_opensubtitles(&language);
    let results = client
        .search(OpenSubtitlesSearch {
            query: Some(row.name.clone()),
            languages: Some(languages),
            imdb_id: provider_ids
                .and_then(|p| p.get("Imdb").or_else(|| p.get("IMDb")))
                .and_then(|v| v.as_str())
                .map(String::from),
            tmdb_id: provider_ids
                .and_then(|p| p.get("Tmdb").or_else(|| p.get("TMDB")))
                .and_then(|v| v.as_str())
                .map(String::from),
            season_number: row.parent_index_number,
            episode_number: row.index_number,
        })
        .await?;

    let filtered: Vec<Value> = results
        .into_iter()
        .filter(|r| {
            if let Some(v) = q.is_forced
                && r.get("IsForced").and_then(|v| v.as_bool()).unwrap_or(false) != v
            {
                return false;
            }
            if let Some(v) = q.is_hearing_impaired
                && r.get("IsHearingImpaired")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                    != v
            {
                return false;
            }
            if let Some(v) = q.is_perfect_match
                && r.get("IsPerfectMatch")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                    != v
            {
                return false;
            }
            true
        })
        .collect();

    Ok(Json(filtered))
}

#[cfg(test)]
mod media_source_tests {
    use super::media_source_id_matches;
    use serde_json::json;

    #[test]
    fn subtitle_streams_accept_primary_and_persisted_alternate_sources() {
        let sources = json!([
            { "Id": "legacy-primary" },
            { "Id": "alternate-source" }
        ]);
        assert!(media_source_id_matches(&sources, 42, "mediasource_42"));
        assert!(media_source_id_matches(&sources, 42, "alternate-source"));
        assert!(!media_source_id_matches(&sources, 42, "missing-source"));
    }
}

async fn build_opensubtitles_client(state: &ApiState) -> AppResult<OpenSubtitlesClient> {
    let rt = state.runtime_config.read().await;
    OpenSubtitlesClient::new(OpenSubtitlesConfig {
        api_key: non_empty_config_value(rt.opensubtitles_api_key.clone()).unwrap_or_default(),
        username: non_empty_config_value(rt.opensubtitles_username.clone()),
        password: non_empty_config_value(rt.opensubtitles_password.clone()),
        http_proxy: rt.http_proxy.clone(),
    })
}

async fn opensubtitles_is_configured(state: &ApiState) -> bool {
    let rt = state.runtime_config.read().await;
    if non_empty_config_value(rt.opensubtitles_api_key.clone()).is_some() {
        return true;
    }
    let username = non_empty_config_value(rt.opensubtitles_username.clone());
    let password = non_empty_config_value(rt.opensubtitles_password.clone());
    username.is_some() && password.is_some()
}

fn unavailable_remote_subtitle_error() -> AppError {
    // Current Emby returns this plain 500 when no subtitle provider can resolve
    // a requested remote subtitle. Do not leak Linlang's provider credentials.
    AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Index was outside the bounds of the array.".into(),
    }
}

fn valid_remote_subtitle_id(subtitle_id: &str) -> bool {
    let file_id = subtitle_id
        .strip_prefix("opensubtitles:")
        .or_else(|| subtitle_id.strip_prefix("opensubtitles-xmlrpc:"))
        .unwrap_or(subtitle_id);
    !file_id.is_empty() && file_id.bytes().all(|byte| byte.is_ascii_digit())
}

fn emby_language_to_opensubtitles(language: &str) -> String {
    match language.to_lowercase().as_str() {
        "chi" | "zho" | "zh" | "zh-cn" | "chs" => "zh-cn".into(),
        "zht" | "zh-tw" | "cht" => "zh-tw".into(),
        "eng" | "en" | "en-us" => "en".into(),
        "jpn" | "ja" => "ja".into(),
        "kor" | "ko" => "ko".into(),
        "fre" | "fra" | "fr" => "fr".into(),
        "ger" | "deu" | "de" => "de".into(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn subtitle_aliases_are_visible_to_the_path_normalizer() {
        use crate::middleware::path_normalizer::canonicalize_emby_path;

        for prefix in ["/Videos", "/Items"] {
            for suffix in [
                "/42/src/Subtitles/1/Stream.vtt",
                "/42/src/Subtitles/1/100/Stream.vtt",
                "/42/Subtitles",
                "/42/MediaSources/src/Subtitles/1",
                "/42/Subtitles/1",
                "/42/Subtitles/1/Delete",
            ] {
                let path = format!("{prefix}{suffix}");
                assert_eq!(canonicalize_emby_path(&path.to_ascii_lowercase()), path);
            }
        }
    }

    #[tokio::test]
    async fn concurrent_subtitle_saves_isolate_same_title_and_failed_save_cleanup() {
        let dir = std::env::temp_dir().join(format!("linlang-subtitles-{}", Uuid::new_v4()));
        let first = ManagedSubtitle {
            data: b"first",
            display_title: "download.srt",
            format: "srt",
            language: "und",
            is_forced: false,
            is_hearing_impaired: false,
        };
        let second = ManagedSubtitle {
            data: b"second",
            ..first
        };
        let (one, two) = tokio::try_join!(
            write_managed_subtitle(&dir, &first),
            write_managed_subtitle(&dir, &second),
        )
        .unwrap();
        let (first_path, cleanup) = one;
        let (second_path, mut published) = two;
        published.disarm();
        assert_ne!(first_path, second_path);
        assert_eq!(tokio::fs::read(&first_path).await.unwrap(), b"first");
        cleanup.remove_now().await;
        assert!(!tokio::fs::try_exists(first_path).await.unwrap());
        assert_eq!(tokio::fs::read(second_path).await.unwrap(), b"second");
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[test]
    fn opensubtitles_errors_map_to_local_http_statuses() {
        use crate::opensubtitles::classify_opensubtitles_http_status;

        let bad_proxy = OpenSubtitlesClient::new(OpenSubtitlesConfig {
            api_key: String::new(),
            username: None,
            password: None,
            http_proxy: Some("://not-a-valid-proxy".into()),
        })
        .err()
        .expect("invalid proxy must fail");
        assert_eq!(bad_proxy.into_response().status(), StatusCode::BAD_REQUEST);

        for (upstream, expected) in [
            (StatusCode::UNAUTHORIZED, StatusCode::BAD_REQUEST),
            (StatusCode::FORBIDDEN, StatusCode::BAD_REQUEST),
            (
                StatusCode::TOO_MANY_REQUESTS,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (StatusCode::INTERNAL_SERVER_ERROR, StatusCode::BAD_GATEWAY),
        ] {
            let error = classify_opensubtitles_http_status("search", upstream);
            assert_eq!(error.into_response().status(), expected);
        }
    }

    #[test]
    fn srt_to_webvtt_rewrites_timestamp_separator() {
        let vtt = emby_media::subtitle::convert(
            "1\r\n00:00:01,250 --> 00:00:02,500\r\nhello\r\n",
            emby_media::subtitle::SubtitleFormat::Srt,
            emby_media::subtitle::SubtitleFormat::Vtt,
        )
        .unwrap();
        assert!(vtt.starts_with("WEBVTT\n\n"));
        assert!(vtt.contains("00:00:01.250 --> 00:00:02.500"));
        assert!(vtt.contains("hello"));
    }

    #[tokio::test]
    async fn attachment_cache_separates_indices_without_changing_download_names() {
        let root = std::env::temp_dir().join(format!("linlang-attachment-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        for name in ["font.ttf", "attachment.bin"] {
            for index in [2, 3] {
                let path = root.join(attachment_cache_name(index, name));
                tokio::fs::write(&path, [index as u8]).await.unwrap();
            }
            for index in [2, 3] {
                let path = root.join(attachment_cache_name(index, name));
                let response = serve_attachment_file(path.to_str().unwrap(), name).await;
                assert_eq!(
                    response.headers()[header::CONTENT_DISPOSITION]
                        .to_str()
                        .unwrap(),
                    format!("attachment; filename=\"{name}\"")
                );
                let data = axum::body::to_bytes(response.into_body(), 16)
                    .await
                    .unwrap();
                assert_eq!(data.as_ref(), &[index as u8]);
            }
        }
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn attachment_dump_requires_nonempty_data_and_cleans_up_on_early_exit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("font.ttf");
        assert!(!has_attachment_data(&path).await.unwrap());
        {
            let _guard = TempFileGuard::new(path.clone());
            tokio::fs::write(&path, []).await.unwrap();
            assert!(!has_attachment_data(&path).await.unwrap());
            tokio::fs::write(&path, b"font").await.unwrap();
            assert!(has_attachment_data(&path).await.unwrap());
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while tokio::fs::try_exists(&path).await.unwrap() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("temporary attachment still exists two seconds after dropping the guard");
    }

    #[test]
    fn sanitize_attachment_filename_removes_path_characters() {
        assert_eq!(
            sanitize_attachment_filename("../Fonts:Main.ttf"),
            "_Fonts_Main.ttf"
        );
        assert_eq!(sanitize_attachment_filename("..."), "attachment.bin");
    }

    #[test]
    fn embedded_subtitle_extraction_only_accepts_text_streams() {
        assert!(is_text_subtitle_stream(&json!({
            "Codec": "subrip",
            "IsTextSubtitleStream": true
        })));
        assert!(!is_text_subtitle_stream(&json!({
            "Codec": "hdmv_pgs_subtitle",
            "IsTextSubtitleStream": false
        })));
        assert!(subtitle_output_format("vtt").is_ok());
        assert!(subtitle_output_format("pgs").is_err());
    }

    #[test]
    fn subtitle_window_filters_by_cue_start_and_rebases_timestamps() {
        let input = b"WEBVTT\n\n00:59.000 --> 01:00.000\nbefore\n\n01:20.410 --> 01:21.620\nfirst\n\n01:29.630 --> 01:33.140\nlast\n";
        let output = apply_subtitle_window(
            input.to_vec(),
            "vtt",
            SubtitleWindow {
                start_ticks: Some(800_000_000),
                end_ticks: Some(100_000_000),
                copy_timestamps: false,
                ..Default::default()
            },
        );
        let output = String::from_utf8(output).unwrap();

        assert!(!output.contains("before"));
        assert!(output.contains("00:00.410 --> 00:01.620"));
        // Emby retains a cue that starts inside the end window, even if it
        // finishes after the window boundary.
        assert!(output.contains("00:09.630 --> 00:13.140"));
    }

    #[tokio::test]
    async fn subtitle_query_emits_vtt_time_map_and_parsed_cue_lru_cache_slices_in_memory() {
        let q: SubtitleStreamQuery = serde_urlencoded::from_str(
            "AddVttTimeMap=true&VttTimestampMap=2700000&StartTimeTicks=300000000",
        )
        .unwrap();
        let win = q.window(None);
        assert_eq!(win.start_ticks, Some(300_000_000));
        assert_eq!(win.vtt_time_map_mpegts, Some(2_700_000));

        let dir = tempfile::tempdir().unwrap();
        let srt_path = dir.path().join("episode.srt");
        tokio::fs::write(
            &srt_path,
            "1\n00:00:05,000 --> 00:00:08,000\nEarly\n\n\
             2\n00:00:29,500 --> 00:00:32,000\nSpanning\n\n\
             3\n00:00:31,000 --> 00:00:34,000\nSeeked\n",
        )
        .await
        .unwrap();

        // 1. Direct stream with AddVttTimeMap=true emits X-TIMESTAMP-MAP header and rebases to StartTimeTicks.
        let (direct_bytes, direct_mime) = read_subtitle_payload(
            srt_path.to_str().unwrap(),
            SubtitleRequest::Direct {
                format: "vtt".into(),
                window: win,
            },
        )
        .await
        .unwrap();
        assert_eq!(direct_mime, "text/vtt");
        let direct_vtt = String::from_utf8(direct_bytes).unwrap();
        assert!(
            direct_vtt.starts_with("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:2700000,LOCAL:00:00:00.000\n\n")
        );
        assert!(!direct_vtt.contains("Early"));
        assert!(direct_vtt.contains("00:00:01.000 --> 00:00:04.000\nSeeked"));

        // 2. HLS segment request populates PARSED_SUBTITLE_CACHE and slices cues via binary search.
        let clock = HlsClock::new(Some(30.0), Some(2_700_000));
        let hls_win = HlsSubtitleWindow::at_clock(0, 3, 600_000_000, clock).unwrap();
        let (hls_bytes_1, _) =
            read_subtitle_payload(srt_path.to_str().unwrap(), SubtitleRequest::Hls(hls_win))
                .await
                .unwrap();
        let (hls_bytes_2, _) =
            read_subtitle_payload(srt_path.to_str().unwrap(), SubtitleRequest::Hls(hls_win))
                .await
                .unwrap();
        assert_eq!(hls_bytes_1, hls_bytes_2);
        let hls_vtt = String::from_utf8(hls_bytes_1).unwrap();
        assert!(
            hls_vtt.starts_with("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:2700000,LOCAL:00:00:30.000\n\n")
        );
        assert!(!hls_vtt.contains("Early"));
        assert!(hls_vtt.contains("Spanning"));
        assert!(hls_vtt.contains("Seeked"));
    }

    #[test]
    fn subtitle_window_copy_timestamps_keeps_original_clock() {
        let input = b"WEBVTT\n\n00:59.000 --> 01:00.000\nbefore\n\n01:20.410 --> 01:21.620\nkept\n";
        let output = apply_subtitle_window(
            input.to_vec(),
            "vtt",
            SubtitleWindow {
                start_ticks: Some(800_000_000),
                end_ticks: None,
                copy_timestamps: true,
                ..Default::default()
            },
        );
        let output = String::from_utf8(output).unwrap();

        assert!(!output.contains("before"));
        assert!(output.contains("01:20.410 --> 01:21.620"));
    }

    #[test]
    fn only_path_backed_subtitles_are_deletable() {
        let streams = json!([
            {"Index": 2, "Type": "Subtitle", "Codec": "subrip"},
            {
                "Index": 3,
                "Type": "Subtitle",
                "Codec": "subrip",
                "Path": "/tmp/external.srt"
            },
        ]);

        let streams = streams.as_array().unwrap();
        assert!(external_subtitle_path(streams, 2).is_none());
        assert_eq!(
            external_subtitle_path(streams, 3)
                .map(|(_, path)| path)
                .as_deref(),
            Some(std::path::Path::new("/tmp/external.srt"))
        );
        assert!(external_subtitle_path(streams, 99).is_none());
    }

    #[test]
    fn remote_subtitle_ids_must_use_numeric_provider_file_ids() {
        for subtitle_id in ["123", "opensubtitles:456", "opensubtitles-xmlrpc:789"] {
            assert!(valid_remote_subtitle_id(subtitle_id));
        }
        for subtitle_id in [
            "",
            "not-valid",
            "opensubtitles:abc",
            "opensubtitles-xmlrpc:abc",
            "other:123",
        ] {
            assert!(!valid_remote_subtitle_id(subtitle_id));
        }
    }

    #[test]
    fn unavailable_remote_subtitle_error_matches_reference_emby() {
        match unavailable_remote_subtitle_error() {
            AppError::PlainText { status, message } => {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(message, "Index was outside the bounds of the array.");
            }
            error => panic!("unexpected remote subtitle error: {error:?}"),
        }
    }

    #[tokio::test]
    async fn read_subtitle_payload_converts_ass_to_webvtt() {
        let ass_path = std::env::temp_dir().join(format!(
            "linlang-sub-test-{}.ass",
            uuid::Uuid::new_v4().simple()
        ));
        let ass_content = "[Script Info]\nTitle: Test\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.50,Default,,0,0,0,,{\\b1}Hello\\NWorld\n";
        tokio::fs::write(&ass_path, ass_content).await.unwrap();
        let request = SubtitleRequest::Direct {
            format: "vtt".into(),
            window: SubtitleWindow::default(),
        };
        let (bytes, mime) = read_subtitle_payload(ass_path.to_str().unwrap(), request)
            .await
            .unwrap();
        let _ = tokio::fs::remove_file(&ass_path).await;
        let text = String::from_utf8(bytes).unwrap();
        assert_eq!(mime, "text/vtt");
        assert!(
            text.starts_with("WEBVTT"),
            "ASS requested as .vtt must be converted to WebVTT, got: {text}"
        );
        assert!(text.contains("00:00:01.000 --> 00:00:03.500"));
        assert!(text.contains("Hello\nWorld"));
    }

    #[test]
    fn subtitle_window_handles_utf8_bom_and_cr_line_endings() {
        let input = "\u{feff}00:59.000 --> 01:00.000\rbefore\r\r01:20.500 --> 01:21.500\rkept\r";
        let output = apply_subtitle_window(
            input.as_bytes().to_vec(),
            "vtt",
            SubtitleWindow {
                start_ticks: Some(800_000_000),
                end_ticks: None,
                copy_timestamps: false,
                ..Default::default()
            },
        );
        let text = String::from_utf8(output).unwrap();
        assert!(
            !text.contains("before"),
            "BOM/CR cue before window must be dropped: {text:?}"
        );
        assert!(
            text.contains("00:00.500 --> 00:01.500"),
            "CR-separated cue inside window must be rebased: {text:?}"
        );
        assert!(text.contains("kept"));
    }

    fn test_api_state_for_subtitles(cache_dir: std::path::PathBuf) -> ApiState {
        let config = emby_core::config::AppConfig {
            database_url: "postgres://localhost/unused".into(),
            database_max_connections: 1,
            redis_url: None,
            redis_key_prefix: "test".into(),
            server_host: "127.0.0.1".into(),
            server_port: 0,
            ffmpeg_path: std::path::PathBuf::from("/nonexistent/ffmpeg"),
            ffprobe_path: std::path::PathBuf::from("/nonexistent/ffprobe"),
            transcode_dir: cache_dir.join("transcodes"),
            cache_dir,
            config_dir: std::env::temp_dir(),
            data_dir: std::env::temp_dir(),
            server_id: "subtitle-gate-test".into(),
            web_dir: None,
        };
        let pool = emby_db::PgPool::connect_lazy(&config.database_url).unwrap();
        let transcode = emby_media::transcode::TranscodeManager::new(
            config.ffmpeg_path.clone(),
            config.transcode_dir.clone(),
        );
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let (app, _, _) = emby_core::state::AppState::new(pool, config, tx, None);
        ApiState::new(app, std::sync::Arc::new(transcode))
    }

    fn test_media_row(path: &str, strm_target: Option<&str>) -> emby_db::models::MediaItemRow {
        let now = chrono::Utc::now();
        emby_db::models::MediaItemRow {
            id: 42,
            entity_id: 42,
            presentation_id: 42,
            guid: None,
            etag: None,
            name: "Test".into(),
            original_title: None,
            sort_name: None,
            r#type: "Movie".into(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            production_year: None,
            community_rating: None,
            official_rating: None,
            date_created: now,
            date_modified: Some(now),
            premiere_date: None,
            end_date: None,
            run_time_ticks: None,
            is_folder: false,
            path: Some(path.into()),
            library_id: 1,
            overview: None,
            tagline: None,
            video_codec: None,
            audio_codec: None,
            width: None,
            height: None,
            average_frame_rate: None,
            container: Some("mkv".into()),
            size: Some(1024),
            media_source_run_time_ticks: None,
            media_sources: json!([]),
            media_streams: json!([]),
            provider_ids: json!({}),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people: json!([]),
            genres: json!([]),
            studios: json!([]),
            tags: json!([]),
            chapters: json!([]),
            external_urls: json!([]),
            remote_trailers: json!([]),
            locked_fields: json!([]),
            extra_data: json!({}),
            is_locked: false,
            tmdb_collection_id: None,
            tmdb_collection_name: None,
            strm_target: strm_target.map(str::to_owned),
            intro_start_ticks: None,
            intro_end_ticks: None,
            credits_start_ticks: None,
        }
    }

    #[tokio::test]
    async fn embedded_subtitle_and_attachment_extraction_default_off_and_block_remote_strm() {
        let dir = tempfile::tempdir().unwrap();
        let state = test_api_state_for_subtitles(dir.path().to_path_buf());
        let local_row = test_media_row("/media/local.mkv", None);
        let remote_row =
            test_media_row("/media/remote.strm", Some("https://cdn.example/movie.mkv"));

        // 1. Default off blocks even local embedded extraction without touching cache/ffmpeg.
        assert!(matches!(
            extract_embedded_subtitle_to_cache(&state, &local_row, 2, "srt").await,
            Err(AppError::NotFound(msg)) if msg.contains("disabled")
        ));
        assert!(matches!(
            extract_attachment_to_cache(&state, &local_row, 3, "font.ttf").await,
            Err(AppError::NotFound(msg)) if msg.contains("disabled")
        ));
        assert!(!dir.path().join("subtitles").exists());
        assert!(!dir.path().join("attachments").exists());

        // 2. Even when globally enabled for local disks, remote STRM URLs remain isolated.
        {
            let mut rt = state.runtime_config.write().await;
            rt.enable_subtitle_extraction = true;
            rt.enable_on_the_fly_attachment_extraction = true;
        }
        assert!(matches!(
            extract_embedded_subtitle_to_cache(&state, &remote_row, 2, "srt").await,
            Err(AppError::NotFound(msg)) if msg.contains("remote")
        ));
        assert!(matches!(
            extract_attachment_to_cache(&state, &remote_row, 3, "font.ttf").await,
            Err(AppError::NotFound(msg)) if msg.contains("remote")
        ));
        assert!(!dir.path().join("subtitles").exists());
        assert!(!dir.path().join("attachments").exists());
    }
}
