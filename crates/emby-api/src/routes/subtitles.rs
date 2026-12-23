//! SubtitleService route handlers.

use axum::{
    Json, Router,
    body::Body,
    extract::{Extension, Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use emby_core::{
    error::{AppError, AppResult},
    state::non_empty_config_value,
};
use emby_media::{
    command::{REMOTE_IO_TIMEOUT_MICROS, supports_rw_timeout},
    process::force_direct_media_network,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::media_io::TempFileGuard;
use crate::middleware::{auth::AuthenticatedUser, public_ids::resolve_media_resource_id_cached};
use crate::opensubtitles::{OpenSubtitlesClient, OpenSubtitlesConfig, OpenSubtitlesSearch};
use crate::routes::access::require_item_media_source_access;
use crate::state::ApiState;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route(
            "/Videos/{id}/{media_source_id}/Subtitles/{index}/Stream.{format}",
            get(get_subtitle_stream).head(get_subtitle_stream_head),
        )
        .route(
            "/Items/{id}/{media_source_id}/Subtitles/{index}/Stream.{format}",
            get(get_subtitle_stream).head(get_subtitle_stream_head),
        )
        .route(
            "/Videos/{id}/{media_source_id}/Subtitles/{index}/{start_ticks}/Stream.{format}",
            get(get_subtitle_stream_with_offset).head(get_subtitle_stream_with_offset_head),
        )
        .route(
            "/Items/{id}/{media_source_id}/Subtitles/{index}/{start_ticks}/Stream.{format}",
            get(get_subtitle_stream_with_offset).head(get_subtitle_stream_with_offset_head),
        )
        .route(
            "/Videos/{id}/{media_source_id}/Attachments/{index}/Stream",
            get(get_attachment_stream),
        )
        .route("/Videos/{id}/Subtitles", post(upload_subtitle))
        .route("/Items/{id}/Subtitles", post(upload_subtitle))
        .route(
            "/Videos/{id}/MediaSources/{media_source_id}/Subtitles/{index}",
            delete(delete_subtitle),
        )
        .route(
            "/Items/{id}/MediaSources/{media_source_id}/Subtitles/{index}",
            delete(delete_subtitle),
        )
        .route(
            "/Items/{id}/Subtitles/{index}",
            delete(delete_subtitle_by_index),
        )
        .route(
            "/Videos/{id}/Subtitles/{index}",
            delete(delete_subtitle_by_index),
        )
        .route(
            "/Items/{id}/Subtitles/{index}/Delete",
            post(delete_subtitle_by_index_post),
        )
        .route(
            "/Videos/{id}/Subtitles/{index}/Delete",
            post(delete_subtitle_by_index_post),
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
    end_position_ticks: Option<i64>,
    copy_timestamps: Option<bool>,
}

#[derive(Debug, Clone, Copy, Default)]
struct SubtitleWindow {
    start_ticks: Option<i64>,
    end_ticks: Option<i64>,
    copy_timestamps: bool,
}

impl SubtitleStreamQuery {
    fn window(&self, path_start_ticks: Option<i64>) -> SubtitleWindow {
        SubtitleWindow {
            start_ticks: self.start_position_ticks.or(path_start_ticks),
            end_ticks: self.end_position_ticks,
            copy_timestamps: self.copy_timestamps.unwrap_or(false),
        }
    }
}

async fn get_subtitle_stream(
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
    )
    .await
}

async fn get_subtitle_stream_head(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, media_source_id, index, format)): Path<(String, String, i32, String)>,
    Query(q): Query<SubtitleStreamQuery>,
) -> Response {
    serve_subtitle_head(
        &state,
        auth.user_id,
        &id,
        &media_source_id,
        index,
        &format,
        q.window(None),
    )
    .await
}

async fn get_subtitle_stream_with_offset(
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
    )
    .await
}

async fn get_subtitle_stream_with_offset_head(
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
    serve_subtitle_head(
        &state,
        auth.user_id,
        &id,
        &media_source_id,
        index,
        &format,
        q.window(Some(start_ticks)),
    )
    .await
}

