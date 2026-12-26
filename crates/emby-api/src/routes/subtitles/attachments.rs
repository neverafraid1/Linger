use super::*;

pub(super) async fn get_attachment_stream(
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

pub(super) async fn serve_attachment_file(path: &str, filename: &str) -> Response {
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

pub(super) async fn extract_attachment_to_cache(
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
    cached_extraction(
        state,
        row,
        "attachments",
        attachment_cache_name(index, filename),
        format!("attachment:{}:{index}", row.id),
        async |input, temp_path| {
            // FFmpeg dumps attachments while opening the input. With no normal
            // output specified it can then exit nonzero despite a complete dump.
            for dump in [true, false] {
                let mut command = extraction_command(state);
                if dump {
                    command
                        .arg(format!("-dump_attachment:{index}"))
                        .arg(temp_path)
                        .args(["-i", input]);
                } else {
                    command
                        .args(["-i", input, "-map", &format!("0:{index}"), "-c", "copy"])
                        .arg(temp_path);
                }
                command.stderr(std::process::Stdio::null());
                let status =
                    tokio::time::timeout(std::time::Duration::from_secs(60), command.status())
                        .await
                        .map_err(|_| {
                            AppError::GatewayTimeout("提取内嵌附件超时（60 秒）".into())
                        })??;
                if (dump || status.success()) && has_attachment_data(temp_path).await? {
                    return Ok(());
                }
            }
            Err(AppError::NotFound(
                "Attachment stream could not be extracted".into(),
            ))
        },
    )
    .await
}

pub(super) async fn has_attachment_data(path: &std::path::Path) -> std::io::Result<bool> {
    match tokio::fs::metadata(path).await {
        Ok(metadata) => Ok(metadata.is_file() && metadata.len() > 0),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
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

pub(super) fn attachment_cache_name(index: i32, filename: &str) -> String {
    format!("{index}_{filename}")
}

pub(super) fn sanitize_attachment_filename(name: &str) -> String {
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
