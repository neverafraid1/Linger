use super::*;

async fn lock_media_streams(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: i64,
) -> AppResult<Vec<JsonValue>> {
    // A probe never changes a version key. NO KEY UPDATE serializes stream
    // edits while allowing ownership checks on a concurrently promoted sibling.
    let streams = sqlx::query_scalar::<_, JsonValue>(
        "SELECT media_streams FROM media_versions WHERE id = $1 FOR NO KEY UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Item {id} not found")))?;
    Ok(match streams {
        JsonValue::Array(streams) => streams,
        _ => Vec::new(),
    })
}

/// Probes retain even legacy path-only tracks. This broader preservation
/// rule must never be used to authorize a scanner deletion.
fn is_external_subtitle(stream: &JsonValue) -> bool {
    stream
        .get("Type")
        .and_then(JsonValue::as_str)
        .is_some_and(|kind| kind.eq_ignore_ascii_case("Subtitle"))
        && (stream.get("IsExternal").and_then(JsonValue::as_bool) == Some(true)
            || stream
                .get("Path")
                .and_then(JsonValue::as_str)
                .is_some_and(|s| !s.is_empty()))
}

pub(in crate::repo::items) fn merge_external_subtitles(
    probed: &JsonValue,
    existing: Vec<JsonValue>,
) -> JsonValue {
    let mut streams = probed.as_array().cloned().unwrap_or_default();
    let mut paths: std::collections::HashSet<_> = streams
        .iter()
        .filter_map(|s| s.get("Path")?.as_str().map(str::to_owned))
        .collect();
    let mut indices: std::collections::HashSet<_> = streams
        .iter()
        .filter_map(|s| s.get("Index")?.as_i64())
        .collect();
    let mut next = indices.iter().copied().max().unwrap_or(-1) + 1;
    for mut subtitle in existing.into_iter().filter(is_external_subtitle) {
        if let Some(path) = subtitle.get("Path").and_then(JsonValue::as_str)
            && !paths.insert(path.to_owned())
        {
            continue;
        }
        // Preserve a client-visible subtitle index unless the new probe uses it.
        if !subtitle
            .get("Index")
            .and_then(JsonValue::as_i64)
            .is_some_and(|index| indices.insert(index))
        {
            while !indices.insert(next) {
                next += 1;
            }
            subtitle["Index"] = JsonValue::from(next);
            next += 1;
        }
        streams.push(subtitle);
    }
    JsonValue::Array(streams)
}

pub(in crate::repo::items) fn sync_source_streams(sources: &mut JsonValue, streams: &JsonValue) {
    if let Some(sources) = sources.as_array_mut() {
        for source in sources.iter_mut().filter_map(JsonValue::as_object_mut) {
            source.insert("MediaStreams".into(), streams.clone());
        }
    }
}

fn is_managed_subtitle_stream(stream: &JsonValue, managed_subtitles_dir: Option<&Path>) -> bool {
    if stream.get("LinlangManaged").and_then(JsonValue::as_bool) == Some(true) {
        return true;
    }
    let Some(path) = stream
        .get("Path")
        .and_then(JsonValue::as_str)
        .map(Path::new)
    else {
        return false;
    };
    match managed_subtitles_dir {
        Some(dir) => path.starts_with(dir),
        // Legacy callers without a configured data directory must conservatively
        // preserve potential uploads under any subtitles directory.
        None => path.ancestors().any(|parent| parent.ends_with("subtitles")),
    }
}

fn is_scanner_subtitle_stream(stream: &JsonValue, managed_subtitles_dir: Option<&Path>) -> bool {
    stream.get("Type").and_then(JsonValue::as_str) == Some("Subtitle")
        && stream.get("IsExternal").and_then(JsonValue::as_bool) == Some(true)
        && !is_managed_subtitle_stream(stream, managed_subtitles_dir)
}

/// Compare the batch projection before taking a lock, then check the current
/// row again under FOR UPDATE. Uploads and probes can occur between the two.
fn existing_external_subtitles_differ(
    existing: &[JsonValue],
    desired: &[JsonValue],
    managed_subtitles_dir: Option<&Path>,
) -> bool {
    let scanner_owned =
        |stream: &JsonValue| is_scanner_subtitle_stream(stream, managed_subtitles_dir);
    let mut missing: HashSet<_> = desired
        .iter()
        .filter(|stream| scanner_owned(stream))
        .filter_map(|stream| stream.get("Path")?.as_str())
        .collect();
    let mut siblings = existing.iter().filter(|stream| scanner_owned(stream));
    if missing.is_empty() {
        return siblings.next().is_some();
    }

    // A sibling may have inherited an index now occupied by a managed or
    // embedded stream. Only the sibling may be reassigned on this scan.
    let mut reserved: HashSet<_> = existing
        .iter()
        .filter(|stream| !scanner_owned(stream))
        .filter_map(|stream| stream.get("Index")?.as_i64())
        .collect();
    for stream in siblings {
        let (Some(path), Some(index)) = (stream["Path"].as_str(), stream["Index"].as_i64()) else {
            return true;
        };
        if !missing.remove(path) || !reserved.insert(index) {
            return true;
        }
    }
    !missing.is_empty()
}

