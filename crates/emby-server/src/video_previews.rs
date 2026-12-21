//! Background extraction for Emby's video preview thumbnail task.

use std::path::Path;

use anyhow::{Result, anyhow};
use emby_core::state::AppState;
use emby_db::{
    models::MediaItemRow,
    repo::{items, libraries, tasks},
};
use serde_json::{Value, json};
use tracing::{debug, warn};
use uuid::Uuid;

const VIDEO_ITEM_TYPES: [&str; 3] = ["Movie", "Episode", "Video"];
const PREVIEW_QUERY_PAGE_SIZE: i64 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewMode {
    Bif,
    ChapterMarkers,
}

/// Run the built-in `RefreshChapterImages` task for libraries that explicitly
/// opt into video preview extraction. This mirrors the native library-options
/// editor: ten-second previews produce BIF files; chapter-marker previews are
/// stored as individual chapter images.
pub async fn extract_video_preview_thumbnails(state: &AppState, task_key: &str) -> Result<()> {
    let _run_permit = state
        .video_preview_semaphore
        .acquire()
        .await
        .map_err(|_| anyhow!("video preview worker is unavailable"))?;
    let libraries = libraries::get_all(&state.db)
        .await?
        .into_iter()
        .filter_map(|library| preview_mode(&library.options).map(|mode| (library.id, mode)))
        .collect::<Vec<_>>();
    if libraries.is_empty() {
        tasks::set_progress_by_key(&state.db, task_key, 100.0).await?;
        return Ok(());
    }

    let mut plans = Vec::new();
    let mut total = 0i64;
    for (library_id, mode) in libraries {
        let count = items::query_items(
            &state.db,
            &items::ItemQuery {
                library_id: Some(library_id),
                item_types: Some(VIDEO_ITEM_TYPES.into_iter().map(str::to_owned).collect()),
                is_folder: Some(false),
                limit: Some(0),
                ..Default::default()
            },
        )
        .await?
        .total_count;
        total = total.saturating_add(count);
        plans.push((library_id, mode, count));
    }

    if total == 0 {
        tasks::set_progress_by_key(&state.db, task_key, 100.0).await?;
        return Ok(());
    }

    let (cancel_rx, _cancel_guard) = state.register_task_cancellation(task_key);
    if tasks::is_cancelling(&state.db, task_key).await? {
        return Ok(());
    }

    let mut processed = 0i64;
    'libraries: for (library_id, mode, count) in plans {
        let mut start_index = 0i64;
        while start_index < count {
            if *cancel_rx.borrow() {
                break 'libraries;
            }
            let page = items::query_items(
                &state.db,
                &items::ItemQuery {
                    library_id: Some(library_id),
                    item_types: Some(VIDEO_ITEM_TYPES.into_iter().map(str::to_owned).collect()),
                    is_folder: Some(false),
                    sort_by: Some("DateCreated".into()),
                    start_index,
                    limit: Some(PREVIEW_QUERY_PAGE_SIZE),
                    skip_total_count: true,
                    ..Default::default()
                },
            )
            .await?
            .items;
            if page.is_empty() {
                break;
            }
            start_index += page.len() as i64;
            for row in page {
                if *cancel_rx.borrow() {
                    break 'libraries;
                }
                if let Err(error) = extract_item_preview(state, &row, mode).await {
                    // A missing or temporarily inaccessible individual file
                    // must not discard the rest of a library's preview work.
                    warn!(item_id = %row.id, "Video preview extraction failed: {error}");
                }
                processed += 1;
                let progress = processed as f32 * 100.0 / total as f32;
                tasks::set_progress_by_key(&state.db, task_key, progress).await?;
            }
        }
    }
    Ok(())
}

