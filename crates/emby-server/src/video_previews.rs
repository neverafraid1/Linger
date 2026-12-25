//! Background extraction for Emby's video preview thumbnail task.

use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI64, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use emby_core::concurrency::{lock_unpoisoned, until_cancelled};
use emby_core::state::AppState;
use emby_db::{
    models::MediaItemRow,
    repo::{items, libraries, tasks},
};
use emby_media::bif::BifGenerateParams;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use tracing::{debug, warn};

use crate::mount_guard::library_option_bool;
use crate::workers::{MAX_LIBRARY_CHANGED_ITEM_IDS, ProgressThrottle, broadcast_library_changed};

const VIDEO_ITEM_TYPES: [&str; 3] = ["Movie", "Episode", "Video"];
const PREVIEW_QUERY_PAGE_SIZE: i64 = 100;
const CHAPTER_CACHE_FLUSH_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewMode {
    Bif,
    ChapterMarkers,
}

struct ChapterFlushState {
    updated_ids: Vec<String>,
    overflowed: bool,
    dirty: bool,
    last_flush: Instant,
}

struct ChapterFlushAccumulator {
    library_id: i64,
    inner: Mutex<ChapterFlushState>,
}

impl ChapterFlushAccumulator {
    fn new(library_id: i64) -> Self {
        Self {
            library_id,
            inner: Mutex::new(ChapterFlushState {
                updated_ids: Vec::new(),
                overflowed: false,
                dirty: false,
                last_flush: Instant::now(),
            }),
        }
    }

    fn record_and_take_if_due(&self, item_id: i64) -> Option<Vec<String>> {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.dirty = true;
        if !guard.overflowed {
            if guard.updated_ids.len() < MAX_LIBRARY_CHANGED_ITEM_IDS {
                guard.updated_ids.push(item_id.to_string());
            } else {
                guard.updated_ids.clear();
                guard.overflowed = true;
            }
        }
        if guard.last_flush.elapsed() >= CHAPTER_CACHE_FLUSH_INTERVAL {
            guard.dirty = false;
            guard.overflowed = false;
            guard.last_flush = Instant::now();
            Some(std::mem::take(&mut guard.updated_ids))
        } else {
            None
        }
    }

    async fn flush_remaining(&self, state: &AppState) {
        let pending = {
            let mut guard = lock_unpoisoned(&self.inner);
            if !guard.dirty {
                None
            } else {
                guard.dirty = false;
                guard.overflowed = false;
                guard.last_flush = Instant::now();
                Some(std::mem::take(&mut guard.updated_ids))
            }
        };
        if let Some(updated_ids) = pending {
            flush_chapter_cache_and_broadcast(state, self.library_id, &updated_ids).await;
        }
    }
}

