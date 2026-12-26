use super::*;

pub(super) async fn resolve_subtitle_path(
    state: &ApiState,
    row: &emby_db::models::MediaItemRow,
    source: Option<&Value>,
    index: i32,
    requested_format: &str,
) -> AppResult<String> {
    let streams = source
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

pub(super) async fn extract_embedded_subtitle_to_cache(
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
    cached_extraction(
        state,
        row,
        "subtitles",
        format!("embedded-{index}.{extension}"),
        format!("subtitle:{}:{}:{}", row.id, index, extension),
        async |input, temp_path| {
            let map = format!("0:{index}");
            let mut command = extraction_command(state);
            command
                .args(["-i", input, "-map", &map, "-c:s", encoder, "-f", muxer])
                .arg(temp_path)
                .stderr(std::process::Stdio::piped());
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
            match (tokio::fs::metadata(temp_path).await?.len(), extension) {
                (0, "vtt") => tokio::fs::write(temp_path, b"WEBVTT\n\n").await?,
                (0, _) => {
                    return Err(AppError::TranscodeError(
                        "Embedded subtitle extraction produced no data".into(),
                    ));
                }
                _ => {}
            }
            Ok(())
        },
    )
    .await
}

pub(super) fn is_text_subtitle_stream(stream: &Value) -> bool {
    stream
        .get("Codec")
        .and_then(Value::as_str)
        .and_then(embedded_delivery_extension)
        .is_some()
}

pub(super) fn subtitle_output_format(
    format: &str,
) -> AppResult<(&'static str, &'static str, &'static str)> {
    SubtitleFormat::from_extension(format)
        .map(SubtitleFormat::ffmpeg_output)
        .ok_or_else(|| AppError::ValidationError(format!("Unsupported subtitle format: {format}")))
}

pub(super) fn subtitle_io_error_response(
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

pub(super) fn extraction_command(state: &ApiState) -> tokio::process::Command {
    let mut command = media_command(&state.config.ffmpeg_path);
    command
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y"])
        .stdout(std::process::Stdio::null());
    command
}

pub(super) async fn cached_extraction(
    state: &ApiState,
    row: &emby_db::models::MediaItemRow,
    folder: &str,
    filename: String,
    lock_key: String,
    extract: impl AsyncFnOnce(&str, &std::path::Path) -> AppResult<()>,
) -> AppResult<PathBuf> {
    let subtitle = folder == "subtitles";
    let input = row
        .play_path()
        .ok_or_else(|| AppError::NotFound(format!("Item {} has no file path", row.id)))?;
    if emby_media::strm::is_remote_target(input) {
        let kind = if subtitle {
            "Embedded subtitle"
        } else {
            "Attachment"
        };
        return Err(AppError::NotFound(format!(
            "{kind} extraction is not supported for remote media streams"
        )));
    }
    let dir = state.config.cache_dir.join(folder).join(row.id.to_string());
    let output_path = dir.join(filename);
    let cache_lock = state.media_extraction_lock(lock_key);
    let _cache_lock_guard = cache_lock.lock().await;
    match tokio::fs::metadata(&output_path).await {
        Ok(metadata) if metadata.len() > 0 => return Ok(output_path),
        Ok(_) => {
            let _ = tokio::fs::remove_file(&output_path).await;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(AppError::IoError(error)),
    }

    if subtitle
        && crate::routes::media_info::is_managed_subtitle_path(state, row.library_id, input).await
    {
        return Err(AppError::NotFound(
            "Embedded subtitle extraction is disabled for CloudDrive2 and 302 direct-link mounts"
                .into(),
        ));
    }
    tokio::fs::create_dir_all(&dir).await?;
    if subtitle && !tokio::fs::try_exists(input).await? {
        return Err(AppError::NotFound("Subtitle source file not found".into()));
    }
    let _permit = state.acquire_media_extraction_permit().await?;
    let extension = output_path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("bin");
    let temp_path = dir.join(format!(".extract-{}.{extension}", Uuid::new_v4().simple()));
    let mut guard = TempFileGuard::new(temp_path.clone());
    if let Err(error) = extract(input, &temp_path).await {
        guard.remove_now().await;
        return Err(error);
    }
    tokio::fs::rename(&temp_path, &output_path).await?;
    guard.disarm();
    Ok(output_path)
}