async fn serve_subtitle(
    state: &ApiState,
    user_id: Uuid,
    id: &str,
    media_source_id: &str,
    index: i32,
    format: &str,
    window: SubtitleWindow,
) -> Response {
    let item_id = match resolve_media_resource_id_cached(state, id).await {
        Ok(Some(item_id)) => item_id,
        Ok(None) => return (StatusCode::BAD_REQUEST, "Invalid item ID").into_response(),
        Err(error) => return error.into_response(),
    };

    // Look up subtitle stream from media_streams JSONB
    let row = match require_item_media_source_access(state, user_id, item_id, Some(media_source_id))
        .await
    {
        Ok(row) => row,
        Err(e) => return e.into_response(),
    };
    if !media_source_id_matches(&row.media_sources, row.public_id, media_source_id) {
        return empty_subtitle_response(format);
    }

    match resolve_subtitle_path(state, &row, index, format).await {
        Ok(Some(path)) => match read_subtitle_payload(&path, format, window).await {
            Ok((data, mime)) => Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, mime)
                .body(Body::from(data))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
            Err(error) => subtitle_io_error_response(&path, "Subtitle file not found", error),
        },
        Ok(None) => (StatusCode::NOT_FOUND, "Subtitle stream not found").into_response(),
        Err(error) => error.into_response(),
    }
}

async fn serve_subtitle_head(
    state: &ApiState,
    user_id: Uuid,
    id: &str,
    media_source_id: &str,
    index: i32,
    format: &str,
    window: SubtitleWindow,
) -> Response {
    let item_id = match resolve_media_resource_id_cached(state, id).await {
        Ok(Some(item_id)) => item_id,
        Ok(None) => return (StatusCode::BAD_REQUEST, "Invalid item ID").into_response(),
        Err(error) => return error.into_response(),
    };

    let row = match require_item_media_source_access(state, user_id, item_id, Some(media_source_id))
        .await
    {
        Ok(row) => row,
        Err(e) => return e.into_response(),
    };
    if !media_source_id_matches(&row.media_sources, row.public_id, media_source_id) {
        return empty_subtitle_response(format);
    }

    match resolve_subtitle_path(state, &row, index, format).await {
        Ok(Some(path)) => {
            let (data, mime) = match read_subtitle_payload(&path, format, window).await {
                Ok(payload) => payload,
                Err(error) => {
                    return subtitle_io_error_response(&path, "Subtitle file not found", error);
                }
            };
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, mime)
                .header(header::CONTENT_LENGTH, data.len().to_string())
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Ok(None) => (StatusCode::NOT_FOUND, "Subtitle stream not found").into_response(),
        Err(error) => error.into_response(),
    }
}