/// Generate previews for just-discovered items when a library uses Emby's
/// "as a scheduled task and media added" mode. It intentionally does not
/// depend on metadata scraping: preview extraction is media work, not a
/// metadata-provider side effect.
pub async fn extract_new_video_previews(
    state: &AppState,
    library_id: Uuid,
    item_ids: &[Uuid],
) -> Result<()> {
    let _run_permit = state
        .video_preview_semaphore
        .acquire()
        .await
        .map_err(|_| anyhow!("video preview worker is unavailable"))?;
    let Some(library) = libraries::get_by_id(&state.db, library_id).await? else {
        return Ok(());
    };
    if !library
        .options
        .get("ExtractChapterImagesDuringLibraryScan")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Ok(());
    }
    let Some(mode) = preview_mode(&library.options) else {
        return Ok(());
    };
    for ids in item_ids.chunks(256) {
        for row in items::get_by_ids(&state.db, ids).await? {
            if row.library_id != library_id
                || row.is_folder
                || !VIDEO_ITEM_TYPES
                    .iter()
                    .any(|item_type| row.r#type.eq_ignore_ascii_case(item_type))
            {
                continue;
            }
            if let Err(error) = extract_item_preview(state, &row, mode).await {
                warn!(item_id = %row.id, "Post-scan video preview extraction failed: {error}");
            }
        }
    }
    Ok(())
}

async fn extract_item_preview(
    state: &AppState,
    row: &MediaItemRow,
    mode: PreviewMode,
) -> Result<()> {
    let permit = state
        .io_semaphore
        .acquire()
        .await
        .map_err(|_| anyhow!("media I/O limiter is unavailable"))?;
    let budget_permit = state
        .background_budget
        .acquire()
        .await
        .map_err(|_| anyhow!("background work budget is unavailable"))?;
    let result = async {
        match mode {
            PreviewMode::Bif => emby_api::bif::ensure_bif_asset(state, row, None)
                .await
                .map(|_| ())
                .map_err(|error| anyhow!(error.to_string())),
            PreviewMode::ChapterMarkers => extract_chapter_marker_images(state, row).await,
        }
    }
    .await;
    drop(budget_permit);
    drop(permit);
    result
}

async fn extract_chapter_marker_images(state: &AppState, row: &MediaItemRow) -> Result<()> {
    let Some(input) = media_input(row) else {
        debug!(item_id = %row.id, "Skipping preview image extraction without a media path");
        return Ok(());
    };
    let ffmpeg_path = state.ffmpeg_path().await;
    let ffprobe_path = state.ffprobe_path().await;
    let environment = state.ffmpeg_environment().await;
    let chapters = emby_media::chapters::extract_chapter_images(
        &ffmpeg_path,
        Path::new(&input),
        &ffprobe_path,
        &environment,
        &state.config.cache_dir,
        row.id,
        None,
    )
    .await?;
    if chapters.is_empty() {
        return Ok(());
    }
    let chapters = chapters
        .iter()
        .map(|chapter| {
            json!({
                "StartPositionTicks": chapter.start_position_ticks,
                "Name": chapter.title,
                "ImageTag": chapter.image_tag,
                "MarkerType": "Chapter",
                "ChapterIndex": chapter.index,
                "ImagePath": chapter.image_path.as_ref().map(|path| path.to_string_lossy().to_string()),
            })
        })
        .collect::<Vec<_>>();
    emby_db::repo::items::update_chapters(&state.db, row.id, &Value::Array(chapters)).await?;
    Ok(())
}

fn media_input(row: &MediaItemRow) -> Option<String> {
    row.extra_data
        .get("StrmTarget")
        .and_then(Value::as_str)
        .filter(|target| !target.is_empty())
        .map(str::to_owned)
        .or_else(|| row.path.clone())
}

fn preview_mode(options: &Value) -> Option<PreviewMode> {
    if !options
        .get("EnableChapterImageExtraction")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    match options
        .get("ThumbnailImagesIntervalSeconds")
        .and_then(Value::as_i64)
        .unwrap_or(-1)
    {
        10 => Some(PreviewMode::Bif),
        -1 => Some(PreviewMode::ChapterMarkers),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{PreviewMode, preview_mode};
    use serde_json::json;

    #[test]
    fn preview_modes_match_emby_library_option_values() {
        assert_eq!(preview_mode(&json!({})), None);
        assert_eq!(
            preview_mode(&json!({
                "EnableChapterImageExtraction": true,
                "ThumbnailImagesIntervalSeconds": 10,
            })),
            Some(PreviewMode::Bif)
        );
        assert_eq!(
            preview_mode(&json!({
                "EnableChapterImageExtraction": true,
                "ThumbnailImagesIntervalSeconds": -1,
            })),
            Some(PreviewMode::ChapterMarkers)
        );
        assert_eq!(
            preview_mode(&json!({
                "EnableChapterImageExtraction": true,
                "ThumbnailImagesIntervalSeconds": 30,
            })),
            None
        );
    }
}