async fn flush_chapter_cache_and_broadcast(
    state: &AppState,
    library_id: i64,
    updated_ids: &[String],
) {
    state.invalidate_media_read_cache().await;
    broadcast_library_changed(state, &[], &[], updated_ids, &[library_id.to_string()]);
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
        .filter(|library| !library.is_virtual())
        .filter_map(|library| preview_mode(&library.options).map(|mode| (library.id, mode)))
        .collect::<Vec<_>>();
    if libraries.is_empty() {
        tasks::set_progress_by_key(&state.db, task_key, 100.0).await?;
        return Ok(());
    }

    let mut total = 0i64;
    for &(library_id, _) in &libraries {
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
    let progress_throttle = ProgressThrottle::new();

    for (library_id, mode) in libraries {
        let chapter_flush = ChapterFlushAccumulator::new(library_id);
        let mut cursor: Option<(chrono::DateTime<chrono::Utc>, i64)> = None;
        let mut loop_error: Option<anyhow::Error> = None;
        loop {
            if *cancel_rx.borrow() {
                break;
            }
            let page = match items::list_library_video_items_after(
                &state.db,
                library_id,
                &VIDEO_ITEM_TYPES,
                cursor,
                PREVIEW_QUERY_PAGE_SIZE,
            )
            .await
            {
                Ok(page) => page,
                Err(error) => {
                    loop_error = Some(error.into());
                    break;
                }
            };
            if page.is_empty() {
                break;
            }
            let page_len = page.len() as i64;
            cursor = page.last().map(|row| (row.date_created, row.id));
            let processed_ref = Arc::clone(&processed);
            let succeeded_ref = Arc::clone(&succeeded);
            let failed_ref = Arc::clone(&failed);
            let chapter_flush_ref = &chapter_flush;
            stream::iter(page)
                .for_each_concurrent(concurrency, |row| {
                    let cancel_rx = cancel_rx.clone();
                    let processed = Arc::clone(&processed_ref);
                    let succeeded = Arc::clone(&succeeded_ref);
                    let failed = Arc::clone(&failed_ref);
                    let progress_throttle = &progress_throttle;
                    async move {
                        if *cancel_rx.borrow() {
                            return;
                        }
                        match extract_item_preview(state, &row, mode, Some(&cancel_rx)).await {
                            Ok(chapters_changed) => {
                                succeeded.fetch_add(1, Ordering::Relaxed);
                                if chapters_changed
                                    && let Some(due_ids) =
                                        chapter_flush_ref.record_and_take_if_due(row.id)
                                {
                                    flush_chapter_cache_and_broadcast(state, library_id, &due_ids)
                                        .await;
                                }
                            }
                            Err(error) => {
                                failed.fetch_add(1, Ordering::Relaxed);
                                warn!(item_id = %row.id, "Video preview extraction failed: {error}");
                            }
                        }
                        let done = processed.fetch_add(1, Ordering::Relaxed) + 1;
                        let progress = (done as f32 * 100.0 / total as f32).min(100.0);
                        if progress_throttle.should_report(progress, done >= total)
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
        chapter_flush.flush_remaining(state).await;
        if let Some(error) = loop_error {
            return Err(error);
        }
        if *cancel_rx.borrow() {
            break;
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
    library_id: i64,
    item_ids: &[i64],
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
    if library.is_virtual() {
        return Ok(());
    }
    let options = &library.options;
    if !library_option_bool(options, "ExtractChapterImagesDuringLibraryScan", false) {
        return Ok(());
    }
    let Some(mode) = preview_mode(options) else {
        return Ok(());
    };
    let concurrency = state.analysis_gate.limit().clamp(1, 4);
    let chapter_flush = ChapterFlushAccumulator::new(library_id);
    let mut chunk_error: Option<anyhow::Error> = None;
    for ids in item_ids.chunks(256) {
        if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
            break;
        }
        let rows: Vec<MediaItemRow> = match items::get_by_ids(&state.db, ids).await {
            Ok(fetched) => fetched
                .into_iter()
                .filter(|row| {
                    row.library_id == library_id
                        && !row.is_folder
                        && VIDEO_ITEM_TYPES
                            .iter()
                            .any(|item_type| row.r#type.eq_ignore_ascii_case(item_type))
                })
                .collect(),
            Err(error) => {
                chunk_error = Some(error.into());
                break;
            }
        };
        let chapter_flush_ref = &chapter_flush;
        stream::iter(rows)
            .for_each_concurrent(concurrency, |row| {
                let cancel_rx = cancel_rx.clone();
                async move {
                    if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
                        return;
                    }
                    match extract_item_preview(state, &row, mode, cancel_rx.as_ref()).await {
                        Ok(true) => {
                            if let Some(due_ids) = chapter_flush_ref.record_and_take_if_due(row.id)
                            {
                                flush_chapter_cache_and_broadcast(state, library_id, &due_ids)
                                    .await;
                            }
                        }
                        Ok(false) => {}
                        Err(error) => {
                            warn!(item_id = %row.id, "Post-scan video preview extraction failed: {error}");
                        }
                    }
                }
            })
            .await;
    }
    chapter_flush.flush_remaining(state).await;
    if let Some(error) = chunk_error {
        return Err(error);
    }
    Ok(())
}

async fn extract_item_preview(
    state: &AppState,
    row: &MediaItemRow,
    mode: PreviewMode,
    cancel_rx: Option<&tokio::sync::watch::Receiver<bool>>,
) -> Result<bool> {
    let Some(input) = media_input(row) else {
        debug!(item_id = %row.id, "Skipping video preview extraction without a media path");
        return Ok(false);
    };
    if mode == PreviewMode::ChapterMarkers && chapters_already_extracted(row) {
        return Ok(false);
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
        return Ok(false);
    }
    if mode == PreviewMode::Bif
        && emby_media::bif::cached_bif_asset_for_item(&state.config.cache_dir, row.id, None)
            .await
            .is_some()
    {
        return Ok(false);
    }

    // Acquire analysis concurrency gate BEFORE io_semaphore so waiting preview
    // workers do not monopolize foreground/scanner I/O permits.
    let analysis_permit = state.analysis_gate.acquire().await;
    if cancel_rx.is_some_and(|rx| *rx.borrow()) {
        return Ok(false);
    }
    let permit = state
        .io_semaphore
        .acquire()
        .await
        .map_err(|_| anyhow!("media I/O limiter is unavailable"))?;
    if cancel_rx.is_some_and(|rx| *rx.borrow()) {
        return Ok(false);
    }
    if is_remote {
        state
            .remote_strm_throttle
            .pace(remote_strm_interval_ms)
            .await;
    }
    if cancel_rx.is_some_and(|rx| *rx.borrow()) {
        return Ok(false);
    }
    let Some(cpu_permit) = until_cancelled(cancel_rx, state.background_cpu_budget.acquire()).await
    else {
        return Ok(false);
    };
    let cpu_permit = cpu_permit.map_err(|_| anyhow!("background CPU budget closed"))?;
    if cancel_rx.is_some_and(|rx| *rx.borrow()) {
        return Ok(false);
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
            .map(|_| false)
            .map_err(|error| anyhow!(error.to_string())),
            PreviewMode::ChapterMarkers => {
                extract_chapter_marker_images(state, row, &input, cancel_rx).await
            }
        }
    }
    .await;
    drop(cpu_permit);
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
) -> Result<bool> {
    let chapters = emby_media::chapters::extract_chapter_images(
        &state.config.ffmpeg_path,
        Path::new(input),
        &state.config.ffprobe_path,
        &state.config.cache_dir,
        row.id,
        cancel_rx,
    )
    .await?;
    if cancel_rx.is_some_and(|rx| *rx.borrow()) {
        return Ok(false);
    }
    if chapters.is_empty() {
        emby_db::repo::items::mark_chapters_probed_empty(&state.db, row.id).await?;
        return Ok(false);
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
    Ok(emby_db::repo::items::merge_chapter_images(&state.db, row.id, &chapters).await?)
}

fn media_input(row: &MediaItemRow) -> Option<String> {
    row.play_path().map(str::to_owned)
}

fn preview_mode(options: &Value) -> Option<PreviewMode> {
    if !library_option_bool(options, "EnableChapterImageExtraction", false) {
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