pub(super) fn reconcile_external_subtitle_streams(
    existing: &[JsonValue],
    desired: &[JsonValue],
    managed_subtitles_dir: Option<&Path>,
) -> Option<Vec<JsonValue>> {
    if !existing_external_subtitles_differ(existing, desired, managed_subtitles_dir) {
        return None;
    }

    let mut result = Vec::with_capacity(existing.len());
    let mut previous_indices = HashMap::new();
    for stream in existing {
        if !is_scanner_subtitle_stream(stream, managed_subtitles_dir) {
            result.push(stream.clone());
            continue;
        }
        if let (Some(path), Some(index)) = (stream["Path"].as_str(), stream["Index"].as_i64()) {
            previous_indices.insert(path, index);
        }
    }

    // Reserve embedded and managed indices first, then stable sibling indices.
    let mut used: HashSet<_> = result.iter().filter_map(|s| s["Index"].as_i64()).collect();
    let mut seen = HashSet::new();
    let mut pending = Vec::new();
    for stream in desired
        .iter()
        .filter(|stream| is_scanner_subtitle_stream(stream, managed_subtitles_dir))
    {
        let Some(path) = stream["Path"].as_str().filter(|path| seen.insert(*path)) else {
            continue;
        };
        let Some(index) = previous_indices
            .get(path)
            .copied()
            .filter(|index| used.insert(*index))
        else {
            pending.push(stream.clone());
            continue;
        };
        let mut updated = stream.clone();
        updated["Index"] = JsonValue::from(index);
        result.push(updated);
    }

    let mut next = used.iter().copied().max().unwrap_or(-1);
    for mut stream in pending {
        loop {
            next = next.checked_add(1).unwrap_or(0);
            if used.insert(next) {
                break;
            }
        }
        stream["Index"] = JsonValue::from(next);
        result.push(stream);
    }
    Some(result)
}

impl super::super::ScannerMediaItemRow {
    /// Sync sibling subtitles only when their paths or indices need reconciliation.
    pub async fn sync_external_subtitles(
        &self,
        pool: &PgPool,
        desired: &[JsonValue],
        managed_subtitles_dir: &Path,
    ) -> AppResult<bool> {
        let existing = self
            .media_streams
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let dir = Some(managed_subtitles_dir);
        if !existing_external_subtitles_differ(existing, desired, dir) {
            return Ok(false);
        }
        sync_scanner_subtitles(pool, self.id, desired, dir).await
    }
}

/// Compatibility entry point for callers without a scanner projection.
pub async fn sync_external_subtitles(
    pool: &PgPool,
    version_id: i64,
    desired: &[JsonValue],
) -> AppResult<bool> {
    sync_scanner_subtitles(pool, version_id, desired, None).await
}

