use super::*;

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
pub(super) struct SubtitleDeleteQuery {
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

pub(super) async fn upload_subtitle(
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

pub(super) async fn delete_subtitle(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, media_source_id, index)): Path<(String, String, i32)>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    delete_subtitle_stream(&state, auth.user_id, &id, Some(&media_source_id), index).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn delete_subtitle_by_index(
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

pub(super) struct ManagedSubtitle<'a> {
    pub(super) data: &'a [u8],
    pub(super) display_title: &'a str,
    pub(super) format: &'a str,
    pub(super) language: &'a str,
    pub(super) is_forced: bool,
    pub(super) is_hearing_impaired: bool,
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
pub(super) async fn write_managed_subtitle(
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

pub(super) async fn save_managed_subtitle(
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

pub(super) fn external_subtitle_path(
    streams: &[Value],
    index: i32,
) -> Option<(usize, std::path::PathBuf)> {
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