pub(crate) fn media_source_id_matches(
    media_sources: &Value,
    public_id: i64,
    requested_id: &str,
) -> bool {
    if requested_id == format!("mediasource_{public_id}") {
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
    let item_id = match resolve_media_resource_id_cached(&state, &id).await {
        Ok(Some(item_id)) => item_id,
        Ok(None) => return (StatusCode::BAD_REQUEST, "Invalid item ID").into_response(),
        Err(error) => return error.into_response(),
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

    if let Some(path) = find_media_stream_path(&row, index, "Attachment") {
        return serve_attachment_file(&path).await;
    }
    match extract_attachment_to_cache(&state, &row, index).await {
        Ok(path) => serve_attachment_file(&path.to_string_lossy()).await,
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
    index: i32,
    requested_format: &str,
) -> AppResult<Option<String>> {
    if let Some(path) = find_media_stream_path(row, index, "Subtitle") {
        return Ok(Some(path));
    }
    match extract_embedded_subtitle_to_cache(state, row, index, requested_format).await {
        Ok(path) => Ok(Some(path.to_string_lossy().into_owned())),
        Err(AppError::NotFound(_)) => Ok(None),
        Err(error) => {
            tracing::warn!(item_id = %row.id, index, %error, "Embedded subtitle extraction failed");
            Err(error)
        }
    }
}

async fn extract_embedded_subtitle_to_cache(
    state: &ApiState,
    row: &emby_db::models::MediaItemRow,
    index: i32,
    requested_format: &str,
) -> AppResult<std::path::PathBuf> {
    let stream = row
        .media_streams
        .as_array()
        .and_then(|streams| {
            streams.iter().find(|stream| {
                stream.get("Index").and_then(Value::as_i64) == Some(i64::from(index))
                    && stream
                        .get("Type")
                        .and_then(Value::as_str)
                        .is_some_and(|value| value.eq_ignore_ascii_case("Subtitle"))
            })
        })
        .ok_or_else(|| AppError::NotFound("Subtitle stream not found".into()))?;
    if !is_text_subtitle_stream(stream) {
        return Err(AppError::NotFound(
            "Subtitle stream is not text based".into(),
        ));
    }

    let (extension, encoder, muxer) = subtitle_output_format(requested_format)?;
    let input = resolve_play_path(row)
        .ok_or_else(|| AppError::NotFound(format!("Item {} has no file path", row.id)))?;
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
        .map_err(|_| {
            AppError::InternalError("ffmpeg subtitle extraction timed out after 60s".into())
        })?
        .map_err(|error| {
            AppError::InternalError(format!("ffmpeg subtitle extraction failed: {error}"))
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AppError::InternalError(format!(
            "ffmpeg subtitle extraction exited with {}: {}",
            output.status,
            stderr.trim()
        )));
    }
    let metadata = tokio::fs::metadata(&temp_path)
        .await
        .map_err(AppError::IoError)?;
    if metadata.len() == 0 {
        return Err(AppError::NotFound(
            "Embedded subtitle extraction produced no data".into(),
        ));
    }
    tokio::fs::rename(&temp_path, &output_path).await?;
    temp_guard.disarm();
    Ok(output_path)
}

fn is_text_subtitle_stream(stream: &Value) -> bool {
    if let Some(is_text) = stream.get("IsTextSubtitleStream").and_then(Value::as_bool) {
        return is_text;
    }
    stream
        .get("Codec")
        .and_then(Value::as_str)
        .is_some_and(|codec| {
            matches!(
                codec.to_ascii_lowercase().as_str(),
                "srt" | "subrip" | "ass" | "ssa" | "vtt" | "webvtt" | "mov_text" | "ttml"
            )
        })
}

fn subtitle_output_format(format: &str) -> AppResult<(&'static str, &'static str, &'static str)> {
    match format.to_ascii_lowercase().as_str() {
        "vtt" | "webvtt" => Ok(("vtt", "webvtt", "webvtt")),
        "srt" | "subrip" => Ok(("srt", "srt", "srt")),
        "ass" | "ssa" => Ok(("ass", "ass", "ass")),
        _ => Err(AppError::ValidationError(format!(
            "Unsupported subtitle format: {format}"
        ))),
    }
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

async fn serve_attachment_file(path: &str) -> Response {
    match tokio::fs::File::open(path).await {
        Ok(file) => {
            let metadata = match file.metadata().await {
                Ok(metadata) => metadata,
                Err(error) => {
                    return subtitle_io_error_response(path, "Attachment file not found", error);
                }
            };
            let filename = std::path::Path::new(path)
                .file_name()
                .and_then(|v| v.to_str())
                .unwrap_or("attachment.bin");
            let filename = sanitize_attachment_filename(filename);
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
) -> AppResult<std::path::PathBuf> {
    let input = resolve_play_path(row)
        .ok_or_else(|| AppError::NotFound(format!("Item {} has no file path", row.id)))?;
    let filename = attachment_file_name(row, index);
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
    let output_path = dir.join(&filename);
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
            .map_err(|_| {
                AppError::InternalError("ffmpeg attachment extraction timed out after 60s".into())
            })??;
        if (dump || status.success()) && has_attachment_data(&temp_path).await? {
            tokio::fs::rename(&temp_path, &output_path).await?;
            temp_guard.disarm();
            return Ok(output_path);
        }
    }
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

async fn read_subtitle_payload(
    path: &str,
    requested_format: &str,
    window: SubtitleWindow,
) -> std::io::Result<(Vec<u8>, &'static str)> {
    const MAX_SUBTITLE_BYTES: u64 = 32 * 1024 * 1024;
    let metadata = tokio::fs::metadata(path).await?;
    if metadata.len() > MAX_SUBTITLE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "subtitle file exceeds the 32 MiB response limit",
        ));
    }
    let data = tokio::fs::read(path).await?;
    if data.len() as u64 > MAX_SUBTITLE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "subtitle file exceeds the 32 MiB response limit",
        ));
    }
    let path = path.to_string();
    let requested_format = requested_format.to_string();
    tokio::task::spawn_blocking(move || {
        let requested = requested_format.to_lowercase();
        let target_format = match requested.as_str() {
            "vtt" | "webvtt" => Some(emby_media::subtitle::SubtitleFormat::Vtt),
            "srt" | "subrip" => Some(emby_media::subtitle::SubtitleFormat::Srt),
            "ass" | "ssa" => Some(emby_media::subtitle::SubtitleFormat::Ass),
            _ => None,
        };
        let source_format = source_subtitle_ext(&path)
            .and_then(emby_media::subtitle::SubtitleFormat::from_extension);
        let (data, mime) = match (source_format, target_format) {
            (Some(from), Some(to)) if from != to => {
                let text = String::from_utf8(data)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
                let converted =
                    emby_media::subtitle::convert(&text, from, to).map_err(|error| {
                        std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string())
                    })?;
                (converted.into_bytes(), to.mime_type())
            }
            _ => (data, subtitle_mime(&requested_format)),
        };
        Ok((apply_subtitle_window(data, &requested_format, window), mime))
    })
    .await
    .map_err(std::io::Error::other)?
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
    let end_token = raw_end.trim_start().split_whitespace().next()?;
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

