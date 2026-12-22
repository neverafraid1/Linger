//! Background extraction for Emby's video preview thumbnail task.

use std::path::Path;
use std::sync::{
    Arc, Mutex as StdMutex,
    atomic::{AtomicI64, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use emby_core::state::{AppState, WsMessage};
use emby_db::{
    models::MediaItemRow,
    repo::{items, libraries, tasks},
};
use emby_media::bif::BifGenerateParams;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use tracing::{debug, warn};
use uuid::Uuid;

const VIDEO_ITEM_TYPES: [&str; 3] = ["Movie", "Episode", "Video"];
const PREVIEW_QUERY_PAGE_SIZE: i64 = 100;
const PROGRESS_UPDATE_MIN_INTERVAL: Duration = Duration::from_secs(1);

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

    let concurrency = state.analysis_gate.limit().clamp(1, 4);
    let processed = Arc::new(AtomicI64::new(0));
    let succeeded = Arc::new(AtomicI64::new(0));
    let failed = Arc::new(AtomicI64::new(0));
    let last_progress_sync = Arc::new(StdMutex::new((Instant::now(), 0.0_f32)));

    'libraries: for (library_id, mode, _count) in plans {
        let mut cursor: Option<(chrono::DateTime<chrono::Utc>, Uuid)> = None;
        loop {
            if *cancel_rx.borrow() {
                break 'libraries;
            }
            let page = items::list_library_video_items_after(
                &state.db,
                library_id,
                &VIDEO_ITEM_TYPES,
                cursor,
                PREVIEW_QUERY_PAGE_SIZE,
            )
            .await?;
            if page.is_empty() {
                break;
            }
            let page_len = page.len() as i64;
            cursor = page.last().map(|row| (row.date_created, row.id));
            let processed_ref = Arc::clone(&processed);
            let succeeded_ref = Arc::clone(&succeeded);
            let failed_ref = Arc::clone(&failed);
            let last_progress_ref = Arc::clone(&last_progress_sync);
            stream::iter(page)
                .for_each_concurrent(concurrency, |row| {
                    let cancel_rx = cancel_rx.clone();
                    let processed = Arc::clone(&processed_ref);
                    let succeeded = Arc::clone(&succeeded_ref);
                    let failed = Arc::clone(&failed_ref);
                    let last_progress_sync = Arc::clone(&last_progress_ref);
                    async move {
                        if *cancel_rx.borrow() {
                            return;
                        }
                        match extract_item_preview(state, &row, mode, Some(&cancel_rx)).await {
                            Ok(()) => {
                                succeeded.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(error) => {
                                failed.fetch_add(1, Ordering::Relaxed);
                                warn!(item_id = %row.id, "Video preview extraction failed: {error}");
                            }
                        }
                        let done = processed.fetch_add(1, Ordering::Relaxed) + 1;
                        let progress = (done as f32 * 100.0 / total as f32).min(100.0);
                        let should_sync = {
                            let mut guard = last_progress_sync
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            let (last_at, last_pct) = *guard;
                            if done >= total
                                || (progress - last_pct) >= 2.0
                                || last_at.elapsed() >= PROGRESS_UPDATE_MIN_INTERVAL
                            {
                                *guard = (Instant::now(), progress);
                                true
                            } else {
                                false
                            }
                        };
                        if should_sync
                            && let Err(error) =
                                tasks::set_progress_by_key(&state.db, task_key, progress).await
                        {
                            warn!(task_key = %task_key, %error, "Failed to update preview task progress");
                        }
                    }
                })
                .await;
            if page_len < PREVIEW_QUERY_PAGE_SIZE {
                break;
            }
        }
    }
    if *cancel_rx.borrow() {
        return Ok(());
    }
    let failed_count = failed.load(Ordering::Relaxed);
    let succeeded_count = succeeded.load(Ordering::Relaxed);
    if failed_count > 0 && succeeded_count == 0 {
        bail!("Video preview extraction failed for all {failed_count} attempted items");
    }
    tasks::set_progress_by_key(&state.db, task_key, 100.0).await?;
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
    cancel_rx: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<()> {
    let _run_permit = state
        .video_preview_semaphore
        .acquire()
        .await
        .map_err(|_| anyhow!("video preview worker is unavailable"))?;
    if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
        return Ok(());
    }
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
    let concurrency = state.analysis_gate.limit().clamp(1, 4);
    for ids in item_ids.chunks(256) {
        if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
            break;
        }
        let rows: Vec<MediaItemRow> = items::get_by_ids(&state.db, ids)
            .await?
            .into_iter()
            .filter(|row| {
                row.library_id == library_id
                    && !row.is_folder
                    && VIDEO_ITEM_TYPES
                        .iter()
                        .any(|item_type| row.r#type.eq_ignore_ascii_case(item_type))
            })
            .collect();
        stream::iter(rows)
            .for_each_concurrent(concurrency, |row| {
                let cancel_rx = cancel_rx.clone();
                async move {
                    if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
                        return;
                    }
                    if let Err(error) =
                        extract_item_preview(state, &row, mode, cancel_rx.as_ref()).await
                    {
                        warn!(item_id = %row.id, "Post-scan video preview extraction failed: {error}");
                    }
                }
            })
            .await;
    }
    Ok(())
}