async fn sync_scanner_subtitles(
    pool: &PgPool,
    version_id: i64,
    desired: &[JsonValue],
    managed_subtitles_dir: Option<&Path>,
) -> AppResult<bool> {
    let mut tx = pool.begin().await?;
    let Some((mut sources, streams)): Option<(JsonValue, JsonValue)> = sqlx::query_as(
        "SELECT media_sources, media_streams FROM media_versions WHERE id = $1 FOR UPDATE",
    )
    .bind(version_id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        tx.commit().await?;
        return Ok(false);
    };
    let existing = match streams {
        JsonValue::Array(arr) => arr,
        _ => Vec::new(),
    };
    let Some(updated_streams) =
        reconcile_external_subtitle_streams(&existing, desired, managed_subtitles_dir)
    else {
        tx.commit().await?;
        return Ok(false);
    };
    let streams_json = JsonValue::Array(updated_streams);
    sync_source_streams(&mut sources, &streams_json);
    sqlx::query(
        "UPDATE media_versions SET media_sources = $2, media_streams = $3, date_modified = NOW() WHERE id = $1",
    )
    .bind(version_id)
    .bind(&sources)
    .bind(&streams_json)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
pub async fn update_media_info(
    pool: &PgPool,
    id: i64,
    media_sources: &JsonValue,
    media_streams: &JsonValue,
    video_codec: Option<&str>,
    audio_codec: Option<&str>,
    width: Option<i32>,
    height: Option<i32>,
    average_frame_rate: Option<f32>,
    container: Option<&str>,
    size: Option<i64>,
    run_time_ticks: Option<i64>,
) -> AppResult<()> {
    // A successful probe can only promote this row. Clearing a runtime can
    // instead promote any sibling, which must be locked before the entity.
    let mut tx = if run_time_ticks.is_some() {
        pool.begin().await?
    } else {
        begin_version_change(pool, &[id]).await?
    };
    let existing = lock_media_streams(&mut tx, id).await?;
    let merged = merge_external_subtitles(media_streams, existing);
    let mut sources = media_sources.clone();
    if merged != *media_streams {
        sync_source_streams(&mut sources, &merged);
    }
    sqlx::query(
        r#"UPDATE media_versions SET
               media_sources=$2, media_streams=$3,
               video_codec=$4, audio_codec=$5,
               width=$6, height=$7, average_frame_rate=$8,
               container=$9, size=$10, run_time_ticks=$11,
               date_modified=NOW()
           WHERE id=$1"#,
    )
    .bind(id)
    .bind(&sources)
    .bind(&merged)
    .bind(video_codec)
    .bind(audio_codec)
    .bind(width)
    .bind(height)
    .bind(average_frame_rate)
    .bind(container)
    .bind(size)
    .bind(run_time_ticks)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Persist probed technical metadata into `media_versions`, preserving any
/// existing external subtitle streams (scanner sidecars or user uploads) so
/// probing never wipes them out.
pub async fn persist_probed_media(
    pool: &PgPool,
    id: i64,
    fields: &emby_core::media_info::ProbedMediaFields,
) -> AppResult<()> {
    update_media_info(
        pool,
        id,
        &fields.media_sources,
        &fields.media_streams,
        fields.video_codec.as_deref(),
        fields.audio_codec.as_deref(),
        fields.width,
        fields.height,
        fields.frame_rate,
        fields.container.as_deref(),
        fields.size,
        fields.run_time_ticks,
    )
    .await
}

pub(super) fn strip_chapter_image_fields(chapters: JsonValue) -> JsonValue {
    let JsonValue::Array(mut entries) = chapters else {
        return JsonValue::Array(Vec::new());
    };
    for entry in &mut entries {
        if is_skip_marker_entry(entry) {
            continue;
        }
        if let Some(obj) = entry.as_object_mut() {
            obj.remove("ImageTag");
            obj.remove("ImagePath");
        }
    }
    JsonValue::Array(entries)
}

/// Clear stored technical media info on a physical version (e.g. when a local
/// media file is replaced in-place with a different file size) so subsequent
/// scan or on-demand playback re-probes fresh codecs, dimensions, and streams.
pub async fn invalidate_media_info_for_version(pool: &PgPool, id: i64) -> AppResult<()> {
    replace_media_content(pool, id, None).await
}

/// Replace the target and invalidate facts about the old asset in one write.
/// A failed update leaves the old target in place for the next scan to retry.
pub async fn replace_media_content(
    pool: &PgPool,
    id: i64,
    new_target: Option<&str>,
) -> AppResult<()> {
    let mut tx = begin_version_change(pool, &[id]).await?;
    let (raw_streams, raw_chapters): (JsonValue, JsonValue) = sqlx::query_as(
        "SELECT media_streams, chapters FROM media_versions WHERE id = $1 FOR NO KEY UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Item {id} not found")))?;
    let mut streams = match raw_streams {
        JsonValue::Array(streams) => streams,
        _ => Vec::new(),
    };
    streams.retain(is_external_subtitle);
    let chapters = strip_chapter_image_fields(raw_chapters);
    sqlx::query(
        r#"UPDATE media_versions SET
               media_sources = '[]'::jsonb,
               media_streams = $2,
               chapters = $3,
               strm_target = COALESCE($4, strm_target),
               video_codec = NULL,
               audio_codec = NULL,
               width = NULL,
               height = NULL,
               average_frame_rate = NULL,
               container = NULL,
               size = NULL,
               run_time_ticks = NULL,
               extra_data = COALESCE(extra_data, '{}'::jsonb) - 'ChaptersProbedEmpty',
               date_modified = NOW()
           WHERE id = $1"#,
    )
    .bind(id)
    .bind(JsonValue::Array(streams))
    .bind(chapters)
    .bind(new_target)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// A signed URL refresh changes only the typed target. Source JSON is a
/// probe snapshot, never the authority for a STRM item's current path.
pub async fn update_strm_target(pool: &PgPool, id: i64, strm_target: &str) -> AppResult<()> {
    let result = sqlx::query(
        "UPDATE media_versions SET strm_target = $2, date_modified = NOW() WHERE id = $1",
    )
    .bind(id)
    .bind(strm_target)
    .execute(pool)
    .await?;
    if result.rows_affected() == 0 {
        return Err(AppError::NotFound(format!("Item {id} not found")));
    }
    Ok(())
}