fn source_subtitle_ext(path: &str) -> Option<&'static str> {
    std::path::Path::new(path)
        .extension()
        .and_then(|v| v.to_str())
        .map(|v| v.to_ascii_lowercase())
        .as_deref()
        .map(|v| match v {
            "srt" | "subrip" => "srt",
            "vtt" | "webvtt" => "vtt",
            "ass" => "ass",
            "ssa" => "ssa",
            _ => "other",
        })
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
        "srt" | "vtt" | "webvtt" | "ass" | "ssa" | "sub" | "smi" | "ttml" => ext,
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
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let item_id = resolve_media_resource_id_cached(&state, &id)
        .await?
        .ok_or_else(|| AppError::ValidationError("Invalid item ID".into()))?;
    let row = emby_db::repo::items::get_by_id(&state.db, item_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Item {id} not found")))?;
    let (subtitle_bytes, format, language, is_forced, is_hearing_impaired) =
        decode_uploaded_subtitle(&body)?;
    let file_name = format!(
        "uploaded-{}.{format}",
        chrono::Utc::now().timestamp_millis()
    );
    let path = subtitle_storage_path(&state, &item_id.to_string(), &file_name).await?;
    tokio::fs::write(&path, &subtitle_bytes)
        .await
        .map_err(|e| {
            AppError::IoError(std::io::Error::new(
                e.kind(),
                format!("Cannot save subtitle: {e}"),
            ))
        })?;
    let next_index = match append_subtitle_stream(
        &state,
        item_id,
        &path,
        &file_name,
        &format,
        &language,
        is_forced,
        is_hearing_impaired,
    )
    .await
    {
        Ok(index) => index,
        Err(error) => {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(error);
        }
    };
    Ok(Json(json!({
        "Result": "Success",
        "ItemId": row.public_id.to_string(),
        "SubtitleStreamIndex": next_index,
        "Path": path.to_string_lossy(),
    })))
}

async fn delete_subtitle(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, media_source_id, index)): Path<(String, String, i32)>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    delete_subtitle_stream(&state, auth.user_id, &id, Some(&media_source_id), index).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_subtitle_by_index(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, index)): Path<(String, i32)>,
    Query(q): Query<SubtitleDeleteQuery>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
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