async fn extract_item_preview(
    state: &AppState,
    row: &MediaItemRow,
    mode: PreviewMode,
    cancel_rx: Option<&tokio::sync::watch::Receiver<bool>>,
) -> Result<()> {
    let Some(input) = media_input(row) else {
        debug!(item_id = %row.id, "Skipping video preview extraction without a media path");
        return Ok(());
    };
    if mode == PreviewMode::ChapterMarkers && chapters_already_extracted(row) {
        return Ok(());
    }
    let is_remote =
        emby_media::strm::MediaSource::from_resolved_strm_target(input.clone()).is_remote();
    let (allow_remote_strm, remote_strm_interval_ms) = {
        let rt = state.runtime_config.read().await;
        (
            rt.enhancements.extract_remote_strm_media_info,
            rt.enhancements.remote_strm_probe_interval_ms,
        )
    };
    if is_remote && !allow_remote_strm {
        debug!(
            item_id = %row.id,
            "Skipping remote STRM preview extraction while remote STRM probing is disabled"
        );
        return Ok(());
    }
    if mode == PreviewMode::Bif
        && emby_media::bif::cached_bif_asset_for_item(&state.config.cache_dir, row.id, None)
            .await
            .is_some()
    {
        return Ok(());
    }

    // Acquire analysis concurrency gate BEFORE io_semaphore so waiting preview
    // workers do not monopolize foreground/scanner I/O permits.
    let analysis_permit = state.analysis_gate.acquire().await;
    if cancel_rx.is_some_and(|rx| *rx.borrow()) {
        return Ok(());
    }
    let permit = state
        .io_semaphore
        .acquire()
        .await
        .map_err(|_| anyhow!("media I/O limiter is unavailable"))?;
    if cancel_rx.is_some_and(|rx| *rx.borrow()) {
        return Ok(());
    }
    if is_remote {
        state
            .remote_strm_throttle
            .pace(remote_strm_interval_ms)
            .await;
    }
    let result = async {
        match mode {
            PreviewMode::Bif => emby_media::bif::ensure_bif_asset_for_item(BifGenerateParams {
                cache_dir: &state.config.cache_dir,
                ffmpeg_path: &state.config.ffmpeg_path,
                ffprobe_path: &state.config.ffprobe_path,
                item_id: row.id,
                media_input: &input,
                run_time_ticks: row.run_time_ticks,
                width_px: row.width,
                height_px: row.height,
                requested_width: None,
                cancel_rx,
            })
            .await
            .map(|_| ())
            .map_err(|error| anyhow!(error.to_string())),
            PreviewMode::ChapterMarkers => {
                extract_chapter_marker_images(state, row, &input, cancel_rx).await
            }
        }
    }
    .await;
    drop(permit);
    drop(analysis_permit);
    result
}

fn chapters_already_extracted(row: &MediaItemRow) -> bool {
    if row
        .extra_data
        .get("ChaptersProbedEmpty")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return true;
    }
    let Some(entries) = row.chapters.as_array() else {
        return false;
    };
    let mut chapter_count = 0usize;
    let mut chapter_with_tag_count = 0usize;
    for entry in entries {
        let is_chapter = entry
            .get("MarkerType")
            .and_then(Value::as_str)
            .map(|kind| kind.eq_ignore_ascii_case("Chapter"))
            .unwrap_or(true);
        if !is_chapter {
            continue;
        }
        chapter_count += 1;
        if entry
            .get("ImageTag")
            .and_then(Value::as_str)
            .is_some_and(|tag| !tag.trim().is_empty())
        {
            chapter_with_tag_count += 1;
        }
    }
    chapter_count > 0 && chapter_count == chapter_with_tag_count
}

async fn extract_chapter_marker_images(
    state: &AppState,
    row: &MediaItemRow,
    input: &str,
    cancel_rx: Option<&tokio::sync::watch::Receiver<bool>>,
) -> Result<()> {
    let chapters = emby_media::chapters::extract_chapter_images(
        &state.config.ffmpeg_path,
        Path::new(input),
        &state.config.ffprobe_path,
        &state.config.cache_dir,
        row.id,
        None,
        cancel_rx,
    )
    .await?;
    if cancel_rx.is_some_and(|rx| *rx.borrow()) {
        return Ok(());
    }
    if chapters.is_empty() {
        emby_db::repo::items::mark_chapters_probed_empty(&state.db, row.id).await?;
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
    // Preserve IntroStart/IntroEnd/CreditsStart skip markers while replacing ordinary chapters.
    if emby_db::repo::items::merge_chapter_images(&state.db, row.id, &chapters).await? {
        state.invalidate_media_read_cache().await;
        state.broadcast_ws(WsMessage {
            message_type: "LibraryChanged".into(),
            data: json!({
                "ItemsAdded": [],
                "ItemsRemoved": [],
                "ItemsUpdated": [row.public_id.to_string()],
                "FoldersAddedTo": [],
                "FoldersRemovedFrom": [],
                "IsEmpty": false,
            }),
            message_id: Uuid::new_v4().to_string(),
        });
    }
    Ok(())
}

fn media_input(row: &MediaItemRow) -> Option<String> {
    row.play_path().map(str::to_owned)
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
    fn preview_mode_matches_emby_library_options() {
        assert_eq!(preview_mode(&json!({})), None);
        assert_eq!(
            preview_mode(&json!({
                "EnableChapterImageExtraction": false,
                "ThumbnailImagesIntervalSeconds": 10
            })),
            None
        );
        assert_eq!(
            preview_mode(&json!({
                "EnableChapterImageExtraction": true,
                "ThumbnailImagesIntervalSeconds": 10
            })),
            Some(PreviewMode::Bif)
        );
        assert_eq!(
            preview_mode(&json!({
                "EnableChapterImageExtraction": true,
                "ThumbnailImagesIntervalSeconds": -1
            })),
            Some(PreviewMode::ChapterMarkers)
        );
    }
}
