use super::*;

pub(super) fn extract_skip_marker_ticks(
    chapters: &JsonValue,
) -> (Option<i64>, Option<i64>, Option<i64>) {
    let Some(entries) = chapters.as_array() else {
        return (None, None, None);
    };
    let mut intro_start: Option<i64> = None;
    let mut intro_end: Option<i64> = None;
    let mut credits_start: Option<i64> = None;
    for entry in entries {
        let Some(marker_type) = entry.get("MarkerType").and_then(JsonValue::as_str) else {
            continue;
        };
        let ticks = entry.get("StartPositionTicks").and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        });
        let Some(ticks) = ticks.filter(|t| *t >= 0) else {
            continue;
        };
        if marker_type.eq_ignore_ascii_case("IntroStart") {
            intro_start = Some(intro_start.map_or(ticks, |cur| cur.min(ticks)));
        } else if marker_type.eq_ignore_ascii_case("IntroEnd") {
            intro_end = Some(intro_end.map_or(ticks, |cur| cur.min(ticks)));
        } else if marker_type.eq_ignore_ascii_case("CreditsStart") {
            credits_start = Some(credits_start.map_or(ticks, |cur| cur.min(ticks)));
        }
    }
    (intro_start, intro_end, credits_start)
}

/// Replace chapter/marker information already extracted by another trusted
/// media server. This deliberately updates the physical version rather than
/// shared work metadata because chapter offsets may differ between versions,
/// while keeping typed skip-marker columns synchronized for indexed lookups.
pub async fn update_chapters(pool: &PgPool, id: i64, chapters: &JsonValue) -> AppResult<()> {
    write_chapters(pool, id, chapters, extract_skip_marker_ticks(chapters)).await
}

async fn write_chapters<'e, E>(
    executor: E,
    id: i64,
    chapters: &JsonValue,
    (intro_start, intro_end, credits_start): (Option<i64>, Option<i64>, Option<i64>),
) -> AppResult<()>
where
    E: sqlx::Executor<'e, Database = Postgres>,
{
    sqlx::query(
        r#"UPDATE media_versions
           SET chapters = $2,
               intro_start_ticks = $3,
               intro_end_ticks = $4,
               credits_start_ticks = $5,
               date_modified = NOW()
           WHERE id = $1"#,
    )
    .bind(id)
    .bind(chapters)
    .bind(intro_start)
    .bind(intro_end)
    .bind(credits_start)
    .execute(executor)
    .await?;
    Ok(())
}

pub(super) fn is_skip_marker_entry(entry: &JsonValue) -> bool {
    entry
        .get("MarkerType")
        .and_then(JsonValue::as_str)
        .is_some_and(|marker_type| {
            marker_type.eq_ignore_ascii_case("IntroStart")
                || marker_type.eq_ignore_ascii_case("IntroEnd")
                || marker_type.eq_ignore_ascii_case("CreditsStart")
        })
}

fn normalize_chapter_entries(entries: &mut [JsonValue]) {
    entries.sort_by_key(|entry| {
        entry
            .get("StartPositionTicks")
            .and_then(JsonValue::as_i64)
            .unwrap_or(0)
    });
    for (index, entry) in entries.iter_mut().enumerate() {
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("ChapterIndex".into(), serde_json::json!(index as i32));
        }
    }
}

/// Atomically replace ordinary `Chapter` entries (including `ImagePath`) on a
/// physical version while preserving existing `IntroStart` / `IntroEnd` /
/// `CreditsStart` skip markers.
pub async fn merge_chapter_images(
    pool: &PgPool,
    id: i64,
    chapter_entries: &[JsonValue],
) -> AppResult<bool> {
    let mut tx = pool.begin().await?;
    let Some(existing_chapters) = sqlx::query_scalar::<_, JsonValue>(
        "SELECT chapters FROM media_versions WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        tx.rollback().await?;
        return Ok(false);
    };

    let mut merged: Vec<JsonValue> = existing_chapters
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(is_skip_marker_entry)
        .collect();
    merged.extend(chapter_entries.iter().cloned());
    normalize_chapter_entries(&mut merged);

    sqlx::query(
        r#"UPDATE media_versions
           SET chapters = $2,
               extra_data = COALESCE(extra_data, '{}'::jsonb) - 'ChaptersProbedEmpty',
               date_modified = NOW()
           WHERE id = $1"#,
    )
    .bind(id)
    .bind(JsonValue::Array(merged))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Record that chapter extraction already ran for this physical version and
/// found no embedded chapters, so scheduled preview sweeps do not repeatedly
/// spawn FFmpeg on chapterless videos until the file itself changes.
pub async fn mark_chapters_probed_empty(pool: &PgPool, id: i64) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE media_versions
           SET extra_data = COALESCE(extra_data, '{}'::jsonb) || '{"ChaptersProbedEmpty": true}'::jsonb,
               date_modified = NOW()
           WHERE id = $1"#,
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Atomically merge detected intro/credits markers into `media_versions.chapters`
/// and `media_versions.extra_data` without dropping `ImagePath` or other
/// chapter fields, and without copying entity-level `extra_data` into
/// `media_versions.extra_data`.
pub async fn merge_intro_markers(
    pool: &PgPool,
    id: i64,
    intro: Option<(i64, i64)>,
    credits_start: Option<i64>,
) -> AppResult<bool> {
    let valid_intro = intro.filter(|(start, end)| end > start);
    if valid_intro.is_none() && credits_start.is_none() {
        return Ok(false);
    }

    let mut tx = pool.begin().await?;
    let Some(existing_chapters) = sqlx::query_scalar::<_, JsonValue>(
        "SELECT chapters FROM media_versions WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        tx.rollback().await?;
        return Ok(false);
    };

    let mut chapters: Vec<JsonValue> = if existing_chapters.is_null() {
        Vec::new()
    } else if let Some(array) = existing_chapters.as_array() {
        array
            .iter()
            .filter(|entry| !is_skip_marker_entry(entry))
            .cloned()
            .collect()
    } else {
        tx.rollback().await?;
        return Err(emby_core::error::AppError::InternalError(format!(
            "Corrupt chapters JSONB for item {id}; aborting marker update"
        )));
    };

    let (intro_start, intro_end) = match valid_intro {
        Some((start, end)) => {
            chapters.push(serde_json::json!({
                "StartPositionTicks": start,
                "Name": "IntroStart",
                "MarkerType": "IntroStart",
            }));
            chapters.push(serde_json::json!({
                "StartPositionTicks": end,
                "Name": "IntroEnd",
                "MarkerType": "IntroEnd",
            }));
            (Some(start), Some(end))
        }
        None => (None, None),
    };
    if let Some(start) = credits_start {
        chapters.push(serde_json::json!({
            "StartPositionTicks": start,
            "Name": "CreditsStart",
            "MarkerType": "CreditsStart",
        }));
    }
    normalize_chapter_entries(&mut chapters);

    write_chapters(
        &mut *tx,
        id,
        &JsonValue::Array(chapters),
        (intro_start, intro_end, credits_start),
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}