async fn delete_subtitle_by_index_post(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, index)): Path<(String, i32)>,
    Query(q): Query<SubtitleDeleteQuery>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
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
    let item_id = resolve_media_resource_id_cached(&state, &id)
        .await?
        .ok_or_else(|| AppError::PlainText {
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
    let selected_item_id = row.id;
    let path =
        subtitle_storage_path(&state, &selected_item_id.to_string(), &downloaded.file_name).await?;
    tokio::fs::write(&path, &downloaded.data)
        .await
        .map_err(|e| {
            AppError::IoError(std::io::Error::new(
                e.kind(),
                format!("Cannot save subtitle: {e}"),
            ))
        })?;

    let next_index = match append_subtitle_stream(
        &state,
        selected_item_id,
        &path,
        &downloaded.file_name,
        &downloaded.format,
        "und",
        q.is_forced.unwrap_or(false),
        q.is_hearing_impaired.unwrap_or(false),
    )
    .await
    {
        Ok(index) => index,
        Err(error) => {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(error);
        }
    };

    Ok(Json(json!({
        "Result": "Success",
        "ItemId": row.public_id.to_string(),
        "MediaSourceId": q.media_source_id.unwrap_or_else(|| row.public_id.to_string()),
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

#[allow(clippy::too_many_arguments)]
async fn append_subtitle_stream(
    state: &ApiState,
    item_id: Uuid,
    path: &std::path::Path,
    file_name: &str,
    format: &str,
    language: &str,
    is_forced: bool,
    is_hearing_impaired: bool,
) -> AppResult<i64> {
    let next_index = emby_db::repo::items::edit_media_streams(&state.db, item_id, |streams| {
        let next_index = streams
            .iter()
            .filter_map(|s| s.get("Index").and_then(|v| v.as_i64()))
            .max()
            .unwrap_or(-1)
            + 1;
        streams.push(json!({
            "Index": next_index,
            "Type": "Subtitle",
            "Codec": format,
            "DisplayTitle": file_name,
            "Path": path.to_string_lossy(),
            "IsExternal": true,
            "IsForced": is_forced,
            "IsHearingImpaired": is_hearing_impaired,
            "IsTextSubtitleStream": true,
            "Language": language,
        }));
        Ok(next_index)
    })
    .await?;
    state.invalidate_media_read_cache().await;
    Ok(next_index)
}

async fn delete_subtitle_stream(
    state: &ApiState,
    user_id: Uuid,
    id: &str,
    media_source_id: Option<&str>,
    index: i32,
) -> AppResult<()> {
    let item_id = resolve_media_resource_id_cached(state, id)
        .await?
        .ok_or_else(|| AppError::ValidationError("Invalid item ID".into()))?;
    let selected =
        require_item_media_source_access(state, user_id, item_id, media_source_id).await?;
    let delete_path = emby_db::repo::items::edit_media_streams(&state.db, selected.id, |streams| {
        let (position, path) =
            external_subtitle_path(streams, index).ok_or_else(|| AppError::PlainText {
                status: StatusCode::BAD_REQUEST,
                message: "Value cannot be null. (Parameter 'path')".into(),
            })?;
        streams.remove(position);
        Ok(path)
    })
    .await?;
    state.invalidate_media_read_cache().await;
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
    let item_id = resolve_media_resource_id_cached(&state, &id)
        .await?
        .ok_or_else(|| AppError::ValidationError("Invalid item ID".into()))?;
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
            if let Some(v) = q.is_forced {
                if r.get("IsForced").and_then(|v| v.as_bool()).unwrap_or(false) != v {
                    return false;
                }
            }
            if let Some(v) = q.is_hearing_impaired {
                if r.get("IsHearingImpaired")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                    != v
                {
                    return false;
                }
            }
            if let Some(v) = q.is_perfect_match {
                if r.get("IsPerfectMatch")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                    != v
                {
                    return false;
                }
            }
            true
        })
        .collect();

    Ok(Json(filtered))
}

fn subtitle_mime(format: &str) -> &'static str {
    match format.to_lowercase().as_str() {
        "srt" => "text/plain",
        "vtt" | "webvtt" => "text/vtt",
        "ass" | "ssa" => "text/x-ssa",
        "sub" => "text/plain",
        _ => "text/plain",
    }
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

async fn subtitle_storage_path(
    state: &ApiState,
    item_id: &str,
    file_name: &str,
) -> AppResult<std::path::PathBuf> {
    let safe_name = std::path::Path::new(file_name)
        .file_name()
        .and_then(|v| v.to_str())
        .map(sanitize_attachment_filename)
        .unwrap_or_else(|| "subtitle.srt".into());
    let dir = state.config.data_dir.join("subtitles").join(item_id);
    tokio::fs::create_dir_all(&dir).await.map_err(|e| {
        AppError::IoError(std::io::Error::new(
            e.kind(),
            format!("Cannot create subtitle directory: {e}"),
        ))
    })?;
    let path = dir.join(&safe_name);
    if !tokio::fs::try_exists(&path).await? {
        return Ok(path);
    }

    let safe_path = std::path::Path::new(&safe_name);
    let stem = safe_path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("subtitle");
    let suffix = Uuid::new_v4().simple();
    let unique_name = match safe_path.extension().and_then(|value| value.to_str()) {
        Some(extension) => format!("{stem}-{suffix}.{extension}"),
        None => format!("{stem}-{suffix}"),
    };
    Ok(dir.join(unique_name))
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
    async fn attachment_dump_requires_nonempty_data_and_cleans_up_on_early_exit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("font.ttf");
        assert!(!has_attachment_data(&path).await.unwrap());
        {
            let _guard = TempFileGuard::new(path.clone());
            std::fs::write(&path, []).unwrap();
            assert!(!has_attachment_data(&path).await.unwrap());
            std::fs::write(&path, b"font").unwrap();
            assert!(has_attachment_data(&path).await.unwrap());
        }
        assert!(!path.exists());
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
            },
        );
        let output = String::from_utf8(output).unwrap();

        assert!(!output.contains("before"));
        assert!(output.contains("00:00.410 --> 00:01.620"));
        // Emby retains a cue that starts inside the end window, even if it
        // finishes after the window boundary.
        assert!(output.contains("00:09.630 --> 00:13.140"));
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
        let (bytes, mime) =
            read_subtitle_payload(ass_path.to_str().unwrap(), "vtt", SubtitleWindow::default())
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
}
