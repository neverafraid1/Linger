//! Library watcher, scan queue coalescing, reconciliation, and ingestion.

mod ingestion;
mod post_scan;

use std::borrow::Cow;
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use emby_api::state::LibraryScanRequest;
use emby_core::jobs::CancelReason;
use emby_core::library_options::effective_library_options;
use emby_core::state::{
    AppState, EnhancementConfig, FsEvent, FsEventKind, RuntimeConfig, TaskCancellationGuard,
};
use emby_db::models::LibraryRow;
use emby_db::repo::{items, libraries, tasks};
use emby_media::artifacts::{remove_deleted_media_artifacts, remove_version_caches};
use emby_metadata::scraper::ProviderBundle;
use emby_scanner::scanner::{ScanOptions, ScanTarget, scan_targets_stream_with_options_cancelable};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use crate::media_parser::*;
use crate::metadata_queue::*;
use crate::mount_guard::*;
use crate::workers::{
    DeletedMediaEvent, MAX_LIBRARY_CHANGED_ITEM_IDS, broadcast_library_changed,
    flush_deleted_media_events, record_deleted_media_event, start_deleted_media_refresher,
    wait_for_shutdown,
};
use crate::{intro_detection, video_previews};
use ingestion::ScanIngestion;

pub(crate) type SharedMountProtection = Arc<std::sync::Mutex<MountProtectionState>>;

// Keep the guard local to a synchronous operation, including on poisoned locks.
fn with_mount_protection<T>(
    mount_protection: &SharedMountProtection,
    update: impl FnOnce(&mut MountProtectionState) -> T,
) -> T {
    let mut protection = mount_protection
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    update(&mut protection)
}

/// Retry only after a failed startup read. Serializing the retry with runtime
/// configuration updates prevents overwriting a newer administrative save.
async fn ensure_delete_settings(state: &AppState, protection: &SharedMountProtection) -> bool {
    let ready = || with_mount_protection(protection, |guard| guard.delete_settings_ready);
    if ready() {
        return true;
    }
    let mut rt = state.runtime_config.write().await;
    if ready() {
        return true;
    }
    let read = emby_db::repo::settings::get_all(&state.db);
    match tokio::time::timeout(Duration::from_secs(2), read).await {
        Ok(Ok(settings)) => {
            crate::apply_delete_settings(&mut rt, &settings);
            with_mount_protection(protection, |guard| guard.delete_settings_ready = true);
            info!("Loaded persisted scanner deletion protection after startup failure");
            true
        }
        Ok(Err(error)) => {
            warn!(%error, "Scanner deletion protection unavailable, preserving catalog");
            false
        }
        Err(_) => {
            warn!("Scanner deletion settings retry timed out, preserving catalog");
            false
        }
    }
}

fn emit_task_completion_webhook(
    state: &AppState,
    completion: emby_db::repo::tasks::TaskCompletion,
) {
    let kind = match completion.status {
        emby_db::repo::tasks::TaskCompletionStatus::Completed => {
            emby_core::webhook::TaskWebhookKind::Completed
        }
        emby_db::repo::tasks::TaskCompletionStatus::Failed => {
            emby_core::webhook::TaskWebhookKind::Failed
        }
        emby_db::repo::tasks::TaskCompletionStatus::Cancelled => {
            emby_core::webhook::TaskWebhookKind::Cancelled
        }
    };
    state.emit_webhook(emby_core::webhook::WebhookEvent::ScheduledTask {
        kind,
        task_id: completion.id,
        task_name: completion.name,
        task_key: completion.key,
        error_message: completion.error_message,
    });
}

type FolderLocalAssets = (Option<PathBuf>, Vec<PathBuf>);
type FolderLocalAssetCache = std::collections::HashMap<(PathBuf, &'static str), FolderLocalAssets>;

#[derive(Default)]
struct TvScanHierarchyCache {
    series: std::collections::HashMap<SeriesScanKey, HierarchyItem>,
    seasons: std::collections::HashMap<(i64, Option<i32>), HierarchyItem>,
    folder_local: FolderLocalAssetCache,
}

struct ResolvedTvHierarchy {
    episode: ParsedEpisodeName,
    series: HierarchyItem,
    season: HierarchyItem,
    series_display_name: String,
    season_display_name: String,
}

async fn invalidate_version_media_info(
    state: &AppState,
    version_id: i64,
    media_path: &Path,
) -> anyhow::Result<()> {
    emby_db::repo::items::invalidate_media_info_for_version(&state.db, version_id).await?;
    remove_version_caches(&state.config.cache_dir, version_id).await;
    emby_media::probe::delete_central_mediainfo_sidecar(&state.config.data_dir, media_path).await;
    Ok(())
}

async fn cached_tv_folder_local(
    cache: &mut TvScanHierarchyCache,
    dir: Option<&PathBuf>,
    kind: &'static str,
) -> Result<FolderLocalAssets, ScanReadError> {
    let Some(dir) = dir else {
        return Ok((None, Vec::new()));
    };
    let key = (dir.clone(), kind);
    if let Some(cached) = cache.folder_local.get(&key) {
        return Ok(cached.clone());
    }
    let discovered = discover_tv_folder_local_metadata(dir, kind)
        .await
        .map_err(|error| ScanReadError::new(dir, error))?;
    cache.folder_local.insert(key, discovered.clone());
    Ok(discovered)
}

#[allow(clippy::too_many_arguments)]
async fn resolve_tv_episode_hierarchy(
    state: &AppState,
    library_id: i64,
    opts: &serde_json::Value,
    file_stem: &str,
    media_path: &Path,
    library_paths: &[PathBuf],
    read_series_local_metadata: bool,
    is_incremental_scan: bool,
    changed_sidecars: &HashSet<PathBuf>,
    enqueue_metadata: bool,
    prefer_parsed_unscraped_name: bool,
    cache: &mut TvScanHierarchyCache,
    new_items: &mut MetadataWorkQueue,
) -> anyhow::Result<ResolvedTvHierarchy> {
    let episode = parse_episode_name_for_path(file_stem, media_path, library_paths);
    let (series_nfo, series_images) =
        cached_tv_folder_local(cache, episode.series_dir.as_ref(), "Series").await?;
    let (season_nfo, season_images) =
        cached_tv_folder_local(cache, episode.season_dir.as_ref(), "Season").await?;

    let series_key = series_scan_key(&episode);
    let series = if let Some(series) = cache.series.get(&series_key) {
        series.clone()
    } else {
        let mut series = ensure_series_item(
            &state.db,
            library_id,
            &episode.series_name,
            &episode.series_search_name,
            episode.year,
            episode.series_dir.as_deref(),
            series_nfo.as_deref(),
            read_series_local_metadata,
        )
        .await?;
        if prefer_parsed_unscraped_name
            && (!series.has_provider_ids || series.display_name.is_none())
        {
            series.display_name = Some(episode.series_name.clone());
        }
        series.needs_scrape =
            series.needs_metadata_or_artwork("Series", opts, &series_images, is_incremental_scan);
        cache.series.insert(series_key, series.clone());
        series
    };

    let series_display_name = series
        .display_name
        .clone()
        .unwrap_or_else(|| episode.series_name.clone());
    let season_key = (series.id, episode.season_number);
    let season = if let Some(season) = cache.seasons.get(&season_key) {
        season.clone()
    } else {
        let resolved = ensure_season_item(
            &state.db,
            library_id,
            series.id,
            &series_display_name,
            episode.season_number,
            episode.season_dir.as_deref(),
        )
        .await?;
        let season = HierarchyItem {
            needs_scrape: resolved.needs_metadata_or_artwork(
                "Season",
                opts,
                &season_images,
                is_incremental_scan,
            ),
            ..resolved
        };
        cache.seasons.insert(season_key, season.clone());
        season
    };

    let season_display_name = season
        .display_name
        .clone()
        .unwrap_or_else(|| season_display_name(episode.season_number));
    let series_nfo_changed = series_nfo
        .as_ref()
        .is_some_and(|path| changed_sidecars.contains(path));
    let changed_series_images: Vec<PathBuf> = series_images
        .iter()
        .filter(|path| changed_sidecars.contains(*path))
        .cloned()
        .collect();
    if enqueue_metadata && series.needs_scrape {
        new_items
            .push(QueuedMetadataItem {
                id: series.id,
                name: episode.series_search_name.clone(),
                year: episode.year,
                item_type: "Series".into(),
                media_path: episode.series_dir.clone(),
                nfo_path: series_nfo,
                image_paths: series_images,
                force_title_search: series.force_title_search,
                replace_local_image_paths: changed_series_images,
                ..Default::default()
            })
            .await?;
    } else if enqueue_metadata && (series_nfo_changed || !changed_series_images.is_empty()) {
        new_items
            .push(QueuedMetadataItem {
                id: series.id,
                name: episode.series_search_name.clone(),
                year: episode.year,
                item_type: "Series".into(),
                media_path: episode.series_dir.clone(),
                nfo_path: series_nfo_changed.then_some(series_nfo).flatten(),
                replace_local_image_paths: changed_series_images.clone(),
                image_paths: changed_series_images,
                local_sidecar_only: true,
                ..Default::default()
            })
            .await?;
    }
    let season_nfo_changed = season_nfo
        .as_ref()
        .is_some_and(|path| changed_sidecars.contains(path));
    let changed_season_images: Vec<PathBuf> = season_images
        .iter()
        .filter(|path| changed_sidecars.contains(*path))
        .cloned()
        .collect();
    if enqueue_metadata && season.needs_scrape {
        new_items
            .push(QueuedMetadataItem {
                id: season.id,
                name: season_display_name.clone(),
                item_type: "Season".into(),
                media_path: episode.season_dir.clone(),
                nfo_path: season_nfo,
                image_paths: season_images,
                replace_local_image_paths: changed_season_images,
                ..Default::default()
            })
            .await?;
    } else if enqueue_metadata && (season_nfo_changed || !changed_season_images.is_empty()) {
        new_items
            .push(QueuedMetadataItem {
                id: season.id,
                name: season_display_name.clone(),
                item_type: "Season".into(),
                media_path: episode.season_dir.clone(),
                nfo_path: season_nfo_changed.then_some(season_nfo).flatten(),
                replace_local_image_paths: changed_season_images.clone(),
                image_paths: changed_season_images,
                local_sidecar_only: true,
                ..Default::default()
            })
            .await?;
    }

    Ok(ResolvedTvHierarchy {
        episode,
        series,
        season,
        series_display_name,
        season_display_name,
    })
}

pub(crate) fn spawn_supervised_scheduled_task<F>(state: AppState, key: String, task_fut: F)
where
    F: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    let Some(mut claim) = state.take_claimed_task(&key) else {
        // Shutdown already took ownership while the event was in transit.
        return;
    };
    tokio::spawn(async move {
        let mut shutdown_rx = state.subscribe_job_shutdown();
        let outcome = run_scheduled_worker(
            &key,
            task_fut,
            &mut claim.cancel_rx,
            &mut shutdown_rx,
            tokio::time::sleep,
        )
        .await;
        // The first cancellation determines the persisted reason and webhook.
        let reason = *claim.cancel_rx.borrow();
        finish_scheduled_task(&state, &key, outcome, reason).await;
        drop(claim);
    });
}

/// Drain claims independently of the watcher, which may be blocked on filesystem I/O.
pub(crate) fn cancel_queued_scheduled_tasks(state: &AppState) {
    for key in state.claimed_task_keys() {
        let Some(claim) = state.take_claimed_task(&key) else {
            continue;
        };
        let state = state.clone();
        tokio::spawn(async move {
            let reason = claim
                .cancel_rx
                .borrow()
                .unwrap_or(CancelReason::ServerShutdown);
            finish_scheduled_task(&state, &key, Ok(()), Some(reason)).await;
            drop(claim);
        });
    }
}

const SCHEDULED_TASK_SHUTDOWN_GRACE: Duration = Duration::from_secs(1);

async fn run_scheduled_worker<F, S>(
    key: &str,
    task_fut: F,
    cancel_rx: &mut watch::Receiver<Option<CancelReason>>,
    shutdown_rx: &mut watch::Receiver<bool>,
    sleep: impl FnOnce(Duration) -> S,
) -> Result<(), String>
where
    F: std::future::Future<Output = Result<(), String>> + Send + 'static,
    S: std::future::Future<Output = ()>,
{
    if cancel_rx.borrow().is_some() {
        return Ok(());
    }
    let mut handle = tokio::spawn(task_fut);
    let force_abort = async {
        let _ = cancel_rx.changed().await;
        // A manual cancellation still needs to refresh counts and invalidate
        // caches. Only shutdown puts a deadline on that cooperative cleanup.
        if *cancel_rx.borrow() == Some(CancelReason::UserRequested) {
            let _ = shutdown_rx.wait_for(|&stopping| stopping).await;
        }
        sleep(SCHEDULED_TASK_SHUTDOWN_GRACE).await;
    };
    let result = tokio::select! {
        biased;
        result = &mut handle => result,
        _ = force_abort => {
            handle.abort();
            let _ = handle.await;
            return Ok(());
        }
    };
    result.map_err(|join_err| {
        let msg = if join_err.is_panic() {
            "Scheduled background task panicked"
        } else {
            "Scheduled background task was cancelled"
        };
        error!(task_key = %key, %join_err, "{msg}");
        msg.to_string()
    })?
}

async fn finish_scheduled_task(
    state: &AppState,
    key: &str,
    outcome: Result<(), String>,
    reason: Option<CancelReason>,
) {
    let completion = match reason {
        Some(CancelReason::ServerShutdown) => {
            tasks::finish_cancelled_by_key(
                &state.db,
                key,
                Some("SERVER_SHUTDOWN: Server shut down before this task completed."),
            )
            .await
        }
        Some(CancelReason::UserRequested) => {
            tasks::finish_cancelled_by_key(&state.db, key, None).await
        }
        None => {
            if let Err(error) = &outcome {
                warn!(task_key = %key, "Scheduled task failed: {error}");
            }
            tasks::finish_by_key(&state.db, key, outcome.as_ref().err().map(String::as_str)).await
        }
    };
    match completion {
        Ok(Some(completion)) if reason != Some(CancelReason::ServerShutdown) => {
            emit_task_completion_webhook(state, completion);
        }
        Ok(_) => {}
        Err(error) => {
            warn!(task_key = %key, "Cannot record scheduled task completion: {error}");
        }
    }
    state.notify_scheduled_tasks();
}

async fn register_task_unless_cancelling(
    state: &AppState,
    key: &str,
) -> Option<(watch::Receiver<bool>, TaskCancellationGuard)> {
    let registration = state.register_task_cancellation(key);
    if tasks::is_cancelling(&state.db, key).await.unwrap_or(false) {
        return None;
    }
    Some(registration)
}

// A scheduled refresh can spend its entire lifetime queued behind a slow scan.
// Supervise the wait as well as the scan so shutdown can settle either case.
async fn run_scheduled_refresh(
    state: AppState,
    pending: Arc<tokio::sync::Mutex<PendingScanQueue>>,
    notify: Arc<tokio::sync::Notify>,
) -> Result<(), String> {
    let key = tasks::REFRESH_LIBRARY_TASK_KEY;
    let Some((cancel_rx, _guard)) = register_task_unless_cancelling(&state, key).await else {
        return Ok(());
    };
    let (completion, result) = oneshot::channel();
    let refresh = ScheduledRefresh {
        cancel_rx,
        completion,
    };
    queue_scan_request(&pending, None, Some(refresh)).await;
    notify.notify_one();
    result
        .await
        .map_err(|_| "Library scan worker stopped".to_string())?
}

async fn run_refresh_external_lists_task(state: AppState, task_key: String) -> Result<(), String> {
    let Some((cancel_rx, _cancel_guard)) = register_task_unless_cancelling(&state, &task_key).await
    else {
        return Ok(());
    };
    let (succeeded, failed) =
        emby_app::external_lists::sync_due_external_lists_cancelable(&state, Some(&cancel_rx))
            .await
            .map_err(|err| format!("Failed to sync due external lists: {err}"))?;
    if *cancel_rx.borrow() {
        return Ok(());
    }
    match emby_api::routes::virtual_libraries::refresh_all_smart_collections(&state).await {
        Ok(refreshed) if refreshed > 0 => {
            info!(
                refreshed,
                "Finished scheduled rule-based smart collection refresh"
            );
        }
        Ok(_) => {}
        Err(error) => {
            warn!(%error, "Failed to refresh rule-based smart collections during scheduled task");
        }
    }
    if succeeded > 0 || failed > 0 {
        info!(succeeded, failed, "Finished scheduled external list sync");
    }
    if succeeded == 0 && failed > 0 {
        return Err(format!("Failed to sync all {failed} due external list(s)"));
    }
    Ok(())
}

async fn run_refresh_library_covers_task(state: AppState, task_key: String) -> Result<(), String> {
    let Some((cancel_rx, _cancel_guard)) = register_task_unless_cancelling(&state, &task_key).await
    else {
        return Ok(());
    };
    let outcome = emby_app::cover_generator::generate_batch_covers(
        &state,
        None,
        false,
        Some(cancel_rx.clone()),
        Some(&task_key),
    )
    .await
    .map_err(|err| format!("Failed to refresh library and collection covers: {err}"))?;
    if *cancel_rx.borrow() {
        return Ok(());
    }
    if outcome.failed > 0 {
        warn!(
            generated = outcome.generated,
            skipped_manual = outcome.skipped_manual,
            skipped_excluded = outcome.skipped_excluded,
            failed = outcome.failed,
            "Finished scheduled library and collection cover refresh with failures"
        );
    } else if outcome.generated > 0 {
        info!(
            generated = outcome.generated,
            skipped_manual = outcome.skipped_manual,
            skipped_excluded = outcome.skipped_excluded,
            "Finished scheduled library and collection cover refresh"
        );
    }
    if outcome.generated == 0 && outcome.failed > 0 {
        return Err(format!(
            "Failed to generate all {} cover target(s)",
            outcome.failed
        ));
    }
    Ok(())
}

fn dispatch_scheduled_task(
    state: &AppState,
    key: String,
    pending_scans: &Arc<tokio::sync::Mutex<PendingScanQueue>>,
    scan_notify: &Arc<tokio::sync::Notify>,
    scrobble_state: &Arc<emby_app::scrobble::ScrobbleState>,
) {
    if key == emby_db::repo::tasks::INTRO_MARKERS_TASK_KEY {
        let state = state.clone();
        let task_state = state.clone();
        let task_key = key.clone();
        spawn_supervised_scheduled_task(state, key, async move {
            if intro_detection::tasks_is_cancelling(&task_state.db, &task_key).await {
                return Ok(());
            }
            intro_detection::detect_intro_markers_for_task(&task_state, None, Some(&task_key))
                .await
                .map_err(|error| error.to_string())
        });
    } else if key == emby_db::repo::tasks::REFRESH_LIBRARY_TASK_KEY {
        spawn_supervised_scheduled_task(
            state.clone(),
            key,
            run_scheduled_refresh(
                state.clone(),
                Arc::clone(pending_scans),
                Arc::clone(scan_notify),
            ),
        );
    } else if key == emby_db::repo::tasks::REFRESH_CHAPTER_IMAGES_TASK_KEY {
        let state = state.clone();
        let task_state = state.clone();
        let task_key = key.clone();
        spawn_supervised_scheduled_task(state, key, async move {
            video_previews::extract_video_preview_thumbnails(&task_state, &task_key)
                .await
                .map_err(|error| error.to_string())
        });
    } else if key == emby_db::repo::tasks::REFRESH_RECENT_EPISODES_TASK_KEY {
        let state = state.clone();
        let task_state = state.clone();
        let task_key = key.clone();
        spawn_supervised_scheduled_task(state, key, async move {
            crate::episode_catch_up::refresh_recent_episodes(&task_state, &task_key)
                .await
                .map_err(|error| error.to_string())
        });
    } else if let Some((provider, is_import)) = match key.as_str() {
        emby_db::repo::tasks::DUCKLOG_IMPORT_TASK_KEY => {
            Some((emby_app::scrobble::ScrobbleProvider::DuckLog, true))
        }
        emby_db::repo::tasks::TRAKT_IMPORT_TASK_KEY => {
            Some((emby_app::scrobble::ScrobbleProvider::Trakt, true))
        }
        emby_db::repo::tasks::DUCKLOG_EXPORT_TASK_KEY => {
            Some((emby_app::scrobble::ScrobbleProvider::DuckLog, false))
        }
        emby_db::repo::tasks::TRAKT_EXPORT_TASK_KEY => {
            Some((emby_app::scrobble::ScrobbleProvider::Trakt, false))
        }
        _ => None,
    } {
        let state = state.clone();
        let task_state = state.clone();
        let task_scrobble = Arc::clone(scrobble_state);
        let task_key = key.clone();
        spawn_supervised_scheduled_task(state, key, async move {
            let Some((mut cancel_rx, _cancel_guard)) =
                register_task_unless_cancelling(&task_state, &task_key).await
            else {
                return Ok(());
            };
            if is_import {
                emby_app::scrobble::run_scheduled_import_provider(
                    &task_state,
                    &task_scrobble,
                    provider,
                    &task_key,
                    &mut cancel_rx,
                )
                .await
            } else {
                emby_app::scrobble::run_scheduled_export_provider(
                    &task_state,
                    &task_scrobble,
                    provider,
                    &task_key,
                    &mut cancel_rx,
                )
                .await
            }
        });
    } else if key == emby_db::repo::tasks::CLEAN_PLAYBACK_REPORTING_TASK_KEY {
        let state = state.clone();
        let task_state = state.clone();
        let task_key = key.clone();
        spawn_supervised_scheduled_task(state, key, async move {
            let Some((cancel_rx, _cancel_guard)) =
                register_task_unless_cancelling(&task_state, &task_key).await
            else {
                return Ok(());
            };
            let cfg = match emby_db::repo::settings::get(
                &task_state.db,
                emby_core::playback_reporting::PLAYBACK_REPORTING_SETTING_KEY,
            )
            .await
            {
                Ok(Some(raw)) => {
                    emby_core::playback_reporting::PlaybackReportingConfig::from_json_str(&raw)
                }
                Ok(None) => emby_core::playback_reporting::PlaybackReportingConfig::default(),
                Err(err) => return Err(format!("Cannot load playback reporting config: {err}")),
            };
            if cfg.retention_days <= 0 {
                info!("Playback reporting retention_days is 0; skipping history prune");
                return Ok(());
            }
            let cutoff = chrono::Utc::now() - chrono::Duration::days(i64::from(cfg.retention_days));
            let deleted = emby_db::repo::playback_reporting::delete_older_than_batched(
                &task_state.db,
                cutoff,
                1_000,
                Some(&cancel_rx),
            )
            .await
            .map_err(|err| format!("Failed to prune playback history: {err}"))?;
            if deleted > 0 {
                info!(
                    deleted,
                    retention_days = cfg.retention_days,
                    "Pruned expired playback reporting records"
                );
            }
            Ok(())
        });
    } else if key == emby_db::repo::tasks::REFRESH_EXTERNAL_LISTS_TASK_KEY {
        let task_state = state.clone();
        let task_key = key.clone();
        spawn_supervised_scheduled_task(
            state.clone(),
            key,
            run_refresh_external_lists_task(task_state, task_key),
        );
    } else if key == emby_db::repo::tasks::REFRESH_LIBRARY_COVERS_TASK_KEY {
        let task_state = state.clone();
        let task_key = key.clone();
        spawn_supervised_scheduled_task(
            state.clone(),
            key,
            run_refresh_library_covers_task(task_state, task_key),
        );
    } else {
        spawn_supervised_scheduled_task(state.clone(), key, async {
            Err("Scheduled task is not implemented by Linlang.".into())
        });
    }
}

// Bound each delete transaction so row locks, WAL retention and rollback work
// cannot monopolize PostgreSQL while active clients are reading the catalog.
pub(crate) const SCAN_RECONCILE_DELETE_BATCH_SIZE: usize = 1_000;
pub(crate) const MAX_RECONCILE_REMOVED_PATH_LOGS: usize = 100;

/// Start the filesystem watcher background task.
/// Returns `(deleted_media_refresher_handle, scan_dispatcher_handle)` so
/// shutdown can flush buffered library count refreshes and drain active library
/// scan tasks cleanly before the server process exits.
pub(crate) async fn start_fs_watcher(
    fs_event_rx: mpsc::Receiver<FsEvent>,
    mut library_scan_rx: mpsc::Receiver<LibraryScanRequest>,
    app_state: AppState,
    scrobble_state: Arc<emby_app::scrobble::ScrobbleState>,
    mount_protection: SharedMountProtection,
    shutdown_rx: watch::Receiver<bool>,
) -> (JoinHandle<()>, JoinHandle<()>) {
    let debounce_secs = emby_core::config::DEFAULT_FS_WATCHER_DEBOUNCE_SECS;
    let fs_event_buffer = emby_core::config::DEFAULT_FS_WATCHER_CHANNEL_BUFFER;
    let (watcher_tx, watcher_rx) = mpsc::channel(fs_event_buffer.max(1));
    let (debounced_tx, mut debounced_rx) = mpsc::channel::<FsEvent>(fs_event_buffer.max(1));
    let (deleted_media_tx, deleted_media_rx) =
        mpsc::channel::<DeletedMediaEvent>(fs_event_buffer.max(1));
    let deleted_media_handle =
        start_deleted_media_refresher(deleted_media_rx, app_state.clone(), shutdown_rx.clone());

    // Debounce loop
    tokio::spawn(async move {
        emby_scanner::watcher::run_debounce_loop(
            fs_event_rx,
            watcher_rx,
            debounced_tx,
            Duration::from_secs(debounce_secs),
            fs_event_buffer,
        )
        .await;
    });

    // Keep receiving while scans run. Pending requests are coalesced per library,
    // which bounds event storms and prevents concurrent scans racing in DB.
    let pending_scans = Arc::new(tokio::sync::Mutex::new(PendingScanQueue::new()));
    let scan_notify = Arc::new(tokio::sync::Notify::new());
    let protection_for_events = Arc::clone(&mount_protection);
    let pending_for_events = Arc::clone(&pending_scans);
    let notify_for_events = Arc::clone(&scan_notify);
    let state_for_events = app_state.clone();
    let scrobble_for_events = Arc::clone(&scrobble_state);
    tokio::spawn(async move {
        let mut delete_retry_interval = tokio::time::interval(DELETE_RETRY_INTERVAL);
        delete_retry_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        delete_retry_interval.tick().await;
        let mut delete_retries = std::collections::VecDeque::<PendingDeleteRetry>::new();
        let mut next_backoff_warning = Instant::now();

        loop {
            let maybe_event = tokio::select! {
                _ = delete_retry_interval.tick(), if !delete_retries.is_empty() => {
                    drain_due_delete_retries(
                        &state_for_events,
                        &pending_for_events,
                        &notify_for_events,
                        &deleted_media_tx,
                        &mut delete_retries,
                        &protection_for_events,
                    )
                    .await;
                    continue;
                }
                ev = debounced_rx.recv() => ev,
            };
            let Some(event) = maybe_event else {
                break;
            };
            debug!("FS event: {:?} at {}", event.kind, event.path.display());

            if let FsEventKind::RunScheduledTask { key } = event.kind {
                dispatch_scheduled_task(
                    &state_for_events,
                    key,
                    &pending_for_events,
                    &notify_for_events,
                    &scrobble_for_events,
                );
                continue;
            }

            if let FsEventKind::Renamed { from } = &event.kind
                && let Some(library_id) = event.library_id
            {
                handle_renamed_fs_event(
                    &state_for_events,
                    library_id,
                    from,
                    &event.path,
                    &pending_for_events,
                    &notify_for_events,
                    &deleted_media_tx,
                    &mut delete_retries,
                    &protection_for_events,
                    &mut next_backoff_warning,
                )
                .await;
                continue;
            }

            // 文件删除事件（或平台在重命名源路径上发出的已不存在路径 Modified 事件）：
            // 统一经过防误删比例保护与失败重试处理，不盲目触发全量扫描
            let treat_as_deleted = match &event.kind {
                FsEventKind::Deleted => true,
                FsEventKind::Modified => {
                    if skip_backed_off_path(
                        &protection_for_events,
                        &event.path,
                        &mut next_backoff_warning,
                    ) {
                        continue;
                    }
                    match probe_symlink_metadata(&event.path).await {
                        Err(error) if error.kind() == ErrorKind::TimedOut => {
                            warn!(
                                path = %event.path.display(),
                                %error,
                                "Skipping timed-out Modified event"
                            );
                            back_off_event_root(
                                &state_for_events,
                                &protection_for_events,
                                event.library_id,
                                &event.path,
                            )
                            .await;
                            continue;
                        }
                        Err(error) => error.kind() == ErrorKind::NotFound,
                        Ok(_) => false,
                    }
                }
                _ => false,
            };
            if treat_as_deleted {
                handle_deleted_fs_event(
                    &state_for_events,
                    event.library_id,
                    &event.path,
                    &pending_for_events,
                    &notify_for_events,
                    &deleted_media_tx,
                    &mut delete_retries,
                    0,
                    &protection_for_events,
                )
                .await;
                continue;
            }

            match &event.kind {
                // Native watcher and third-party "media updated" events should
                // only rescan the changed directory. Manual and scheduled
                // refreshes remain complete-library operations.
                FsEventKind::Created | FsEventKind::Modified => {
                    if is_sidecar_file(&event.path)
                        && emby_scanner::was_recently_written_by_linlang(&event.path).await
                    {
                        debug!(
                            path = %event.path.display(),
                            "Suppressing self-written sidecar filesystem event"
                        );
                        continue;
                    }
                    if let Some(library_id) = event.library_id {
                        state_for_events.unmark_recently_deleted_path(library_id, &event.path);
                        queue_incremental_scan_request(&pending_for_events, library_id, event.path)
                            .await;
                    } else {
                        queue_scan_request(&pending_for_events, None, None).await;
                    }
                }
                _ => queue_scan_request(&pending_for_events, event.library_id, None).await,
            }
            notify_for_events.notify_one();
        }
    });

    let state_for_scan = app_state.clone();
    let pending_for_api = Arc::clone(&pending_scans);
    let notify_for_api = Arc::clone(&scan_notify);
    tokio::spawn(async move {
        while let Some(request) = library_scan_rx.recv().await {
            queue_synchronous_scan_request(&pending_for_api, request).await;
            notify_for_api.notify_one();
        }
    });

    let scan_dispatcher_handle = tokio::spawn(run_scan_dispatcher(
        state_for_scan,
        pending_scans,
        scan_notify,
        mount_protection,
        shutdown_rx.clone(),
    ));

    // ── 注册实际的文件系统监听（事件驱动，库配置变更时立即刷新）──
    let watcher_state = app_state.clone();
    let mut watcher_shutdown_rx = shutdown_rx;
    tokio::spawn(async move {
        let mut manager = emby_scanner::watcher::FsWatcherManager::new(watcher_tx);
        let mut registered = std::collections::HashMap::<i64, Vec<PathBuf>>::new();
        let mut scheduled_refreshes = std::collections::HashMap::new();
        let mut initial_reconciliation = true;
        loop {
            if *watcher_shutdown_rx.borrow() {
                break;
            }
            // Enable the notification listener before querying PostgreSQL so a
            // concurrent library update cannot be missed between the read and wait.
            let notified = watcher_state.library_watchers_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let watchers_ok = reconcile_library_watchers(
                &watcher_state,
                &mut manager,
                &mut registered,
                initial_reconciliation,
            )
            .await;
            reconcile_scheduled_refreshes(
                &watcher_state,
                &mut scheduled_refreshes,
                &watcher_shutdown_rx,
            )
            .await;

            if watchers_ok {
                initial_reconciliation = false;
                tokio::select! {
                    _ = wait_for_shutdown(&mut watcher_shutdown_rx) => break,
                    _ = notified => {}
                }
            } else {
                // Retry after a short backoff only when the DB read failed.
                tokio::select! {
                    _ = wait_for_shutdown(&mut watcher_shutdown_rx) => break,
                    _ = notified => {}
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
            }
        }
        for (_, entry) in scheduled_refreshes.drain() {
            entry.task.abort();
        }
    });

    info!("Filesystem watcher started (debounce: {debounce_secs}s)");
    (deleted_media_handle, scan_dispatcher_handle)
}

pub(crate) async fn reconcile_library_watchers(
    state: &AppState,
    manager: &mut emby_scanner::watcher::FsWatcherManager,
    registered: &mut std::collections::HashMap<i64, Vec<PathBuf>>,
    initial_reconciliation: bool,
) -> bool {
    let libraries = match emby_db::repo::libraries::get_all(&state.db).await {
        Ok(libraries) => libraries,
        Err(error) => {
            warn!("Cannot reconcile library filesystem watchers: {error}");
            return false;
        }
    };
    let mut desired = std::collections::HashMap::<i64, (String, Vec<PathBuf>, bool)>::new();
    for library in libraries {
        if library.is_virtual() {
            continue;
        }
        let realtime = library_option_bool(&library.options, "EnableRealtimeMonitor", false);
        if !realtime {
            continue;
        }
        let paths = configured_library_root_paths(&library.paths);
        if !paths.is_empty() {
            let recently_scanned = library.last_scan_at.is_some_and(|last_scan_at| {
                last_scan_at > chrono::Utc::now() - chrono::Duration::minutes(1)
            });
            desired.insert(
                library.id,
                (
                    library.name,
                    paths,
                    initial_reconciliation
                        || state.is_library_import_active(library.id)
                        || recently_scanned,
                ),
            );
        }
    }

    let obsolete: Vec<i64> = registered
        .keys()
        .filter(|library_id| !desired.contains_key(library_id))
        .copied()
        .collect();
    for library_id in obsolete {
        manager.unwatch_library(library_id);
        registered.remove(&library_id);
    }

    for (library_id, (name, paths, suppress_initial_scan)) in desired {
        if registered.get(&library_id) == Some(&paths) {
            continue;
        }
        manager.watch_library_async(library_id, paths.clone()).await;
        // Native watchers only receive changes made after registration. Queue
        // one reconciliation scan so files written in the registration window
        // are not permanently missed.
        if !suppress_initial_scan
            && let Some(path) = paths.first()
            && let Err(error) = manager
                .trigger_manual_refresh(Some(library_id), path.clone())
                .await
        {
            warn!("Cannot queue initial real-time scan for library {library_id}: {error}");
            continue;
        }
        registered.insert(library_id, paths);
        info!("Realtime monitor configured for library: {name}");
    }
    true
}

pub(crate) const MAX_INCREMENTAL_SCAN_PATHS: usize = 64;
const MAX_TRACKED_CHANGED_SIDECARS: usize = 16_384;

static NEXT_PENDING_SCAN_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_pending_scan_seq() -> u64 {
    NEXT_PENDING_SCAN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

struct FinishedScanSlotGuard {
    tx: mpsc::UnboundedSender<Option<i64>>,
    library_id: Option<i64>,
}

impl Drop for FinishedScanSlotGuard {
    fn drop(&mut self) {
        let _ = self.tx.send(self.library_id);
    }
}

fn release_finished_scan_slot(
    finished_lib: Option<i64>,
    active_libraries: &mut HashSet<i64>,
    global_scan_active: &mut bool,
) {
    match finished_lib {
        Some(lib_id) => {
            active_libraries.remove(&lib_id);
        }
        None => {
            *global_scan_active = false;
        }
    }
}

const SHUTDOWN_SCAN_WORKER_STOPPED_ERR: &str = "Library scan worker stopped during server shutdown";

async fn fail_unstarted_scans_on_shutdown(
    pending_scans: &Arc<tokio::sync::Mutex<PendingScanQueue>>,
) {
    let drained = {
        let mut queue = pending_scans.lock().await;
        queue.close();
        queue.drain_all_ordered()
    };
    for (_, requests) in drained {
        for unstarted in requests {
            let err = Err(SHUTDOWN_SCAN_WORKER_STOPPED_ERR.to_string());
            if let Some(refresh) = unstarted.refresh {
                let _ = refresh.completion.send(err.clone());
            }
            for completion in unstarted.completions {
                let _ = completion.send(err.clone());
            }
        }
    }
}

async fn run_scan_dispatcher(
    state: AppState,
    pending_scans: Arc<tokio::sync::Mutex<PendingScanQueue>>,
    scan_notify: Arc<tokio::sync::Notify>,
    mount_protection: SharedMountProtection,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut active_libraries = HashSet::<i64>::new();
    let mut global_scan_active = false;
    let mut active_tasks = tokio::task::JoinSet::<()>::new();
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<Option<i64>>();

    loop {
        while let Ok(finished_lib) = done_rx.try_recv() {
            release_finished_scan_slot(
                finished_lib,
                &mut active_libraries,
                &mut global_scan_active,
            );
        }
        if *shutdown_rx.borrow() {
            break;
        }
        let notified = scan_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        while let Some(request) =
            take_next_runnable_scan_request(&pending_scans, &active_libraries, global_scan_active)
                .await
        {
            let target_lib = request.library_id;
            match target_lib {
                Some(lib_id) => {
                    active_libraries.insert(lib_id);
                }
                None => {
                    global_scan_active = true;
                }
            }
            let task_state = state.clone();
            let task_protection = Arc::clone(&mount_protection);
            let guard = FinishedScanSlotGuard {
                tx: done_tx.clone(),
                library_id: target_lib,
            };
            active_tasks.spawn(async move {
                let _guard = guard;
                process_scan_request(&task_state, request, &task_protection).await;
            });
        }

        tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => break,
            Some(finished_lib) = done_rx.recv() => {
                release_finished_scan_slot(
                    finished_lib,
                    &mut active_libraries,
                    &mut global_scan_active,
                );
            }
            Some(joined) = active_tasks.join_next(), if !active_tasks.is_empty() => {
                if let Err(error) = joined {
                    error!(%error, "Library scan task panicked or was cancelled");
                }
            }
            _ = &mut notified => {}
        }
    }

    fail_unstarted_scans_on_shutdown(&pending_scans).await;
    while let Some(joined) = active_tasks.join_next().await {
        if let Err(error) = joined {
            warn!(%error, "Active library scan task ended with error during shutdown");
        }
    }
}

pub(crate) struct ScheduledRefresh {
    pub(crate) cancel_rx: watch::Receiver<bool>,
    pub(crate) completion: oneshot::Sender<Result<(), String>>,
}

async fn process_scan_request(
    state: &AppState,
    request: ScanRequest,
    mount_protection: &SharedMountProtection,
) {
    let include_active_imports = !request.completions.is_empty();
    let outcome = if !include_active_imports
        && request
            .library_id
            .is_some_and(|id| state.is_library_import_active(id))
    {
        Err("Library scan rejected because an Emby import is in progress".to_string())
    } else {
        dispatch_scan(
            request.refresh,
            request.has_non_scheduled_work,
            |cancel_rx| {
                run_library_scan_with_sidecars(
                    state,
                    request.library_id,
                    request.incremental_paths.as_ref(),
                    Some(&request.changed_sidecars),
                    request.skip_enrichment,
                    include_active_imports,
                    cancel_rx,
                    Some(mount_protection),
                )
            },
        )
        .await
    };
    if let Err(error) = &outcome {
        warn!("Library scan failed: {error}");
    }
    for completion in request.completions {
        let _ = completion.send(outcome.clone());
    }
}

async fn dispatch_scan<F>(
    refresh: Option<ScheduledRefresh>,
    has_non_scheduled_work: bool,
    run: impl FnOnce(Option<watch::Receiver<bool>>) -> F,
) -> Result<(), String>
where
    F: std::future::Future<Output = anyhow::Result<()>>,
{
    // Shared work must also ignore cooperative cancellation inside the scanner.
    let cancel_rx = refresh
        .as_ref()
        .filter(|_| !has_non_scheduled_work)
        .map(|refresh| refresh.cancel_rx.clone());
    let scan = run(cancel_rx);
    tokio::pin!(scan);
    if let Some(mut refresh) = refresh {
        tokio::select! {
            biased;
            _ = refresh.completion.closed() => {
                if !has_non_scheduled_work {
                    return Ok(());
                }
            }
            result = &mut scan => {
                let outcome = result.map_err(|error| error.to_string());
                let _ = refresh.completion.send(outcome.clone());
                return outcome;
            }
        }
    }
    scan.await.map_err(|error| error.to_string())
}

#[derive(Default)]
pub(crate) struct PendingScan {
    pub(crate) refresh: Option<ScheduledRefresh>,
    has_non_scheduled_work: bool,
    pub(crate) incremental_paths: Vec<PathBuf>,
    pub(crate) changed_sidecars: std::collections::HashSet<PathBuf>,
    pub(crate) full_scan: bool,
    pub(crate) skip_enrichment: bool,
    pub(crate) completions: Vec<tokio::sync::oneshot::Sender<Result<(), String>>>,
    enqueued_seq: u64,
}

impl PendingScan {
    fn merge_work(&mut self, refresh: Option<ScheduledRefresh>) {
        if self.enqueued_seq == 0 {
            self.enqueued_seq = next_pending_scan_seq();
        }
        self.has_non_scheduled_work |= refresh.is_none();
        self.refresh = refresh.or_else(|| {
            self.refresh
                .take()
                .filter(|refresh| !refresh.completion.is_closed())
        });
    }
}

#[derive(Default)]
pub(crate) struct PendingScanQueue {
    requests: std::collections::HashMap<Option<i64>, std::collections::VecDeque<PendingScan>>,
    fifo_order: std::collections::VecDeque<i64>,
    closed: bool,
}

impl PendingScanQueue {
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

pub(crate) trait PendingScanQueueStorage {
    fn requests(
        &self,
    ) -> &std::collections::HashMap<Option<i64>, std::collections::VecDeque<PendingScan>>;
    fn requests_mut(
        &mut self,
    ) -> &mut std::collections::HashMap<Option<i64>, std::collections::VecDeque<PendingScan>>;
    fn record_library_queued(&mut self, library_id: i64);
    fn drain_all_ordered(&mut self) -> Vec<(Option<i64>, std::collections::VecDeque<PendingScan>)>;
    fn pop_next_runnable_library(&mut self, active_libraries: &HashSet<i64>) -> Option<i64>;
    fn requeue_library_tail(&mut self, library_id: i64);
    fn is_closed(&self) -> bool {
        false
    }
    fn close(&mut self) {}
}

impl PendingScanQueueStorage for PendingScanQueue {
    fn requests(
        &self,
    ) -> &std::collections::HashMap<Option<i64>, std::collections::VecDeque<PendingScan>> {
        &self.requests
    }

    fn requests_mut(
        &mut self,
    ) -> &mut std::collections::HashMap<Option<i64>, std::collections::VecDeque<PendingScan>> {
        &mut self.requests
    }

    fn record_library_queued(&mut self, library_id: i64) {
        if !self.fifo_order.contains(&library_id) {
            self.fifo_order.push_back(library_id);
        }
    }

    fn is_closed(&self) -> bool {
        self.closed
    }

    fn close(&mut self) {
        self.closed = true;
    }

    fn drain_all_ordered(&mut self) -> Vec<(Option<i64>, std::collections::VecDeque<PendingScan>)> {
        let mut drained = Vec::with_capacity(self.requests.len());
        if let Some(global) = self.requests.remove(&None) {
            drained.push((None, global));
        }
        while let Some(lib_id) = self.fifo_order.pop_front() {
            if let Some(queue) = self.requests.remove(&Some(lib_id)) {
                drained.push((Some(lib_id), queue));
            }
        }
        drained.extend(self.requests.drain());
        drained
    }

    fn pop_next_runnable_library(&mut self, active_libraries: &HashSet<i64>) -> Option<i64> {
        let mut idx = 0;
        while idx < self.fifo_order.len() {
            let candidate = self.fifo_order[idx];
            if !self.requests.contains_key(&Some(candidate)) {
                self.fifo_order.remove(idx);
                continue;
            }
            if !active_libraries.contains(&candidate) {
                return self.fifo_order.remove(idx);
            }
            idx += 1;
        }
        // Fallback if an entry was inserted directly without `record_library_queued`.
        let fallback = self
            .requests
            .iter()
            .filter_map(|(k, q)| {
                k.filter(|id| !active_libraries.contains(id))
                    .map(|id| (id, q.front().map_or(u64::MAX, |s| s.enqueued_seq)))
            })
            .min_by_key(|&(_, seq)| seq)
            .map(|(id, _)| id);
        if let Some(id) = fallback {
            self.fifo_order.retain(|existing| *existing != id);
        }
        fallback
    }

    fn requeue_library_tail(&mut self, library_id: i64) {
        if !self.fifo_order.contains(&library_id) {
            self.fifo_order.push_back(library_id);
        }
    }
}

impl PendingScanQueueStorage
    for std::collections::HashMap<Option<i64>, std::collections::VecDeque<PendingScan>>
{
    fn requests(
        &self,
    ) -> &std::collections::HashMap<Option<i64>, std::collections::VecDeque<PendingScan>> {
        self
    }

    fn requests_mut(
        &mut self,
    ) -> &mut std::collections::HashMap<Option<i64>, std::collections::VecDeque<PendingScan>> {
        self
    }

    fn record_library_queued(&mut self, _library_id: i64) {}

    fn drain_all_ordered(&mut self) -> Vec<(Option<i64>, std::collections::VecDeque<PendingScan>)> {
        let mut drained: Vec<_> = self.drain().collect();
        drained.sort_by_key(|(_, q)| q.front().map_or(u64::MAX, |s| s.enqueued_seq));
        drained
    }

    fn pop_next_runnable_library(&mut self, active_libraries: &HashSet<i64>) -> Option<i64> {
        self.iter()
            .filter_map(|(k, q)| {
                k.filter(|id| !active_libraries.contains(id))
                    .map(|id| (id, q.front().map_or(u64::MAX, |s| s.enqueued_seq)))
            })
            .min_by_key(|&(_, seq)| seq)
            .map(|(id, _)| id)
    }

    fn requeue_library_tail(&mut self, _library_id: i64) {}
}

pub(crate) struct ScanRequest {
    pub(crate) library_id: Option<i64>,
    pub(crate) refresh: Option<ScheduledRefresh>,
    has_non_scheduled_work: bool,
    pub(crate) incremental_paths: Option<std::collections::HashSet<PathBuf>>,
    pub(crate) changed_sidecars: std::collections::HashSet<PathBuf>,
    pub(crate) skip_enrichment: bool,
    pub(crate) completions: Vec<tokio::sync::oneshot::Sender<Result<(), String>>>,
}

fn is_trackable_changed_sidecar(path: &Path) -> bool {
    emby_scanner::formats::is_nfo_file(path) || emby_scanner::formats::is_image_file(path)
}

fn record_changed_sidecar_bounded(changed_sidecars: &mut HashSet<PathBuf>, path: &Path) {
    if is_trackable_changed_sidecar(path) && changed_sidecars.len() < MAX_TRACKED_CHANGED_SIDECARS {
        changed_sidecars.insert(path.to_path_buf());
    }
}

fn extend_changed_sidecars_bounded(
    target: &mut HashSet<PathBuf>,
    incoming: impl IntoIterator<Item = PathBuf>,
) {
    for sidecar in incoming {
        if target.len() >= MAX_TRACKED_CHANGED_SIDECARS {
            break;
        }
        target.insert(sidecar);
    }
}

fn collapse_exact_incremental_dirs(paths: &mut Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::with_capacity(paths.len());
    paths
        .drain(..)
        .map(|p| collapse_incremental_target_dir(&p))
        .filter(|dir| seen.insert(dir.clone()))
        .collect()
}

fn partition_sidecars_for_chunk(
    all_sidecars: &HashSet<PathBuf>,
    chunk_dirs: &[PathBuf],
    all_collapsed_dirs: &HashSet<PathBuf>,
) -> HashSet<PathBuf> {
    if all_sidecars.is_empty() {
        return HashSet::new();
    }
    let chunk_set: HashSet<&Path> = chunk_dirs.iter().map(PathBuf::as_path).collect();
    all_sidecars
        .iter()
        .filter(|sidecar| {
            let parent_dir = collapse_incremental_target_dir(sidecar);
            if all_collapsed_dirs.contains(&parent_dir) {
                chunk_set.contains(parent_dir.as_path())
            } else {
                chunk_dirs
                    .iter()
                    .any(|dir| sidecar.starts_with(dir) || parent_dir.starts_with(dir))
            }
        })
        .cloned()
        .collect()
}

pub(crate) async fn queue_synchronous_scan_request<Q: PendingScanQueueStorage>(
    pending: &tokio::sync::Mutex<Q>,
    request: LibraryScanRequest,
) {
    let mut pending = pending.lock().await;
    if pending.is_closed() {
        let _ = request
            .completion
            .send(Err(SHUTDOWN_SCAN_WORKER_STOPPED_ERR.to_string()));
        return;
    }
    pending.record_library_queued(request.library_id);
    let scans = pending
        .requests_mut()
        .entry(Some(request.library_id))
        .or_default();
    if let Some(scan) = scans.iter_mut().find(|scan| !scan.completions.is_empty()) {
        scan.skip_enrichment &= request.skip_enrichment;
        scan.completions.push(request.completion);
        return;
    }

    // Import scans are synchronous and intentionally index-only. Keep them
    // separate from watcher/manual scans so coalescing cannot unexpectedly
    // enable remote media probing, marker detection, or metadata enrichment.
    scans.push_front(PendingScan {
        full_scan: true,
        has_non_scheduled_work: true,
        skip_enrichment: request.skip_enrichment,
        completions: vec![request.completion],
        enqueued_seq: next_pending_scan_seq(),
        ..PendingScan::default()
    });
}

pub(crate) async fn queue_scan_request<Q: PendingScanQueueStorage>(
    pending: &tokio::sync::Mutex<Q>,
    library_id: Option<i64>,
    refresh: Option<ScheduledRefresh>,
) {
    queue_scan_request_with_path(pending, library_id, refresh, None).await;
}

pub(crate) async fn queue_incremental_scan_request<Q: PendingScanQueueStorage>(
    pending: &tokio::sync::Mutex<Q>,
    library_id: i64,
    path: PathBuf,
) {
    queue_scan_request_with_path(pending, Some(library_id), None, Some(path)).await;
}

fn coalesce_global_scan_request<Q: PendingScanQueueStorage>(
    pending: &mut Q,
    refresh: Option<ScheduledRefresh>,
    incremental_path: Option<&Path>,
) {
    let mut synchronous = Vec::<(Option<i64>, std::collections::VecDeque<PendingScan>)>::new();
    let mut global = PendingScan {
        enqueued_seq: next_pending_scan_seq(),
        ..PendingScan::default()
    };
    for (queued_lib_id, requests) in pending.drain_all_ordered() {
        let mut kept_sync = std::collections::VecDeque::new();
        for request in requests {
            if request.completions.is_empty() {
                global.has_non_scheduled_work |= request.has_non_scheduled_work;
                global.refresh = global.refresh.or(request.refresh);
                extend_changed_sidecars_bounded(
                    &mut global.changed_sidecars,
                    request.changed_sidecars,
                );
            } else {
                kept_sync.push_back(request);
            }
        }
        if !kept_sync.is_empty() {
            synchronous.push((queued_lib_id, kept_sync));
        }
    }
    global.merge_work(refresh);
    global.full_scan = true;
    if let Some(path) = incremental_path {
        record_changed_sidecar_bounded(&mut global.changed_sidecars, path);
    }
    pending
        .requests_mut()
        .insert(None, std::collections::VecDeque::from([global]));
    for (queued_lib_id, kept_sync) in synchronous {
        if let Some(id) = queued_lib_id {
            pending.record_library_queued(id);
        }
        pending.requests_mut().insert(queued_lib_id, kept_sync);
    }
}

fn enqueue_library_incremental_path(
    requests: &mut std::collections::VecDeque<PendingScan>,
    refresh: Option<ScheduledRefresh>,
    path: PathBuf,
) {
    if let Some(full_request) = requests
        .iter_mut()
        .find(|request| request.completions.is_empty() && request.full_scan)
    {
        full_request.merge_work(refresh);
        record_changed_sidecar_bounded(&mut full_request.changed_sidecars, &path);
        return;
    }
    let regular_index = match requests
        .iter()
        .rposition(|request| request.completions.is_empty())
    {
        Some(idx) => idx,
        None => {
            requests.push_back(PendingScan {
                enqueued_seq: next_pending_scan_seq(),
                ..PendingScan::default()
            });
            requests.len() - 1
        }
    };
    let request = &mut requests[regular_index];
    request.merge_work(refresh);
    record_changed_sidecar_bounded(&mut request.changed_sidecars, &path);
    let already_covered = request.incremental_paths.iter().any(|existing| {
        existing == &path
            || path
                .parent()
                .is_some_and(|parent| parent == existing.as_path())
    });
    if !already_covered {
        request.incremental_paths.push(path);
    }
    if request.incremental_paths.len() <= MAX_INCREMENTAL_SCAN_PATHS {
        return;
    }

    // Collapse file paths to parent directories and deduplicate exact PathBufs
    // (preserving order) WITHOUT ancestor elimination before library roots are
    // known, so a root-level file cannot wipe out nested subdirectory targets.
    let collapsed_dirs = collapse_exact_incremental_dirs(&mut request.incremental_paths);
    if collapsed_dirs.len() <= MAX_INCREMENTAL_SCAN_PATHS {
        request.incremental_paths = collapsed_dirs;
        return;
    }

    // Split large bursts into bounded targeted incremental batches instead of
    // degrading into a full recursive cloud-drive scan, partitioning
    // `changed_sidecars` alongside each directory chunk.
    let all_sidecars = std::mem::take(&mut request.changed_sidecars);
    let all_collapsed_set: HashSet<PathBuf> = collapsed_dirs.iter().cloned().collect();
    let mut chunks = collapsed_dirs.chunks(MAX_INCREMENTAL_SCAN_PATHS);
    if let Some(first_chunk) = chunks.next() {
        request.changed_sidecars =
            partition_sidecars_for_chunk(&all_sidecars, first_chunk, &all_collapsed_set);
        request.incremental_paths.extend_from_slice(first_chunk);
    }
    let extra_batches: Vec<PendingScan> = chunks
        .map(|extra_chunk| PendingScan {
            has_non_scheduled_work: true,
            incremental_paths: extra_chunk.to_vec(),
            changed_sidecars: partition_sidecars_for_chunk(
                &all_sidecars,
                extra_chunk,
                &all_collapsed_set,
            ),
            enqueued_seq: next_pending_scan_seq(),
            ..PendingScan::default()
        })
        .collect();
    requests.extend(extra_batches);
}

fn coalesce_library_full_scan(
    requests: &mut std::collections::VecDeque<PendingScan>,
    refresh: Option<ScheduledRefresh>,
) {
    // Coalesce all pending non-completion incremental batches for this
    // library into one full library scan while preserving changed sidecars.
    let mut merged = PendingScan {
        full_scan: true,
        enqueued_seq: next_pending_scan_seq(),
        ..PendingScan::default()
    };
    let mut kept = std::collections::VecDeque::with_capacity(requests.len() + 1);
    let mut inserted_full = false;
    for existing in requests.drain(..) {
        if existing.completions.is_empty() {
            if existing.enqueued_seq != 0 && existing.enqueued_seq < merged.enqueued_seq {
                merged.enqueued_seq = existing.enqueued_seq;
            }
            merged.has_non_scheduled_work |= existing.has_non_scheduled_work;
            merged.refresh = merged.refresh.or(existing.refresh);
            extend_changed_sidecars_bounded(
                &mut merged.changed_sidecars,
                existing.changed_sidecars,
            );
            if !inserted_full {
                kept.push_back(PendingScan::default());
                inserted_full = true;
            }
        } else {
            kept.push_back(existing);
        }
    }
    merged.merge_work(refresh);
    if inserted_full {
        if let Some(slot) = kept.iter_mut().find(|r| r.completions.is_empty()) {
            *slot = merged;
        }
    } else {
        kept.push_back(merged);
    }
    *requests = kept;
}

pub(crate) async fn queue_scan_request_with_path<Q: PendingScanQueueStorage>(
    pending: &tokio::sync::Mutex<Q>,
    library_id: Option<i64>,
    refresh: Option<ScheduledRefresh>,
    incremental_path: Option<PathBuf>,
) {
    let mut pending = pending.lock().await;
    if pending.is_closed() {
        if let Some(refresh) = refresh {
            let _ = refresh
                .completion
                .send(Err(SHUTDOWN_SCAN_WORKER_STOPPED_ERR.to_string()));
        }
        return;
    }
    if refresh.as_ref().is_some_and(|r| r.completion.is_closed()) {
        return;
    }
    if library_id.is_none() {
        coalesce_global_scan_request(&mut *pending, refresh, incremental_path.as_deref());
        return;
    }
    if let Some(global) = pending
        .requests_mut()
        .get_mut(&None)
        .and_then(|scans| scans.front_mut())
    {
        global.merge_work(refresh);
        if let Some(path) = incremental_path.as_deref() {
            record_changed_sidecar_bounded(&mut global.changed_sidecars, path);
        }
        return;
    }
    if let Some(id) = library_id {
        pending.record_library_queued(id);
    }
    let requests = pending.requests_mut().entry(library_id).or_default();
    match incremental_path {
        Some(path) => enqueue_library_incremental_path(requests, refresh, path),
        None => coalesce_library_full_scan(requests, refresh),
    }
}

#[cfg(test)]
pub(crate) async fn take_scan_request<Q: PendingScanQueueStorage>(
    pending: &tokio::sync::Mutex<Q>,
) -> Option<ScanRequest> {
    take_next_runnable_scan_request(pending, &HashSet::new(), false).await
}

pub(crate) async fn take_next_runnable_scan_request<Q: PendingScanQueueStorage>(
    pending: &tokio::sync::Mutex<Q>,
    active_libraries: &HashSet<i64>,
    global_scan_active: bool,
) -> Option<ScanRequest> {
    if global_scan_active {
        return None;
    }
    let mut pending = pending.lock().await;
    let library_id = if pending.requests().contains_key(&None) {
        if !active_libraries.is_empty() {
            return None;
        }
        None
    } else {
        Some(pending.pop_next_runnable_library(active_libraries)?)
    };
    let (request, has_more) = {
        let requests = pending.requests_mut().get_mut(&library_id)?;
        let request = requests.pop_front()?;
        (request, !requests.is_empty())
    };
    if has_more {
        if let Some(id) = library_id {
            pending.requeue_library_tail(id);
        }
    } else {
        pending.requests_mut().remove(&library_id);
    }
    let incremental_paths =
        (library_id.is_some() && !request.full_scan && !request.incremental_paths.is_empty())
            .then(|| request.incremental_paths.into_iter().collect());
    Some(ScanRequest {
        library_id,
        refresh: request.refresh,
        has_non_scheduled_work: request.has_non_scheduled_work,
        incremental_paths,
        changed_sidecars: request.changed_sidecars,
        skip_enrichment: request.skip_enrichment,
        completions: request.completions,
    })
}

// Configured roots are sorted shallowest first. Backoff belongs to the
// most specific mount, including a nested root covered by a parent walk.
fn containing_library_root<'a>(roots: &'a [PathBuf], path: &Path) -> Option<&'a Path> {
    roots
        .iter()
        .rev()
        .find(|root| path.starts_with(root))
        .map(PathBuf::as_path)
}

fn skip_backed_off_path(
    mount_protection: &SharedMountProtection,
    path: &Path,
    next_warning: &mut Instant,
) -> bool {
    let now = Instant::now();
    let backed_off = with_mount_protection(mount_protection, |guard| {
        guard.probe_backoff.is_path_backed_off(path, now)
    });
    if backed_off && now >= *next_warning {
        warn!(path = %path.display(), "Skipping filesystem events during mount probe backoff");
        *next_warning = now + MOUNT_PROBE_FAILURE_BACKOFF;
    }
    backed_off
}

fn path_backed_off(protection: &SharedMountProtection, path: &Path) -> bool {
    with_mount_protection(protection, |guard| {
        guard.probe_backoff.is_path_backed_off(path, Instant::now())
    })
}

pub(crate) async fn probe_with_backoff<T>(
    protection: &SharedMountProtection,
    root: &Path,
    path: &Path,
    operation: impl Future<Output = std::io::Result<T>>,
) -> std::io::Result<T> {
    if path_backed_off(protection, path) || (root != path && path_backed_off(protection, root)) {
        return Err(std::io::Error::new(
            ErrorKind::WouldBlock,
            "Mount probe backoff",
        ));
    }
    operation.await.inspect_err(|error| {
        if error.kind() == ErrorKind::TimedOut {
            record_mount_failure(protection, root);
        }
    })
}

fn scan_root_for_path<'a>(roots: &'a [PathBuf], path: &'a Path) -> &'a Path {
    containing_library_root(roots, path).unwrap_or(path)
}

fn record_mount_failure(mount_protection: &SharedMountProtection, root: &Path) {
    with_mount_protection(mount_protection, |guard| {
        guard.probe_backoff.record_failure(root, Instant::now());
    });
}

async fn back_off_event_root(
    state: &AppState,
    mount_protection: &SharedMountProtection,
    library_id: Option<i64>,
    path: &Path,
) {
    let Some(library_id) = library_id else {
        return;
    };
    match emby_db::repo::libraries::get_by_id(&state.db, library_id).await {
        Ok(Some(library)) if !library.is_virtual() => {
            let roots = configured_library_root_paths(&library.paths);
            if let Some(root) = containing_library_root(&roots, path) {
                record_mount_failure(mount_protection, root);
            }
        }
        Ok(Some(_) | None) => {}
        Err(error) => warn!(library_id, %error, "Cannot resolve root for mount probe backoff"),
    }
}

const DELETE_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const MAX_FAILED_DELETE_RETRIES: usize = 128;
const MAX_DELETE_RETRY_ATTEMPTS: u8 = 3;

pub(crate) struct PendingDeleteRetry {
    library_id: Option<i64>,
    path: PathBuf,
    attempts: u8,
    retry_at: std::time::Instant,
}

fn enqueue_delete_retry(
    retries: &mut std::collections::VecDeque<PendingDeleteRetry>,
    library_id: Option<i64>,
    path: PathBuf,
    next_attempt: u8,
) {
    if next_attempt > MAX_DELETE_RETRY_ATTEMPTS {
        warn!(
            path = %path.display(),
            "Dropping realtime deletion event after {MAX_DELETE_RETRY_ATTEMPTS} failed DB retries"
        );
        return;
    }
    if retries.len() >= MAX_FAILED_DELETE_RETRIES {
        retries.pop_front();
    }
    let delay = DELETE_RETRY_INTERVAL.saturating_mul(u32::from(next_attempt));
    retries.push_back(PendingDeleteRetry {
        library_id,
        path,
        attempts: next_attempt,
        retry_at: std::time::Instant::now() + delay,
    });
}

async fn drain_due_delete_retries(
    state: &AppState,
    pending_scans: &tokio::sync::Mutex<PendingScanQueue>,
    scan_notify: &tokio::sync::Notify,
    deleted_media_tx: &mpsc::Sender<DeletedMediaEvent>,
    retries: &mut std::collections::VecDeque<PendingDeleteRetry>,
    mount_protection: &SharedMountProtection,
) {
    let now = std::time::Instant::now();
    let mut deferred = std::collections::VecDeque::new();
    while let Some(item) = retries.pop_front() {
        if item.retry_at > now {
            deferred.push_back(item);
            continue;
        }
        handle_deleted_fs_event(
            state,
            item.library_id,
            &item.path,
            pending_scans,
            scan_notify,
            deleted_media_tx,
            &mut deferred,
            item.attempts,
            mount_protection,
        )
        .await;
    }
    *retries = deferred;
}

async fn emit_deleted_media_event(
    state: &AppState,
    deleted_media_tx: &mpsc::Sender<DeletedMediaEvent>,
    removed: DeletedMediaEvent,
) {
    if let Err(error) = deleted_media_tx.send(removed).await {
        warn!("Deleted-media refresh worker stopped unexpectedly");
        let mut fallback = std::collections::HashMap::new();
        record_deleted_media_event(&mut fallback, error.0);
        flush_deleted_media_events(state, &mut fallback).await;
    }
}

async fn sidecar_parent_exists(
    state: &AppState,
    library_id: i64,
    path: &Path,
    mount_protection: &SharedMountProtection,
) -> std::io::Result<bool> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(false);
    };
    let result = probe_path_exists(parent).await;
    if let Err(error) = &result {
        if error.kind() == ErrorKind::TimedOut {
            back_off_event_root(state, mount_protection, Some(library_id), path).await;
        }
        warn!(library_id, path = %parent.display(), %error, "Cannot inspect sidecar parent");
    }
    result
}

/// Publish both endpoints before waiting on a scan. The scan holds the
/// library mutex, so these paths stay protected until it releases the lock.
struct PendingRename<'a> {
    protection: &'a SharedMountProtection,
    library_id: i64,
    paths: Arc<RenamePaths>,
}

impl<'a> PendingRename<'a> {
    fn register(
        protection: &'a SharedMountProtection,
        library_id: i64,
        from: &Path,
        to: &Path,
    ) -> Self {
        let paths = Arc::new(RenamePaths {
            from: from.to_owned(),
            to: to.to_owned(),
        });
        with_mount_protection(protection, |guard| {
            guard
                .pending_renames
                .entry(library_id)
                .or_default()
                .push(Arc::clone(&paths));
        });
        Self {
            protection,
            library_id,
            paths,
        }
    }
}

impl Drop for PendingRename<'_> {
    fn drop(&mut self) {
        with_mount_protection(self.protection, |guard| {
            let Some(moves) = guard.pending_renames.get_mut(&self.library_id) else {
                return;
            };
            moves.retain(|paths| !Arc::ptr_eq(paths, &self.paths));
            if moves.is_empty() {
                guard.pending_renames.remove(&self.library_id);
            }
        });
    }
}

enum RenameAction {
    Skip,
    DeleteSource,
    DeleteAndRescan,
    RescanDestination,
}

async fn prepare_rename(
    state: &AppState,
    library_id: i64,
    from: &Path,
    to: &Path,
    pending_scans: &tokio::sync::Mutex<PendingScanQueue>,
    mount_protection: &SharedMountProtection,
) -> RenameAction {
    // Serialize both native and CloudDrive migrations with the discovery
    // snapshot. Return the action before a fallback delete takes this lock.
    let pending = PendingRename::register(mount_protection, library_id, from, to);
    let scan_lock = state.library_scan_lock(library_id);
    let _mutation = scan_lock.lock().await;
    // Drop the registration before releasing the mutex to the next scan.
    let _pending = pending;
    let to_meta = match probe_metadata(to).await {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return RenameAction::DeleteSource,
        Err(error) => {
            if error.kind() == ErrorKind::TimedOut {
                back_off_event_root(state, mount_protection, Some(library_id), to).await;
            }
            warn!(library_id, to = %to.display(), %error, "Cannot inspect rename destination");
            return RenameAction::Skip;
        }
    };
    let from_str = from.to_string_lossy();
    let to_str = to.to_string_lossy();

    let migration_result = if to_meta.is_dir() {
        emby_db::repo::items::migrate_renamed_directory_paths(
            &state.db, library_id, &from_str, &to_str,
        )
        .await
    } else if emby_scanner::formats::is_media_file(to) {
        emby_db::repo::items::migrate_renamed_file_path(&state.db, library_id, &from_str, &to_str)
            .await
    } else if emby_scanner::formats::is_media_file(from) {
        return if is_sidecar_file(to) {
            RenameAction::DeleteAndRescan
        } else {
            RenameAction::DeleteSource
        };
    } else {
        match sidecar_parent_exists(state, library_id, from, mount_protection).await {
            Ok(true) => {
                queue_incremental_scan_request(pending_scans, library_id, from.to_path_buf()).await;
            }
            Ok(false) => {}
            Err(_) => return RenameAction::Skip,
        }
        return RenameAction::RescanDestination;
    };

    finish_rename(state, library_id, &from_str, &to_str, migration_result).await
}

async fn finish_rename(
    state: &AppState,
    library_id: i64,
    from_str: &str,
    to_str: &str,
    migration_result: emby_core::error::AppResult<items::RenamedPathOutcome>,
) -> RenameAction {
    match migration_result {
        Ok(outcome) if outcome.conflicted => {
            warn!(
                library_id, from = %from_str, to = %to_str,
                "Rename conflicted with existing path, falling back to protected delete and scan"
            );
            RenameAction::DeleteAndRescan
        }
        Ok(outcome) => {
            if outcome.migrated_count > 0 {
                info!(
                    library_id, from = %from_str, to = %to_str, migrated = outcome.migrated_count,
                    "Migrated renamed media path(s) in-place, preserving user watch data"
                );
                notify_renamed_items(state, &outcome.affected_ids).await;
            }
            RenameAction::RescanDestination
        }
        Err(error) => {
            warn!(
                library_id, from = %from_str, to = %to_str, %error,
                "Failed to migrate renamed media path(s), preserving catalog until next scan"
            );
            RenameAction::Skip
        }
    }
}

async fn notify_renamed_items(state: &AppState, affected_ids: &[i64]) {
    state.invalidate_media_read_cache().await;
    let updated_ids: Vec<String> = affected_ids
        .iter()
        .take(MAX_LIBRARY_CHANGED_ITEM_IDS)
        .map(ToString::to_string)
        .collect();
    broadcast_library_changed(state, &[], &[], &updated_ids, &[]);
}

/// Handle a same-library `Renamed { from -> to }` event atomically by updating
/// stored `path` values in PostgreSQL inside one transaction (preserving version
/// IDs, `user_item_data`, playlists, and collections), then triggering an
/// incremental scan on the destination for any sidecar/metadata updates.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_renamed_fs_event(
    state: &AppState,
    library_id: i64,
    from: &Path,
    to: &Path,
    pending_scans: &tokio::sync::Mutex<PendingScanQueue>,
    scan_notify: &tokio::sync::Notify,
    deleted_media_tx: &mpsc::Sender<DeletedMediaEvent>,
    delete_retries: &mut std::collections::VecDeque<PendingDeleteRetry>,
    mount_protection: &SharedMountProtection,
    next_backoff_warning: &mut Instant,
) {
    if skip_backed_off_path(mount_protection, from, next_backoff_warning)
        || skip_backed_off_path(mount_protection, to, next_backoff_warning)
    {
        return;
    }
    state.unmark_recently_deleted_path(library_id, to);
    let action = prepare_rename(state, library_id, from, to, pending_scans, mount_protection).await;
    if matches!(
        action,
        RenameAction::DeleteSource | RenameAction::DeleteAndRescan
    ) {
        handle_deleted_fs_event(
            state,
            Some(library_id),
            from,
            pending_scans,
            scan_notify,
            deleted_media_tx,
            delete_retries,
            0,
            mount_protection,
        )
        .await;
    }
    if matches!(
        action,
        RenameAction::RescanDestination | RenameAction::DeleteAndRescan
    ) {
        queue_incremental_scan_request(pending_scans, library_id, to.to_path_buf()).await;
        scan_notify.notify_one();
    }
}

fn is_sidecar_file(path: &Path) -> bool {
    emby_scanner::formats::is_nfo_file(path)
        || emby_scanner::formats::is_subtitle_file(path)
        || emby_scanner::formats::is_image_file(path)
}

/// Unified realtime deletion handler shared by CloudDrive2 push events and
/// native filesystem watchers, enforcing mount health, delete-ratio safety
/// ceilings, library-scoped echo suppression, and bounded retries on DB errors.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_deleted_fs_event(
    state: &AppState,
    library_id: Option<i64>,
    path: &Path,
    pending_scans: &tokio::sync::Mutex<PendingScanQueue>,
    scan_notify: &tokio::sync::Notify,
    deleted_media_tx: &mpsc::Sender<DeletedMediaEvent>,
    delete_retries: &mut std::collections::VecDeque<PendingDeleteRetry>,
    attempt: u8,
    mount_protection: &SharedMountProtection,
) {
    if let Some(lib_id) = library_id
        && state.was_recently_deleted_by_app(lib_id, path)
    {
        debug!(
            library_id = %lib_id,
            path = %path.display(),
            "Silently ignoring echoed delete for recently app-deleted path"
        );
        return;
    }

    // This also covers unindexed sidecars, whose parent would otherwise be
    // probed without going through the indexed item's mount checks.
    if path_backed_off(mount_protection, path) {
        debug!(path = %path.display(), "Skipping delete during mount probe backoff");
        return;
    }

    let outcome = remove_deleted_media_item(state, library_id, path, mount_protection, None).await;
    let directory_library = match outcome {
        DeletedMediaRemovalOutcome::Removed(removed) => {
            emit_deleted_media_event(state, deleted_media_tx, removed).await;
            return;
        }
        DeletedMediaRemovalOutcome::Failed(error) => {
            warn!(
                path = %path.display(),
                attempt,
                %error,
                "Realtime media deletion hit a database error; scheduling bounded retry"
            );
            enqueue_delete_retry(
                delete_retries,
                library_id,
                path.to_path_buf(),
                attempt.saturating_add(1),
            );
            return;
        }
        DeletedMediaRemovalOutcome::BlockedByMountProtection => return,
        DeletedMediaRemovalOutcome::DirectoryContainer { library_id } => library_id,
        DeletedMediaRemovalOutcome::NotIndexed => {
            let Some(lib_id) = library_id else {
                return;
            };
            if emby_scanner::formats::is_media_file(path) {
                return;
            }
            if is_sidecar_file(path) {
                if let Ok(true) = sidecar_parent_exists(state, lib_id, path, mount_protection).await
                {
                    queue_incremental_scan_request(pending_scans, lib_id, path.to_path_buf()).await;
                    scan_notify.notify_one();
                }
                return;
            }
            lib_id
        }
    };
    handle_deleted_directory_event(
        state,
        directory_library,
        path,
        deleted_media_tx,
        delete_retries,
        attempt,
        mount_protection,
    )
    .await;
}

/// The caller holds the library's async scan lock from the inventory read
/// through commit. The shared synchronous mutex only protects memory updates.
struct DeleteBudgetGuard {
    protection: SharedMountProtection,
    library_id: i64,
    remaining: usize,
}

impl DeleteBudgetGuard {
    fn reserve(
        protection: &SharedMountProtection,
        library_id: i64,
        existing: usize,
        requested: usize,
        rt: &RuntimeConfig,
        allow_mass_delete: bool,
        roots: &[RootInventory],
    ) -> Result<Self, String> {
        let remaining = with_mount_protection(protection, |guard| {
            if !guard.delete_settings_ready {
                return Err("Persisted deletion protection settings unavailable".into());
            }
            let now = Instant::now();
            if !allow_mass_delete {
                guard.delete_breaker.check_roots(
                    library_id,
                    roots,
                    rt.scan_delete_protect_min_items,
                    rt.scan_delete_protect_max_ratio_percent,
                    now,
                )?;
            }
            guard.delete_breaker.reserve_delete_budget(
                library_id,
                existing,
                requested,
                rt.scan_delete_protect_min_items,
                rt.scan_delete_protect_max_ratio_percent,
                allow_mass_delete,
                now,
            )
        })?;
        Ok(Self {
            protection: Arc::clone(protection),
            library_id,
            remaining,
        })
    }

    fn commit(
        &mut self,
        requested: usize,
        cleanup: &items::DeletedMediaCleanup,
        roots: &[PathBuf],
    ) {
        let release = requested.min(self.remaining);
        self.remaining -= release;
        let losses = roots
            .iter()
            .filter_map(|root| {
                let count = cleanup
                    .media_paths
                    .iter()
                    .filter(|path| Path::new(path).starts_with(root))
                    .count();
                (count > 0).then(|| (root.clone(), count))
            })
            .collect();
        with_mount_protection(&self.protection, |guard| {
            let now = Instant::now();
            guard.delete_breaker.commit_delete_budget(
                self.library_id,
                release,
                cleanup.version_ids.len(),
                now,
            );
            guard
                .delete_breaker
                .record_root_losses(self.library_id, losses, now);
        });
    }
}

impl Drop for DeleteBudgetGuard {
    fn drop(&mut self) {
        if self.remaining > 0 {
            with_mount_protection(&self.protection, |guard| {
                guard
                    .delete_breaker
                    .release_delete_budget(self.library_id, self.remaining);
            });
        }
    }
}

struct RealtimeDeleteProtection<'a> {
    mount_protection: &'a SharedMountProtection,
    library_id: i64,
    root: PathBuf,
    roots: Vec<PathBuf>,
    scan_options: ScanOptions,
    allow_mass_delete: bool,
}

impl<'a> RealtimeDeleteProtection<'a> {
    async fn for_path(
        mount_protection: &'a SharedMountProtection,
        library: &LibraryRow,
        path: &Path,
    ) -> Option<Self> {
        let roots = configured_library_root_paths(&library.paths);
        let Some(root) = containing_library_root(&roots, path) else {
            warn!(
                library = %library.name,
                path = %path.display(),
                "Blocking realtime deletion outside configured library roots"
            );
            return None;
        };
        let allow_mass_delete =
            library_option_bool(&library.options, "LinlangAllowMassDelete", false);
        let blocked = with_mount_protection(mount_protection, |guard| {
            let now = Instant::now();
            if guard.probe_backoff.is_backed_off(root, now) {
                Some("mount probe backoff")
            } else if !allow_mass_delete && guard.delete_breaker.is_tripped(library.id, now) {
                Some("delete circuit breaker cooldown")
            } else {
                None
            }
        });
        if let Some(reason) = blocked {
            warn!(
                library = %library.name,
                path = %path.display(),
                reason,
                "Blocking realtime deletion"
            );
            return None;
        }

        let sentinel = library_mount_sentinel_file(&library.options);
        if let Err(reason) = check_scan_mounts(&roots, sentinel.as_deref(), mount_protection).await
        {
            warn!(
                library = %library.name,
                path = %path.display(),
                reason,
                "Blocking realtime deletion because library mount health check failed"
            );
            return None;
        }
        let options = effective_library_options(&library.options, &library.r#type);
        Some(Self {
            mount_protection,
            library_id: library.id,
            root: root.to_path_buf(),
            roots,
            scan_options: discovery_options(&options),
            allow_mass_delete,
        })
    }

    // Only NotFound confirms a deletion. A stale handle or a replacement file
    // must leave the indexed item intact.
    async fn path_is_missing(&self, path: &Path) -> bool {
        match probe_symlink_metadata(path).await {
            Err(error) if error.kind() == ErrorKind::NotFound => true,
            Err(error) => {
                if error.kind() == ErrorKind::TimedOut {
                    record_mount_failure(self.mount_protection, &self.root);
                }
                warn!(path = %path.display(), %error, "Cannot confirm realtime deletion");
                false
            }
            Ok(_) => {
                debug!(path = %path.display(), "Skipping deletion of a path still on disk");
                false
            }
        }
    }

    async fn has_media(&self, root: &Path) -> Option<bool> {
        root_contains_media(root, &self.scan_options)
            .await
            .inspect_err(|error| {
                record_mount_failure(self.mount_protection, root);
                warn!(root = %root.display(), %error, "Cannot confirm media under library root");
            })
            .ok()
    }

    async fn root_inventory(
        &self,
        state: &AppState,
        path: &Path,
        requested: usize,
        library_count: usize,
    ) -> anyhow::Result<Option<Vec<RootInventory>>> {
        if self.allow_mass_delete {
            return Ok(Some(Vec::new()));
        }
        let mut inventory = Vec::new();
        for root in &self.roots {
            let affected = path.starts_with(root);
            let Some(populated) = self.has_media(root).await else {
                return Ok(None);
            };
            if !affected && populated {
                continue;
            }
            let existing = if self.roots.len() == 1 {
                library_count
            } else {
                items::count_library_paths_under_prefix(
                    &state.db,
                    self.library_id,
                    &root.to_string_lossy(),
                )
                .await?
            };
            if existing > 0 && !populated {
                warn!(root = %root.display(), existing, "Blocking deletion under an empty mount");
                return Ok(None);
            }
            if affected {
                inventory.push(RootInventory {
                    root: root.clone(),
                    existing,
                    discovered: existing.saturating_sub(requested),
                    missing: requested,
                });
            }
        }
        Ok(Some(inventory))
    }

    async fn reserve(
        &self,
        state: &AppState,
        path: &Path,
        requested: usize,
    ) -> anyhow::Result<Option<DeleteBudgetGuard>> {
        if !ensure_delete_settings(state, self.mount_protection).await {
            return Ok(None);
        }
        let existing = count_library_physical_versions(&state.db, self.library_id).await?;
        let Some(roots) = self
            .root_inventory(state, path, requested, existing)
            .await?
        else {
            return Ok(None);
        };
        let rt = state.runtime_config.read().await;
        match DeleteBudgetGuard::reserve(
            self.mount_protection,
            self.library_id,
            existing,
            requested,
            &rt,
            self.allow_mass_delete,
            &roots,
        ) {
            Ok(budget) => Ok(Some(budget)),
            Err(reason) => {
                warn!(
                    library_id = self.library_id,
                    existing, requested, reason, "Blocking realtime deletion"
                );
                Ok(None)
            }
        }
    }

    async fn approve_file(
        &self,
        state: &AppState,
        path: &Path,
        directory_budget: Option<&mut DeleteBudgetGuard>,
    ) -> anyhow::Result<Option<DeleteBudgetGuard>> {
        if !self.path_is_missing(path).await {
            return Ok(None);
        }
        let Some(batch) = directory_budget else {
            return self.reserve(state, path, 1).await;
        };
        if batch.library_id != self.library_id || batch.remaining == 0 {
            return Ok(None);
        }
        if !self.allow_mass_delete && self.has_media(&self.root).await != Some(true) {
            return Ok(None);
        }
        // Transfer one slot so a failed or cancelled child releases it exactly once.
        batch.remaining -= 1;
        Ok(Some(DeleteBudgetGuard {
            protection: Arc::clone(self.mount_protection),
            library_id: self.library_id,
            remaining: 1,
        }))
    }
}

/// Check the entire directory against the library's rolling ceiling before
/// deleting any descendants, including when the candidate list spans pages.
pub(crate) async fn handle_deleted_directory_event(
    state: &AppState,
    library_id: i64,
    dir_path: &Path,
    deleted_media_tx: &mpsc::Sender<DeletedMediaEvent>,
    delete_retries: &mut std::collections::VecDeque<PendingDeleteRetry>,
    attempt: u8,
    mount_protection: &SharedMountProtection,
) {
    if let Err(error) = delete_directory_descendants(
        state,
        library_id,
        dir_path,
        deleted_media_tx,
        mount_protection,
    )
    .await
    {
        warn!(
            library_id, path = %dir_path.display(), %error,
            "Directory deletion failed, scheduling retry"
        );
        enqueue_delete_retry(
            delete_retries,
            Some(library_id),
            dir_path.to_path_buf(),
            attempt.saturating_add(1),
        );
    }
}

async fn delete_directory_descendants(
    state: &AppState,
    library_id: i64,
    dir_path: &Path,
    deleted_media_tx: &mpsc::Sender<DeletedMediaEvent>,
    mount_protection: &SharedMountProtection,
) -> anyhow::Result<()> {
    // Descendants borrow this approval and must not reacquire the scan lock.
    let scan_lock = state.library_scan_lock(library_id);
    let _mutation = scan_lock.lock().await;
    let prefix = dir_path.to_string_lossy();
    let direct_limit = crate::clouddrive_bridge::DIRECTORY_DELETE_DIRECT_LIMIT;
    let mut batch = items::list_library_paths_under_prefix(
        &state.db,
        library_id,
        &prefix,
        (direct_limit + 1) as i64,
    )
    .await?;
    // Determine truncation before filtering app-deleted paths.
    let truncated = batch.len() > direct_limit;
    batch.retain(|child| !state.was_recently_deleted_by_app(library_id, Path::new(child)));
    if batch.is_empty() && !truncated {
        return Ok(());
    }
    let Some(library) = libraries::get_by_id(&state.db, library_id).await? else {
        return Ok(());
    };
    if library.is_virtual() {
        return Ok(());
    }
    let Some(protection) =
        RealtimeDeleteProtection::for_path(mount_protection, &library, dir_path).await
    else {
        return Ok(());
    };
    if !protection.path_is_missing(dir_path).await {
        return Ok(());
    }
    let missing_count = if truncated {
        items::count_library_paths_under_prefix(&state.db, library_id, &prefix).await?
    } else {
        batch.len()
    };
    let Some(mut budget) = protection.reserve(state, dir_path, missing_count).await? else {
        return Ok(());
    };

    // New rows can appear between page reads. Never exceed the original approval.
    let max_pages = (missing_count / direct_limit.max(1)).saturating_add(4);
    for _ in 0..max_pages {
        let mut made_progress = false;
        for child in batch {
            if budget.remaining == 0 {
                return Ok(());
            }
            let path = Path::new(&child);
            if state.was_recently_deleted_by_app(library_id, path) {
                continue;
            }
            match remove_deleted_media_item(
                state,
                Some(library_id),
                path,
                mount_protection,
                Some(&mut budget),
            )
            .await
            {
                DeletedMediaRemovalOutcome::Removed(removed) => {
                    made_progress = true;
                    emit_deleted_media_event(state, deleted_media_tx, removed).await;
                }
                DeletedMediaRemovalOutcome::Failed(error) => anyhow::bail!(error),
                DeletedMediaRemovalOutcome::BlockedByMountProtection => return Ok(()),
                DeletedMediaRemovalOutcome::NotIndexed
                | DeletedMediaRemovalOutcome::DirectoryContainer { .. } => {}
            }
        }
        if !truncated || !made_progress || budget.remaining == 0 {
            break;
        }
        batch = items::list_library_paths_under_prefix(
            &state.db,
            library_id,
            &prefix,
            direct_limit as i64,
        )
        .await?;
    }
    Ok(())
}

pub(crate) enum DeletedMediaRemovalOutcome {
    Removed(DeletedMediaEvent),
    DirectoryContainer { library_id: i64 },
    NotIndexed,
    BlockedByMountProtection,
    Failed(String),
}

fn is_directory_container(item_type: &str) -> bool {
    matches!(item_type, "Series" | "Season" | "Folder" | "BoxSet")
}

async fn lookup_deleted_media_row(
    state: &AppState,
    library_id: Option<i64>,
    path_str: &str,
) -> Result<Option<emby_db::models::MediaItemRow>, DeletedMediaRemovalOutcome> {
    let row = match library_id {
        Some(library_id) => {
            emby_db::repo::items::get_by_path_in_library(&state.db, library_id, path_str).await
        }
        None => emby_db::repo::items::get_by_path(&state.db, path_str).await,
    };
    row.map_err(|error| {
        warn!("Failed to look up deleted media item {path_str}: {error}");
        DeletedMediaRemovalOutcome::Failed(error.to_string())
    })
}

async fn remove_deleted_media_item(
    state: &AppState,
    library_id: Option<i64>,
    path: &Path,
    mount_protection: &SharedMountProtection,
    directory_budget: Option<&mut DeleteBudgetGuard>,
) -> DeletedMediaRemovalOutcome {
    let path_str = path.to_string_lossy().to_string();
    let Some(row) = (match lookup_deleted_media_row(state, library_id, &path_str).await {
        Ok(row) => row,
        Err(outcome) => return outcome,
    }) else {
        return DeletedMediaRemovalOutcome::NotIndexed;
    };

    if is_directory_container(&row.r#type) {
        return DeletedMediaRemovalOutcome::DirectoryContainer {
            library_id: row.library_id,
        };
    }
    // Directory children already run inside their parent's mutation lock.
    // The path predicate also guards a lookup that predates lock acquisition.
    let _mutation = match &directory_budget {
        None => Some(state.library_scan_lock(row.library_id).lock_owned().await),
        Some(_) => None,
    };
    let library = match emby_db::repo::libraries::get_by_id(&state.db, row.library_id).await {
        Ok(Some(library)) if !library.is_virtual() => library,
        Ok(Some(_) | None) => return DeletedMediaRemovalOutcome::BlockedByMountProtection,
        Err(error) => {
            warn!(
                library_id = %row.library_id,
                path = %path_str,
                %error,
                "Blocking realtime media deletion because library metadata could not be loaded for mount protection"
            );
            return DeletedMediaRemovalOutcome::BlockedByMountProtection;
        }
    };
    let Some(protection) =
        RealtimeDeleteProtection::for_path(mount_protection, &library, path).await
    else {
        return DeletedMediaRemovalOutcome::BlockedByMountProtection;
    };
    let mut budget = match protection.approve_file(state, path, directory_budget).await {
        Ok(Some(budget)) => budget,
        Ok(None) => return DeletedMediaRemovalOutcome::BlockedByMountProtection,
        Err(error) => return DeletedMediaRemovalOutcome::Failed(error.to_string()),
    };

    let candidate = [(row.id, path_str.clone())];
    let cleanup = match items::delete_many_matching_paths(&state.db, &candidate).await {
        Ok(cleanup) => cleanup,
        Err(error) => {
            warn!("Failed to remove deleted item {path_str}: {error}");
            return DeletedMediaRemovalOutcome::Failed(error.to_string());
        }
    };

    // A concurrent removal or rename consumes no budget and owns no cleanup.
    if cleanup.version_ids.is_empty() {
        return DeletedMediaRemovalOutcome::NotIndexed;
    }
    budget.commit(1, &cleanup, &protection.roots);

    debug!("Auto-removed deleted file: {path_str}");
    remove_deleted_media_cache(state, &cleanup).await;
    if !state.is_library_import_active(row.library_id)
        && matches!(row.r#type.as_str(), "Movie" | "Episode")
    {
        state.emit_webhook(emby_core::webhook::WebhookEvent::LibraryDeleted {
            library_id: row.library_id,
            items: vec![row.to_deleted_webhook_summary()],
        });
    }
    DeletedMediaRemovalOutcome::Removed(DeletedMediaEvent {
        library_id: row.library_id,
        item_id: row.id,
        season_id: row.season_id,
        series_id: row.series_id,
    })
}

pub(crate) struct ScheduledLibraryRefresh {
    pub(crate) interval_days: u64,
    pub(crate) task: tokio::task::JoinHandle<()>,
}

pub(crate) async fn reconcile_scheduled_refreshes(
    state: &AppState,
    scheduled: &mut std::collections::HashMap<i64, ScheduledLibraryRefresh>,
    shutdown_rx: &watch::Receiver<bool>,
) {
    let libraries = match emby_db::repo::libraries::get_all(&state.db).await {
        Ok(libraries) => libraries,
        Err(error) => {
            warn!("Cannot reconcile automatic library refresh schedules: {error}");
            return;
        }
    };
    let desired: std::collections::HashMap<i64, u64> = libraries
        .into_iter()
        .filter(|library| !library.is_virtual())
        .filter_map(|library| {
            let days = library
                .options
                .get("AutomaticRefreshIntervalDays")
                .and_then(|value| value.as_i64())?;
            let days = u64::try_from(days).ok().filter(|days| *days > 0)?;
            Some((library.id, days))
        })
        .collect();

    let existing_ids: Vec<i64> = scheduled.keys().copied().collect();
    for library_id in existing_ids {
        let keep = desired.get(&library_id).is_some_and(|days| {
            scheduled
                .get(&library_id)
                .is_some_and(|entry| entry.interval_days == *days)
        });
        if !keep && let Some(entry) = scheduled.remove(&library_id) {
            entry.task.abort();
        }
    }

    for (library_id, interval_days) in desired {
        if scheduled.contains_key(&library_id) {
            continue;
        }
        let Some(interval_secs) = interval_days.checked_mul(86_400) else {
            warn!("Automatic refresh interval is too large for library {library_id}");
            continue;
        };
        let event_tx = state.fs_event_tx.clone();
        let mut task_shutdown_rx = shutdown_rx.clone();
        let task = tokio::spawn(async move {
            let interval = Duration::from_secs(interval_secs);
            loop {
                tokio::select! {
                    _ = wait_for_shutdown(&mut task_shutdown_rx) => break,
                    _ = tokio::time::sleep(interval) => {}
                }
                info!("AutomaticRefresh: triggering scheduled scan for library {library_id}");
                if event_tx
                    .send(FsEvent {
                        library_id: Some(library_id),
                        path: PathBuf::from("/"),
                        kind: emby_core::state::FsEventKind::ManualRefresh,
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        scheduled.insert(
            library_id,
            ScheduledLibraryRefresh {
                interval_days,
                task,
            },
        );
    }
}

fn scan_is_cancelled(cancel_rx: &Option<watch::Receiver<bool>>) -> bool {
    cancel_rx.as_ref().is_some_and(|rx| *rx.borrow())
}

struct IncrementalRoot<'a> {
    path: &'a Path,
    canonical: Option<PathBuf>,
    exists: bool,
}

async fn incremental_root<'a>(
    root: &'a Path,
    protection: &SharedMountProtection,
) -> Option<IncrementalRoot<'a>> {
    let exists = match probe_with_backoff(protection, root, root, probe_metadata(root)).await {
        Ok(meta) => meta.is_dir(),
        Err(error) if error.kind() == ErrorKind::NotFound => false,
        Err(_) => return None,
    };
    let canonical = probe_with_backoff(protection, root, root, probe_canonical_path(root))
        .await
        .ok();
    (!path_backed_off(protection, root)).then_some(IncrementalRoot {
        path: root,
        canonical,
        exists,
    })
}

async fn incremental_candidate(
    roots: &[IncrementalRoot<'_>],
    path: &Path,
    protection: &SharedMountProtection,
) -> Option<ScanTarget> {
    // Watchers may deliver the canonical spelling of a configured symlink.
    let root = roots
        .iter()
        .filter(|r| {
            path.starts_with(r.path) || r.canonical.as_ref().is_some_and(|p| path.starts_with(p))
        })
        .max_by_key(|r| r.path.components().count())
        .map_or(path, |r| r.path);
    let parent = path.parent().unwrap_or(path);
    let (dir, vanished) =
        match probe_with_backoff(protection, root, path, probe_symlink_metadata(path)).await {
            Ok(meta) if meta.is_dir() => (path, false),
            Ok(_) => (parent, false),
            Err(error) if error.kind() == ErrorKind::NotFound => (parent, true),
            Err(_) => return None,
        };
    let canonical = canonicalize_existing_ancestor(dir, root, protection)
        .await
        .ok()?;
    let (matched, candidate) = roots
        .iter()
        .filter_map(|r| {
            rebase_watcher_directory_with_canonical(
                r.path,
                r.canonical.as_deref(),
                dir,
                canonical.as_deref(),
            )
            .map(|candidate| (r, candidate))
        })
        .max_by_key(|(r, _)| r.path.components().count())?;

    // Never climb from a vanished subdirectory to a recursive root scan.
    if vanished && matched.exists {
        if !is_sidecar_file(path) {
            return None;
        }
        let exists = probe_with_backoff(
            protection,
            matched.path,
            &candidate,
            probe_path_exists(&candidate),
        )
        .await
        .ok()?;
        if !exists {
            return None;
        }
    }
    if candidate == matched.path {
        Some(ScanTarget::ShallowDir(candidate))
    } else {
        Some(ScanTarget::RecursiveDir(candidate))
    }
}

/// Reduce filesystem changes to the smallest set of containing directories.
#[cfg(test)]
pub(crate) async fn incremental_scan_targets_async(
    library_paths: &[PathBuf],
    changed_paths: &HashSet<PathBuf>,
    protection: &SharedMountProtection,
) -> Vec<ScanTarget> {
    let roots = collect_incremental_roots(library_paths, protection).await;
    incremental_scan_targets_for_roots(&roots, changed_paths, protection).await
}

async fn collect_incremental_roots<'a>(
    library_paths: &'a [PathBuf],
    protection: &SharedMountProtection,
) -> Vec<IncrementalRoot<'a>> {
    let mut roots = Vec::with_capacity(library_paths.len());
    for root in library_paths {
        if let Some(root) = incremental_root(root, protection).await {
            roots.push(root);
        }
    }
    roots
}

async fn incremental_scan_targets_for_roots(
    roots: &[IncrementalRoot<'_>],
    changed_paths: &HashSet<PathBuf>,
    protection: &SharedMountProtection,
) -> Vec<ScanTarget> {
    if roots.is_empty() {
        return Vec::new();
    }
    let mut recursive_candidates = std::collections::HashSet::new();
    let mut shallow_candidates = std::collections::HashSet::new();

    for path in changed_paths {
        match incremental_candidate(roots, path, protection).await {
            Some(ScanTarget::ShallowDir(dir)) => {
                shallow_candidates.insert(dir);
            }
            Some(ScanTarget::RecursiveDir(dir)) => {
                recursive_candidates.insert(dir);
            }
            None => {}
        }
    }

    let minimized_recursive = minimize_scan_candidates(recursive_candidates);
    let mut targets: Vec<ScanTarget> = minimized_recursive
        .iter()
        .cloned()
        .map(ScanTarget::RecursiveDir)
        .collect();

    let mut shallow_sorted: Vec<PathBuf> = shallow_candidates.into_iter().collect();
    shallow_sorted.sort();
    for dir in shallow_sorted {
        if minimized_recursive.iter().any(|rec| dir.starts_with(rec)) {
            continue;
        }
        targets.push(ScanTarget::ShallowDir(dir));
    }
    targets.retain(|target| !path_backed_off(protection, target.path()));
    targets.sort_by(|a, b| a.path().cmp(b.path()));
    targets
}

/// Rebase watcher-reported sidecar paths onto the configured library root spelling
/// so symlinked library roots match discovered local sidecar paths identically.
async fn rebase_changed_sidecars_for_roots(
    roots: &[IncrementalRoot<'_>],
    changed_sidecars: &HashSet<PathBuf>,
    protection: &SharedMountProtection,
) -> HashSet<PathBuf> {
    let mut rebased = HashSet::with_capacity(changed_sidecars.len());
    for path in changed_sidecars {
        if roots.iter().any(|r| path.starts_with(r.path)) {
            rebased.insert(path.clone());
            continue;
        }
        let Some(file_name) = path.file_name() else {
            rebased.insert(path.clone());
            continue;
        };
        let parent = path.parent().unwrap_or(path);
        let root = roots
            .iter()
            .filter(|r| {
                path.starts_with(r.path)
                    || r.canonical.as_ref().is_some_and(|p| path.starts_with(p))
            })
            .max_by_key(|r| r.path.components().count())
            .map_or(path.as_path(), |r| r.path);
        let canonical_parent = canonicalize_existing_ancestor(parent, root, protection)
            .await
            .ok()
            .flatten();
        if let Some(rebased_dir) = roots
            .iter()
            .filter_map(|r| {
                rebase_watcher_directory_with_canonical(
                    r.path,
                    r.canonical.as_deref(),
                    parent,
                    canonical_parent.as_deref(),
                )
                .map(|dir| (r, dir))
            })
            .max_by_key(|(r, _)| r.path.components().count())
            .map(|(_, dir)| dir)
        {
            rebased.insert(rebased_dir.join(file_name));
        } else {
            rebased.insert(path.clone());
        }
    }
    rebased
}

#[cfg(test)]
pub(crate) async fn incremental_scan_paths_async(
    library_paths: &[PathBuf],
    changed_paths: &std::collections::HashSet<PathBuf>,
) -> Vec<PathBuf> {
    let protection = Arc::new(std::sync::Mutex::new(MountProtectionState::new()));
    incremental_scan_targets_async(library_paths, changed_paths, &protection)
        .await
        .into_iter()
        .map(|target| target.path().to_path_buf())
        .collect()
}

async fn probe_canonical_path(path: &Path) -> std::io::Result<PathBuf> {
    run_mount_probe_with_timeout(
        MOUNT_PROBE_TIMEOUT,
        "canonical path",
        tokio::fs::canonicalize(path),
    )
    .await
}

async fn canonicalize_existing_ancestor(
    path: &Path,
    root: &Path,
    protection: &SharedMountProtection,
) -> std::io::Result<Option<PathBuf>> {
    let mut tail = Vec::new();
    for ancestor in path.ancestors() {
        match probe_with_backoff(protection, root, ancestor, probe_canonical_path(ancestor)).await {
            Ok(mut canonical) => {
                for component in tail.into_iter().rev() {
                    canonical.push(component);
                }
                return Ok(Some(canonical));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if let Some(name) = ancestor.file_name() {
            tail.push(name.to_os_string());
        } else {
            break;
        }
    }
    Ok(None)
}

fn rebase_watcher_directory_with_canonical(
    root: &Path,
    canonical_root: Option<&Path>,
    changed_directory: &Path,
    canonical_changed: Option<&Path>,
) -> Option<PathBuf> {
    if changed_directory.starts_with(root) {
        return Some(changed_directory.into());
    }

    #[cfg(target_os = "macos")]
    {
        let var_root = Path::new("/var");
        let private_var_root = Path::new("/private/var");
        let alias_root = if let Ok(relative_root) = root.strip_prefix(var_root) {
            private_var_root.join(relative_root)
        } else if let Ok(relative_root) = root.strip_prefix(private_var_root) {
            var_root.join(relative_root)
        } else {
            root.into()
        };

        if alias_root != root {
            if let Ok(relative) = changed_directory.strip_prefix(&alias_root) {
                return Some(root.join(relative));
            }
        }
    }

    let normalized_root = canonical_root?;
    let normalized_changed = canonical_changed?;
    normalized_changed
        .strip_prefix(normalized_root)
        .ok()
        .map(|relative| root.join(relative))
}

fn minimize_scan_candidates(candidates: std::collections::HashSet<PathBuf>) -> Vec<PathBuf> {
    let mut candidates: Vec<_> = candidates.into_iter().collect();
    candidates.sort_by(|left, right| {
        left.components()
            .count()
            .cmp(&right.components().count())
            .then_with(|| left.cmp(right))
    });

    let mut minimized = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        if minimized
            .iter()
            .any(|parent: &PathBuf| candidate.starts_with(parent))
        {
            continue;
        }
        minimized.push(candidate);
    }
    minimized
}

/// Discover `tvshow.nfo` / `season.nfo` and folder-level artwork (`poster.*`,
/// `fanart.*`, `clearlogo.*`, `banner.*`, `thumb.*`, `landscape.*`, etc.) in a
/// TV Series or Season directory.
async fn discover_tv_folder_local_metadata(
    dir: &Path,
    item_type: &str,
) -> std::io::Result<FolderLocalAssets> {
    let expected_nfo = if item_type.eq_ignore_ascii_case("Series") {
        "tvshow.nfo"
    } else if item_type.eq_ignore_ascii_case("Season") {
        "season.nfo"
    } else {
        return Ok((None, Vec::new()));
    };
    let mut entries =
        run_mount_probe_with_timeout(MOUNT_PROBE_TIMEOUT, "TV folder", tokio::fs::read_dir(dir))
            .await?;
    let mut nfo_path = None;
    let mut image_paths = Vec::new();
    while let Some(entry) =
        run_mount_probe_with_timeout(MOUNT_PROBE_TIMEOUT, "TV folder entry", entries.next_entry())
            .await?
    {
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if nfo_path.is_none() && file_name.eq_ignore_ascii_case(expected_nfo) {
            nfo_path = Some(path);
            continue;
        }
        let is_image = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "jpg" | "jpeg" | "png" | "webp" | "tbn" | "bmp" | "gif"
                )
            });
        if !is_image {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let is_folder_art = matches!(
            stem.as_str(),
            "poster"
                | "folder"
                | "cover"
                | "default"
                | "movie"
                | "show"
                | "fanart"
                | "backdrop"
                | "extrafanart"
                | "clearlogo"
                | "logo"
                | "thumb"
                | "landscape"
                | "banner"
                | "clearart"
                | "art"
                | "disc"
                | "discart"
        ) || stem.starts_with("fanart")
            || stem.starts_with("backdrop")
            || (item_type.eq_ignore_ascii_case("Season")
                && (stem.starts_with("season") && stem.contains("poster")));
        if is_folder_art {
            image_paths.push(path);
        }
    }
    image_paths.sort();
    Ok((nfo_path, image_paths))
}

pub(crate) fn existing_item_needs_metadata_refresh(
    is_incremental_scan: bool,
    not_scraped: bool,
    missing_images: bool,
    missing_tvdb_crosswalk: bool,
    has_local_nfo: bool,
    has_local_images: bool,
) -> bool {
    if is_incremental_scan {
        (not_scraped && has_local_nfo) || (missing_images && has_local_images)
    } else {
        not_scraped || missing_images || missing_tvdb_crosswalk
    }
}

fn collapse_incremental_target_dir(path: &Path) -> PathBuf {
    let looks_like_media_or_sidecar = emby_scanner::formats::is_media_file(path)
        || emby_scanner::formats::is_nfo_file(path)
        || emby_scanner::formats::is_subtitle_file(path)
        || emby_scanner::formats::is_image_file(path);
    if looks_like_media_or_sidecar {
        path.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| path.to_path_buf())
    } else {
        path.to_path_buf()
    }
}

async fn check_scan_mounts(
    roots: &[PathBuf],
    sentinel: Option<&str>,
    mount_protection: &SharedMountProtection,
) -> Result<(), String> {
    // A successful probe must never erase a concurrent failure. Check every
    // root before issuing I/O and once more after the final await.
    let check_backoff = || {
        with_mount_protection(mount_protection, |guard| {
            let now = Instant::now();
            for root in roots {
                if guard.probe_backoff.is_path_backed_off(root, now) {
                    return Err(format!("Mount probe backoff active for {}", root.display()));
                }
            }
            Ok(())
        })
    };
    check_backoff()?;
    for root in roots {
        if let Err(reason) = check_library_mount_health(std::slice::from_ref(root), sentinel).await
        {
            record_mount_failure(mount_protection, root);
            return Err(reason);
        }
    }
    check_backoff()
}

pub(crate) fn discovery_options(options: &serde_json::Value) -> ScanOptions {
    ScanOptions {
        ignore_hidden: library_option_bool(options, "IgnoreHiddenFiles", false),
        ignore_extensions: options
            .get("IgnoreFileExtensions")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .map(String::from)
            .collect(),
        sample_ignore_size: options
            .get("SampleIgnoreSize")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0),
    }
}

/// Settings shared by discovery, reconciliation and background enrichment for one library.
struct LibraryScan {
    protection: SharedMountProtection,
    delete_settings_ready: bool,
    scan_start_generation: u64,
    state: AppState,
    lib: LibraryRow,
    library_paths: Vec<PathBuf>,
    managed_subtitles_dir: PathBuf,
    opts: serde_json::Value,
    cancel_rx: Option<watch::Receiver<bool>>,
    is_incremental_scan: bool,
    changed_sidecars: HashSet<PathBuf>,
    skip_enrichment: bool,
    refresh_metadata: bool,
    extract_media_info: bool,
    detect_markers_after_scan: bool,
    extract_previews_after_scan: bool,
    central_mediainfo_dir_exists: bool,
    read_series_local_metadata: bool,
    tvdb_available: bool,
    enhancements: EnhancementConfig,
    provider_bundle: ProviderBundle,
    metadata_lang: String,
    proxy_url: Option<String>,
}

struct ReconciliationPlan {
    candidates: Vec<(i64, String)>,
    roots: Vec<RootInventory>,
}

#[derive(Default)]
struct ScanChanges {
    inserted: usize,
    inserted_ids: Vec<i64>,
    updated_count: usize,
    updated_ids: Vec<i64>,
    removed_count: usize,
    removed_ids_list: Vec<i64>,
    new_entity_ids: HashSet<i64>,
    skip_enrichment_new_ids: Vec<i64>,
    touched_series_ids: HashSet<i64>,
}

/// 扫描媒体库，把发现的文件写入数据库，并触发后续自动处理。
#[cfg(test)]
pub(crate) async fn run_library_scan(
    state: &emby_core::state::AppState,
    library_id: Option<i64>,
    incremental_paths: Option<&std::collections::HashSet<PathBuf>>,
    skip_enrichment: bool,
    include_active_imports: bool,
    cancel_rx: Option<watch::Receiver<bool>>,
    mount_protection: Option<&SharedMountProtection>,
) -> anyhow::Result<()> {
    run_library_scan_with_sidecars(
        state,
        library_id,
        incremental_paths,
        None,
        skip_enrichment,
        include_active_imports,
        cancel_rx,
        mount_protection,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_library_scan_with_sidecars(
    state: &emby_core::state::AppState,
    library_id: Option<i64>,
    incremental_paths: Option<&std::collections::HashSet<PathBuf>>,
    extra_changed_sidecars: Option<&std::collections::HashSet<PathBuf>>,
    skip_enrichment: bool,
    include_active_imports: bool,
    cancel_rx: Option<watch::Receiver<bool>>,
    mount_protection: Option<&SharedMountProtection>,
) -> anyhow::Result<()> {
    if scan_is_cancelled(&cancel_rx) {
        return Ok(());
    }

    // Collect changed `.nfo` and local artwork paths from both direct incremental
    // event paths and any sidecars preserved prior to directory-burst collapse.
    let mut changed_sidecars = extra_changed_sidecars.cloned().unwrap_or_default();
    if let Some(paths) = incremental_paths {
        for path in paths {
            if emby_scanner::formats::is_nfo_file(path)
                || emby_scanner::formats::is_image_file(path)
            {
                changed_sidecars.insert(path.clone());
            }
        }
    }

    // 获取要扫描的媒体库列表
    let libs = libraries::get_all(&state.db).await?;
    let targets: Vec<_> = if let Some(lid) = library_id {
        libs.into_iter().filter(|l| l.id == lid).collect()
    } else {
        libs
    }
    .into_iter()
    .filter(|library| !library.is_virtual())
    .filter(|library| include_active_imports || !state.is_library_import_active(library.id))
    .collect();

    // 读取运行时配置
    let rt = state.runtime_config.read().await.clone();
    let protection = mount_protection
        .cloned()
        .unwrap_or_else(|| Arc::new(std::sync::Mutex::new(MountProtectionState::new())));
    for lib in targets {
        if scan_is_cancelled(&cancel_rx) {
            info!(
                "Library scan cancelled before starting library {}",
                lib.name
            );
            break;
        }
        scan_single_library(
            state,
            lib,
            incremental_paths,
            &changed_sidecars,
            skip_enrichment,
            &cancel_rx,
            &protection,
            &rt,
        )
        .await?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn scan_single_library(
    state: &AppState,
    lib: LibraryRow,
    incremental_paths: Option<&std::collections::HashSet<PathBuf>>,
    changed_sidecars: &HashSet<PathBuf>,
    skip_enrichment: bool,
    cancel_rx: &Option<watch::Receiver<bool>>,
    protection: &SharedMountProtection,
    rt: &RuntimeConfig,
) -> anyhow::Result<()> {
    if lib.is_virtual() {
        debug!(library = %lib.name, library_id = lib.id, "Skipping virtual library during scan");
        return Ok(());
    }
    let library_scan_lock = state.library_scan_lock(lib.id);
    let library_scan_guard = library_scan_lock.lock().await;

    let is_incremental_scan = incremental_paths.is_some();
    // Keep the entire configuration through reconciliation. Only recursive
    // discovery targets are minimized to avoid walking a nested mount twice.
    let library_paths = configured_library_root_paths(&lib.paths);

    if library_paths.is_empty() {
        warn!("Library {} has no paths configured", lib.name);
        return Ok(());
    }

    let effective_options = effective_library_options(&lib.options, &lib.r#type);
    let (scan_targets, rebased_sidecars) = match incremental_paths {
        Some(paths) => {
            let roots = collect_incremental_roots(&library_paths, protection).await;
            let resolved = incremental_scan_targets_for_roots(&roots, paths, protection).await;
            if resolved.is_empty() {
                debug!(
                    library = %lib.name,
                    library_id = %lib.id,
                    "Incremental scan had no surviving target paths; skipping without full-library fallback"
                );
                return Ok(());
            }
            let sidecars = if changed_sidecars.is_empty() {
                HashSet::new()
            } else {
                rebase_changed_sidecars_for_roots(&roots, changed_sidecars, protection).await
            };
            (resolved, sidecars)
        }
        None => {
            let targets = minimize_scan_candidates(library_paths.iter().cloned().collect())
                .into_iter()
                .map(ScanTarget::RecursiveDir)
                .collect();
            let sidecars = if changed_sidecars.is_empty() {
                HashSet::new()
            } else {
                let roots = collect_incremental_roots(&library_paths, protection).await;
                if roots.is_empty() {
                    changed_sidecars.clone()
                } else {
                    rebase_changed_sidecars_for_roots(&roots, changed_sidecars, protection).await
                }
            };
            (targets, sidecars)
        }
    };

    let scan = LibraryScan::new(
        state,
        lib,
        library_paths,
        effective_options,
        rt,
        skip_enrichment,
        cancel_rx.clone(),
        is_incremental_scan,
        rebased_sidecars,
        protection,
    )
    .await;
    if !is_incremental_scan && !scan.mounts_healthy().await {
        return Ok(());
    }
    scan.run(scan_targets, library_scan_guard).await
}

impl LibraryScan {
    #[allow(clippy::too_many_arguments)]
    async fn new(
        state: &AppState,
        lib: LibraryRow,
        library_paths: Vec<PathBuf>,
        effective_options: serde_json::Value,
        rt: &RuntimeConfig,
        skip_enrichment: bool,
        cancel_rx: Option<watch::Receiver<bool>>,
        is_incremental_scan: bool,
        changed_sidecars: HashSet<PathBuf>,
        protection: &SharedMountProtection,
    ) -> Self {
        let scan_start_generation =
            with_mount_protection(protection, |guard| guard.delete_breaker.generation(lib.id));
        let opts = &effective_options;
        let extract_media_info = should_extract_media_info_during_scan(skip_enrichment, opts);
        let refresh_metadata = !skip_enrichment
            && library_option_bool(opts, "LinlangRefreshMetadataDuringLibraryScan", true);
        let detect_markers_after_scan = !skip_enrichment
            && library_option_bool(opts, "EnableMarkerDetection", false)
            && library_option_bool(opts, "EnableMarkerDetectionDuringLibraryScan", false);
        let extract_previews_after_scan = !skip_enrichment
            && library_option_bool(opts, "EnableChapterImageExtraction", false)
            && library_option_bool(opts, "ExtractChapterImagesDuringLibraryScan", false);
        let central_mediainfo_dir_exists =
            probe_path_exists(&state.config.data_dir.join("mediainfo"))
                .await
                .unwrap_or(false);

        let cancel_rx = cancel_rx.unwrap_or_else(|| state.subscribe_job_shutdown());
        let (metadata_lang, provider_bundle) =
            crate::metadata_resume::scan_providers(state, rt, opts, cancel_rx.clone());
        let read_series_local_metadata =
            scrape_options_for_item(opts, "Series").read_local_metadata;
        Self {
            protection: Arc::clone(protection),
            delete_settings_ready: ensure_delete_settings(state, protection).await,
            scan_start_generation,
            state: state.clone(),
            lib,
            library_paths,
            managed_subtitles_dir: state.config.data_dir.join("subtitles"),
            opts: effective_options,
            cancel_rx: Some(cancel_rx),
            is_incremental_scan,
            changed_sidecars,
            skip_enrichment,
            refresh_metadata,
            extract_media_info,
            detect_markers_after_scan,
            extract_previews_after_scan,
            central_mediainfo_dir_exists,
            read_series_local_metadata,
            tvdb_available: emby_core::state::non_empty_config_value(rt.tvdb_api_key.clone())
                .is_some(),
            enhancements: rt.enhancements.clone().sanitized(),
            provider_bundle,
            metadata_lang,
            proxy_url: rt.http_proxy.clone(),
        }
    }

    fn pending_renames(&self) -> Vec<Arc<RenamePaths>> {
        with_mount_protection(&self.protection, |guard| {
            guard
                .pending_renames
                .get(&self.lib.id)
                .cloned()
                .unwrap_or_default()
        })
    }

    async fn discover(&self, scan_targets: Vec<ScanTarget>) -> anyhow::Result<ScanIngestion> {
        let lib = &self.lib;
        let opts = &self.opts;
        if self.is_incremental_scan {
            info!(
                "Incrementally scanning library: {} ({}) across {} changed target(s)",
                lib.name,
                lib.id,
                scan_targets.len()
            );
        } else {
            info!("Scanning library: {} ({})", lib.name, lib.id);
        }

        let scan_opts = discovery_options(opts);

        // EnableRealtimeMonitor — 已在 watcher 里处理，这里只记录
        let realtime = library_option_bool(opts, "EnableRealtimeMonitor", false);
        if !realtime {
            debug!("Library {}: realtime monitor disabled", lib.name);
        }

        // Stream discovered entries into a bounded queue. This lets a large
        // library scan overlap directory traversal with database ingestion
        // without retaining every DiscoveredItem in memory.
        let (scan_tx, mut scan_rx) = mpsc::channel(512);
        let scan_semaphore = self.state.io_semaphore.clone();
        let cancel_rx_for_walk = self.cancel_rx.clone();
        let roots = self.library_paths.clone();
        let protection = Arc::clone(&self.protection);
        let scan_task = tokio::spawn(async move {
            let mut errors = Vec::new();
            let mut timed_out_roots = HashSet::new();
            for target in scan_targets {
                if scan_tx.is_closed() || scan_is_cancelled(&cancel_rx_for_walk) {
                    break;
                }
                let root = scan_root_for_path(&roots, target.path());
                if timed_out_roots.contains(root) || path_backed_off(&protection, target.path()) {
                    errors.push(format!(
                        "Skipping backed-off path {}",
                        target.path().display()
                    ));
                    continue;
                }
                let mut batch = scan_targets_stream_with_options_cancelable(
                    std::slice::from_ref(&target),
                    Arc::clone(&scan_semaphore),
                    &scan_opts,
                    &scan_tx,
                    cancel_rx_for_walk.clone(),
                )
                .await?;
                if !batch.timed_out_directories.is_empty() {
                    record_mount_failure(&protection, root);
                    timed_out_roots.insert(root.to_path_buf());
                }
                errors.append(&mut batch.errors);
            }
            Ok::<_, emby_core::error::AppError>(errors)
        });

        let mut ingestion = ScanIngestion::new(self.extract_previews_after_scan);
        let mut batch = Vec::with_capacity(256);
        while scan_rx.recv_many(&mut batch, 256).await > 0 {
            if scan_is_cancelled(&self.cancel_rx) {
                break;
            }
            // The queued migration owns the destination and will rescan it.
            // Record it for inventory without creating a competing version.
            let moves = self.pending_renames();
            batch.retain(|item| {
                if moves.iter().any(|paths| paths.covers(&item.media_path)) {
                    ingestion
                        .scanned_paths
                        .push(item.media_path.to_string_lossy().into_owned());
                    return false;
                }
                true
            });
            if !batch.is_empty() {
                ingestion.ingest_batch(self, &mut batch).await?;
            }
        }
        drop(scan_rx);
        let mut errors = scan_task
            .await
            .map_err(|error| anyhow::anyhow!("Scanner task failed: {error}"))??;
        errors.append(&mut ingestion.errors);
        ingestion.errors = errors;
        Ok(ingestion)
    }

    async fn run(
        self,
        scan_targets: Vec<ScanTarget>,
        mutation: tokio::sync::MutexGuard<'_, ()>,
    ) -> anyhow::Result<()> {
        let lib = &self.lib;
        let ScanIngestion {
            mut changes,
            new_items,
            mut scanned_paths,
            errors,
            ..
        } = self.discover(scan_targets).await?;
        let discovered_count = scanned_paths.len();
        let scan_cancelled = scan_is_cancelled(&self.cancel_rx);
        let has_metadata_work = !new_items.is_empty();
        let metadata_work = new_items.finish().await?;
        info!(
            "Library {}: found {} media files, {} errors{}",
            lib.name,
            discovered_count,
            errors.len(),
            if scan_cancelled { " (cancelled)" } else { "" }
        );
        let scan_had_errors = !errors.is_empty();
        for err in &errors {
            warn!("Scan error: {err}");
        }
        scanned_paths.sort_unstable();
        scanned_paths.dedup();

        info!(
            "Library {}: inserted {} new items",
            lib.name, changes.inserted
        );
        self.finish_catalog(&scanned_paths, &mut changes, scan_had_errors)
            .await?;
        drop(scanned_paths);
        self.broadcast_changes(&mut changes);
        // Long-running provider and preview work does not use the discovery snapshot.
        drop(mutation);
        if !scan_is_cancelled(&self.cancel_rx) {
            self.enrich(changes, has_metadata_work.then_some(metadata_work))
                .await?;
        }
        Ok(())
    }

    async fn finish_catalog(
        &self,
        scanned_paths: &[String],
        changes: &mut ScanChanges,
        scan_had_errors: bool,
    ) -> anyhow::Result<()> {
        let state = &self.state;
        let lib = &self.lib;
        let reconciliation_blocked = if scan_is_cancelled(&self.cancel_rx) || scan_had_errors {
            warn!(library = %lib.name, "Skipping reconciliation after an incomplete scan");
            true
        } else if !self.delete_settings_ready {
            true
        } else if self.is_incremental_scan {
            false
        } else {
            // A retry or an administrative update may have changed the limits
            // since discovery began. Use the current settings for this decision.
            let rt = state.runtime_config.read().await.clone();
            !self.reconcile(scanned_paths, changes, &rt).await?
        };

        let deferred_orphan_prune =
            !reconciliation_blocked && state.take_tv_orphan_prune_needed(lib.id);
        if lib.r#type == "tvshows"
            && !reconciliation_blocked
            && (!self.is_incremental_scan || deferred_orphan_prune)
        {
            let orphaned_ids = remove_orphaned_tv_hierarchy(state, lib.id, None, None).await?;
            if !orphaned_ids.is_empty() {
                info!(
                    library = %lib.name,
                    removed = orphaned_ids.len(),
                    "Removed orphaned synthetic TV hierarchy items"
                );
                let remaining =
                    MAX_LIBRARY_CHANGED_ITEM_IDS.saturating_sub(changes.removed_ids_list.len());
                changes
                    .removed_ids_list
                    .extend(orphaned_ids.iter().take(remaining).copied());
                changes.removed_count += orphaned_ids.len();
            }
        }

        emby_db::repo::libraries::touch_scan(&state.db, lib.id).await?;
        emby_db::repo::items::refresh_library_item_counts(&state.db, lib.id).await?;
        state.invalidate_media_read_cache().await;
        if !self.is_incremental_scan
            && !reconciliation_blocked
            && !scan_had_errors
            && changes.removed_count == 0
            && !scan_is_cancelled(&self.cancel_rx)
        {
            with_mount_protection(&self.protection, |guard| {
                guard
                    .delete_breaker
                    .reset_library_if_generation(lib.id, self.scan_start_generation);
            });
        }
        Ok(())
    }

    async fn mounts_healthy(&self) -> bool {
        let sentinel = library_mount_sentinel_file(&self.opts);
        if let Err(reason) =
            check_scan_mounts(&self.library_paths, sentinel.as_deref(), &self.protection).await
        {
            error!(library = %self.lib.name, reason, "Mount check failed, preserving catalog");
            return false;
        }
        true
    }

    /// Returns false when a scan cannot confirm a complete reconciliation.
    async fn reconcile(
        &self,
        scanned_paths: &[String],
        changes: &mut ScanChanges,
        rt: &RuntimeConfig,
    ) -> anyhow::Result<bool> {
        let Some(pending) = self.pending_deletions(scanned_paths, rt).await? else {
            return Ok(false);
        };
        if !self.mounts_healthy().await || scan_is_cancelled(&self.cancel_rx) {
            return Ok(false);
        }
        if pending.candidates.is_empty() {
            return Ok(true);
        }

        let existing = count_library_physical_versions(&self.state.db, self.lib.id).await?;
        let allow_mass_delete = library_option_bool(&self.opts, "LinlangAllowMassDelete", false);
        let mut budget = match DeleteBudgetGuard::reserve(
            &self.protection,
            self.lib.id,
            existing,
            pending.candidates.len(),
            rt,
            allow_mass_delete,
            &pending.roots,
        ) {
            Ok(budget) => budget,
            Err(reason) => {
                warn!(library = %self.lib.name, reason, "Blocking full scan deletion");
                return Ok(false);
            }
        };
        self.remove_missing_items(&pending.candidates, &mut budget, changes, allow_mass_delete)
            .await
    }

    // Validate the entire keyset walk before deleting the first batch.
    // None indicates that protection blocked the pass, even if no IDs were collected.
    async fn pending_deletions(
        &self,
        scanned_paths: &[String],
        rt: &RuntimeConfig,
    ) -> anyhow::Result<Option<ReconciliationPlan>> {
        const PAGE_SIZE: i64 = 5_000;
        let lib = &self.lib;
        let pool = &self.state.db;
        let existing = count_library_physical_versions(pool, lib.id).await?;
        let allow_mass_delete = library_option_bool(&self.opts, "LinlangAllowMassDelete", false);
        let blocked = |missing: usize| {
            let result = with_mount_protection(&self.protection, |guard| {
                guard.delete_breaker.evaluate_full_scan_reconcile(
                    lib.id,
                    existing,
                    scanned_paths.len(),
                    missing,
                    rt.scan_delete_protect_min_items,
                    rt.scan_delete_protect_max_ratio_percent,
                    allow_mass_delete,
                    Instant::now(),
                )
            });
            if let Err(reason) = result {
                error!(
                    library = %lib.name,
                    library_id = lib.id,
                    existing,
                    discovered = scanned_paths.len(),
                    missing,
                    reason,
                    "Mass-deletion protection tripped, aborting reconciliation with zero deletions"
                );
                return true;
            }
            false
        };
        if scanned_paths.is_empty() && self.pending_renames().is_empty() && blocked(existing) {
            return Ok(None);
        }
        let mut roots = RootInventory::from_discovery(&self.library_paths, scanned_paths);
        let mut candidates = Vec::new();
        let mut cursor = None;
        loop {
            let page =
                items::list_library_physical_paths_after(pool, lib.id, cursor, PAGE_SIZE).await?;
            cursor = page.last().map(|(id, _)| *id);
            let page_len = page.len();
            let moves = self.pending_renames();
            for (id, path) in page {
                let missing = scanned_paths.binary_search(&path).is_err()
                    && !moves.iter().any(|paths| paths.covers(Path::new(&path)));
                RootInventory::observe_indexed(&mut roots, Path::new(&path), missing);
                if !missing {
                    continue;
                }
                if candidates.len() < MAX_RECONCILE_REMOVED_PATH_LOGS {
                    debug!("Queued deleted file for removal: {path}");
                } else if candidates.len() == MAX_RECONCILE_REMOVED_PATH_LOGS {
                    debug!("Additional removed paths omitted from debug logging during this scan");
                }
                candidates.push((id, path));
            }
            if blocked(candidates.len()) || scan_is_cancelled(&self.cancel_rx) {
                return Ok(None);
            }
            if (page_len as i64) < PAGE_SIZE {
                break;
            }
        }
        Ok(Some(ReconciliationPlan { candidates, roots }))
    }

    // A move can register during the keyset walk or the health and webhook
    // reads. Recheck at the write boundary without copying unaffected batches.
    fn eligible_deletions<'a>(&self, batch: &'a [(i64, String)]) -> Cow<'a, [(i64, String)]> {
        let moves = self.pending_renames();
        if moves.is_empty() {
            return Cow::Borrowed(batch);
        }
        Cow::Owned(
            batch
                .iter()
                .filter(|(_, path)| !moves.iter().any(|paths| paths.covers(Path::new(path))))
                .cloned()
                .collect(),
        )
    }

    async fn remove_missing_items(
        &self,
        pending: &[(i64, String)],
        budget: &mut DeleteBudgetGuard,
        changes: &mut ScanChanges,
        allow_mass_delete: bool,
    ) -> anyhow::Result<bool> {
        let state = &self.state;
        let lib = &self.lib;
        for batch in pending.chunks(SCAN_RECONCILE_DELETE_BATCH_SIZE) {
            let mut deleted_summaries: Vec<emby_core::webhook::DeletedItemSummary> = if state
                .has_deleted_webhook_subscribers()
                && !state.is_library_import_active(lib.id)
            {
                let ids: Vec<_> = batch.iter().map(|(id, _)| *id).collect();
                match items::get_by_ids(&state.db, &ids).await {
                    Ok(rows) => rows
                        .iter()
                        .filter(|row| {
                            matches!(
                                row.r#type.as_str(),
                                "Movie" | "Episode" | "Series" | "Season"
                            )
                        })
                        .map(emby_db::models::MediaItemRow::to_deleted_webhook_summary)
                        .collect(),
                    Err(error) => {
                        warn!(
                            library_id = %lib.id, %error,
                            "Failed to load item snapshots for library.deleted webhook"
                        );
                        Vec::new()
                    }
                }
            } else {
                Vec::new()
            };
            // Recheck immediately before each write, including after webhook reads.
            if !self.mounts_healthy().await || scan_is_cancelled(&self.cancel_rx) {
                return Ok(false);
            }
            if !allow_mass_delete
                && with_mount_protection(&self.protection, |guard| {
                    guard.delete_breaker.is_tripped(lib.id, Instant::now())
                })
            {
                warn!(
                    library_id = lib.id,
                    "Stopping reconciliation during delete cooldown"
                );
                return Ok(false);
            }
            let eligible = self.eligible_deletions(batch);
            let cleanup = items::delete_many_matching_paths(&state.db, &eligible).await?;
            budget.commit(batch.len(), &cleanup, &self.library_paths);
            changes.removed_count += cleanup.version_ids.len();
            let remaining =
                MAX_LIBRARY_CHANGED_ITEM_IDS.saturating_sub(changes.removed_ids_list.len());
            changes
                .removed_ids_list
                .extend(cleanup.version_ids.iter().take(remaining).copied());
            if cleanup.version_ids.len() != batch.len() {
                deleted_summaries.retain(|item| cleanup.version_ids.contains(&item.id));
            }
            remove_deleted_media_cache(state, &cleanup).await;
            if !deleted_summaries.is_empty() {
                state.emit_webhook(emby_core::webhook::WebhookEvent::LibraryDeleted {
                    library_id: lib.id,
                    items: deleted_summaries,
                });
            }
        }
        info!(
            "Library {}: removed {} deleted items",
            lib.name, changes.removed_count
        );
        Ok(changes.removed_count == pending.len())
    }

    fn broadcast_changes(&self, changes: &mut ScanChanges) {
        let state = &self.state;
        let lib = &self.lib;
        let inserted = changes.inserted;
        let removed_count = changes.removed_count;
        let updated_count = changes.updated_count;
        let skip_enrichment_new_ids = std::mem::take(&mut changes.skip_enrichment_new_ids);
        // ── LibraryChanged 广播（防抖：只在有实际变化时广播一次）────────
        // 不在每个 item 插入时广播，而是整个库扫描完成后统一广播一次
        // 这样大批量入库时也只触发一次客户端刷新
        if inserted > 0 || removed_count > 0 || updated_count > 0 {
            let added_ids = library_changed_item_ids(&changes.inserted_ids, inserted);
            let removed_ids = library_changed_item_ids(&changes.removed_ids_list, removed_count);
            let broadcast_updated_ids =
                library_changed_item_ids(&changes.updated_ids, updated_count);
            broadcast_library_changed(
                state,
                &added_ids,
                &removed_ids,
                &broadcast_updated_ids,
                &[lib.id.to_string()],
            );
            debug!(
                items_added = inserted,
                items_removed = removed_count,
                items_updated = updated_count,
                omitted_item_ids = inserted > added_ids.len()
                    || removed_count > removed_ids.len()
                    || updated_count > broadcast_updated_ids.len(),
                "Broadcast LibraryChanged"
            );
        }
        if !skip_enrichment_new_ids.is_empty() && !state.is_library_import_active(lib.id) {
            state.emit_scrobble_library_items(lib.id, skip_enrichment_new_ids.clone());
            state.emit_webhook(emby_core::webhook::WebhookEvent::LibraryNew {
                library_id: lib.id,
                item_ids: skip_enrichment_new_ids,
            });
        }
    }
}

pub(crate) fn library_changed_item_ids(ids: &[i64], change_count: usize) -> Vec<String> {
    if change_count > MAX_LIBRARY_CHANGED_ITEM_IDS {
        // `FoldersAddedTo` still identifies the library to refresh. Omitting
        // the massive detail list avoids cloning it once per WebSocket client.
        Vec::new()
    } else {
        ids.iter().map(ToString::to_string).collect()
    }
}

async fn remove_deleted_media_cache(
    state: &AppState,
    cleanup: &emby_db::repo::items::DeletedMediaCleanup,
) {
    for id in &cleanup.version_ids {
        state.invalidate_media_resource_kind(*id);
    }
    remove_deleted_media_artifacts(&state.config, &cleanup.version_ids, &cleanup.media_paths).await;
    if let Err(error) = emby_metadata::images::remove_unreferenced_image_paths(
        &state.db,
        &state.config.cache_dir,
        &cleanup.image_paths,
    )
    .await
    {
        warn!(%error, "Cannot remove deleted media artwork");
    }
}

fn build_external_subtitle_streams(
    subtitle_paths: &[PathBuf],
    video_stem: &str,
) -> Vec<serde_json::Value> {
    let mut streams = Vec::with_capacity(subtitle_paths.len());
    let video_stem_lower = video_stem.to_lowercase();
    for (idx, sub_path) in subtitle_paths.iter().enumerate() {
        let Some(ext) = sub_path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .filter(|e| !e.is_empty())
        else {
            continue;
        };
        let codec = match ext.as_str() {
            "srt" => "subrip",
            "vtt" => "webvtt",
            other => other,
        };
        let is_text = matches!(ext.as_str(), "srt" | "ass" | "ssa" | "vtt");
        let stem = sub_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let suffix = stem
            .to_lowercase()
            .strip_prefix(&video_stem_lower)
            .map(str::to_string)
            .unwrap_or_default();
        let tokens: Vec<&str> = suffix
            .split(['.', '_', '-'])
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .collect();
        let is_forced = tokens.iter().any(|t| matches!(*t, "forced" | "force"));
        let is_default = tokens.contains(&"default");
        let is_hi = tokens.iter().any(|t| matches!(*t, "sdh" | "hi" | "cc"));
        let language = tokens
            .iter()
            .copied()
            .find(|t| !matches!(*t, "forced" | "force" | "default" | "sdh" | "hi" | "cc"))
            .map(str::to_string);
        let display_title = sub_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Subtitle")
            .to_string();
        streams.push(serde_json::json!({
            "Index": idx as i32,
            "Type": "Subtitle",
            "Codec": codec,
            "DisplayTitle": display_title,
            "Path": sub_path.to_string_lossy(),
            "IsExternal": true,
            "IsDefault": is_default,
            "IsForced": is_forced,
            "IsHearingImpaired": is_hi,
            "IsTextSubtitleStream": is_text,
            "SupportsExternalStream": true,
            "DeliveryMethod": "External",
            "Language": language,
        }));
    }
    streams
}

pub(crate) async fn remove_orphaned_tv_hierarchy(
    state: &AppState,
    library_id: i64,
    candidate_seasons: Option<&[i64]>,
    candidate_series: Option<&[i64]>,
) -> anyhow::Result<Vec<i64>> {
    // Delete empty seasons first so they no longer keep an otherwise empty
    // series alive. Each pass atomically locks and re-verifies `NOT EXISTS`
    // inside PostgreSQL so a concurrent insert cannot be orphaned.
    let mut removed_ids = Vec::new();

    for (kind, candidates) in [("Season", candidate_seasons), ("Series", candidate_series)] {
        let cleanup =
            items::delete_orphaned_synthetic_tv_containers(&state.db, library_id, kind, candidates)
                .await?;
        if !cleanup.version_ids.is_empty() {
            removed_ids.extend(cleanup.version_ids.iter().copied());
            remove_deleted_media_cache(state, &cleanup).await;
        }
    }

    Ok(removed_ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{mount_movie_paths, mount_test_state, seed_mount_test_library_and_movies};

    #[test]
    fn dropping_a_pending_rename_removes_only_its_own_registration() {
        let protection = Arc::new(std::sync::Mutex::new(MountProtectionState::new()));
        let from = Path::new("/media/old");
        let to = Path::new("/media/new");
        let first = PendingRename::register(&protection, 1, from, to);
        let second = PendingRename::register(&protection, 1, from, to);
        let other = PendingRename::register(&protection, 2, from, to);
        drop(first);
        with_mount_protection(&protection, |guard| {
            let moves = &guard.pending_renames[&1];
            assert_eq!(moves.len(), 1);
            assert!(moves[0].covers(&from.join("movie.mkv")));
            assert!(moves[0].covers(&to.join("movie.mkv")));
            assert!(!moves[0].covers(Path::new("/media/older/movie.mkv")));
        });
        drop(second);
        with_mount_protection(&protection, |guard| {
            assert!(!guard.pending_renames.contains_key(&1));
            assert_eq!(guard.pending_renames[&2].len(), 1);
        });
        drop(other);
        with_mount_protection(&protection, |guard| {
            assert!(guard.pending_renames.is_empty())
        });
    }

    #[tokio::test]
    async fn scheduled_cleanup_has_a_deadline_only_after_shutdown() -> anyhow::Result<()> {
        use emby_core::jobs::JobCancellationRegistry;
        use futures_util::poll;

        let key = tasks::REFRESH_LIBRARY_TASK_KEY;
        for (reason, shutdown_at) in [
            (CancelReason::UserRequested, None),
            (CancelReason::ServerShutdown, Some(Duration::ZERO)),
            (CancelReason::UserRequested, Some(Duration::from_secs(2))),
        ] {
            let jobs = JobCancellationRegistry::new();
            let (mut cancel_rx, _guard) = jobs.register(key);
            let first_reason = cancel_rx.clone();
            let mut shutdown_rx = jobs.subscribe_shutdown();
            // Drive both timers with one virtual clock, without wall-clock sleeps.
            let (clock, mut now) = watch::channel(Duration::ZERO);
            let mut worker_clock = now.clone();
            let mut worker_cancel = cancel_rx.clone();
            let (cleaning, started) = oneshot::channel();
            let (cleaned, completed) = oneshot::channel();
            let cleanup_time = Duration::from_secs(4);
            let worker = async move {
                let _ = worker_cancel.wait_for(Option::is_some).await;
                let _ = cleaning.send(());
                let _ = worker_clock.wait_for(|&time| time >= cleanup_time).await;
                let _ = cleaned.send(());
                Ok(())
            };
            let sleep = |delay: Duration| {
                assert_eq!(shutdown_at, Some(*now.borrow()));
                assert_eq!(delay, Duration::from_secs(1));
                let deadline = *now.borrow() + delay;
                async move {
                    let _ = now.wait_for(|&time| time >= deadline).await;
                }
            };
            let supervisor =
                run_scheduled_worker(key, worker, &mut cancel_rx, &mut shutdown_rx, sleep);
            tokio::pin!(supervisor);
            assert!(poll!(&mut supervisor).is_pending());
            assert!(jobs.cancel(key, reason));
            assert!(poll!(&mut supervisor).is_pending());
            started.await?;

            if let Some(at) = shutdown_at {
                clock.send_replace(at);
                jobs.cancel_all(CancelReason::ServerShutdown);
                assert!(poll!(&mut supervisor).is_pending());
                clock.send_replace(at + Duration::from_millis(999));
                assert!(poll!(&mut supervisor).is_pending());
                clock.send_replace(at + Duration::from_secs(1));
            } else {
                clock.send_replace(Duration::from_secs(2));
                assert!(poll!(&mut supervisor).is_pending());
                clock.send_replace(cleanup_time);
            }
            let outcome = tokio::time::timeout(Duration::from_secs(1), supervisor).await?;
            assert_eq!(outcome, Ok(()));
            assert_eq!(completed.await.is_ok(), shutdown_at.is_none());
            assert_eq!(*first_reason.borrow(), Some(reason));
        }
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_global_refresh_still_scans_coalesced_filesystem_work() {
        for cancel_first in [true, false] {
            let pending = tokio::sync::Mutex::new(PendingScanQueue::new());
            let (cancel, cancel_rx) = watch::channel(false);
            let (completion, receiver) = oneshot::channel();
            let mut receiver = Some(receiver);
            let refresh = ScheduledRefresh {
                cancel_rx,
                completion,
            };
            queue_scan_request(&pending, None, Some(refresh)).await;
            if cancel_first {
                cancel.send_replace(true);
                drop(receiver.take());
            }
            let path = PathBuf::from("/media/new.mkv");
            queue_incremental_scan_request(&pending, 7, path).await;
            cancel.send_replace(true);
            drop(receiver);

            let request = take_scan_request(&pending).await.unwrap();
            assert_eq!(request.refresh.is_none(), cancel_first);
            assert!(request.library_id.is_none() && request.incremental_paths.is_none());
            let mut scanned = false;
            let flag = &mut scanned;
            let result = dispatch_scan(
                request.refresh,
                request.has_non_scheduled_work,
                |rx| async move {
                    assert!(rx.is_none());
                    *flag = true;
                    Ok(())
                },
            )
            .await;
            assert!(result.is_ok() && scanned);
            assert!(take_scan_request(&pending).await.is_none());
        }
    }

    #[tokio::test]
    async fn cancelled_exclusive_refresh_never_polls_the_scan() {
        let (completion, receiver) = oneshot::channel();
        let refresh = ScheduledRefresh {
            cancel_rx: watch::channel(false).1,
            completion,
        };
        drop(receiver);
        let result = dispatch_scan(Some(refresh), false, |_| async {
            panic!("exclusive refresh was already cancelled")
        })
        .await;
        assert!(result.is_ok());
    }

    #[test]
    fn failed_settings_read_blocks_even_an_override_but_absent_rows_use_defaults() {
        let protection = Arc::new(std::sync::Mutex::new(
            MountProtectionState::with_settings_loaded(false),
        ));
        let mut rt = RuntimeConfig::default();
        for allow in [false, true] {
            assert!(DeleteBudgetGuard::reserve(&protection, 1, 100, 1, &rt, allow, &[]).is_err());
        }
        rt.scan_delete_protect_min_items = 1;
        rt.scan_delete_protect_max_ratio_percent = 0;
        crate::apply_delete_settings(&mut rt, &Default::default());
        assert_eq!(rt.scan_delete_protect_min_items, 50);
        assert_eq!(rt.scan_delete_protect_max_ratio_percent, 20);
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn settings_retry_recovers_strict_limits_before_enabling_deletions() -> anyhow::Result<()>
    {
        let (_temp, mut state) = mount_test_state().await?;
        state.db = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&state.config.database_url)
            .await?;
        // Shadow the settings table on this connection only. The first read fails.
        sqlx::query("CREATE TEMP TABLE server_settings (key text)")
            .execute(&state.db)
            .await?;
        let protection = Arc::new(std::sync::Mutex::new(
            MountProtectionState::with_settings_loaded(false),
        ));
        assert!(!ensure_delete_settings(&state, &protection).await);
        assert!(!with_mount_protection(&protection, |g| g.delete_settings_ready));
        sqlx::query("ALTER TABLE pg_temp.server_settings ADD COLUMN value text")
            .execute(&state.db)
            .await?;
        sqlx::query(
            "INSERT INTO pg_temp.server_settings VALUES
             ('scan_delete_protect_min_items', '1'),
             ('scan_delete_protect_max_ratio_percent', '5')",
        )
        .execute(&state.db)
        .await?;
        assert!(ensure_delete_settings(&state, &protection).await);
        let rt = state.runtime_config.read().await;
        assert!(DeleteBudgetGuard::reserve(&protection, 1, 20, 1, &rt, false, &[]).is_ok());
        assert!(DeleteBudgetGuard::reserve(&protection, 1, 20, 2, &rt, false, &[]).is_err());
        Ok(())
    }

    #[test]
    fn root_budget_survives_a_partial_commit_below_the_size_threshold() {
        let protection = Arc::new(std::sync::Mutex::new(MountProtectionState::new()));
        let rt = RuntimeConfig::default();
        let root = PathBuf::from("/cloud");
        let inventory = |existing, missing| RootInventory {
            root: root.clone(),
            existing,
            discovered: existing - missing,
            missing,
        };
        let reserve = |local: usize, missing| {
            DeleteBudgetGuard::reserve(
                &protection,
                1,
                local + 50,
                missing,
                &rt,
                false,
                &[inventory(local, missing)],
            )
        };
        let mut budget = reserve(50, 10).unwrap();
        let cleanup = items::DeletedMediaCleanup {
            version_ids: (1..=9).collect(),
            media_paths: (1..=9).map(|i| format!("/cloud/{i}.mkv")).collect(),
            ..Default::default()
        };
        budget.commit(10, &cleanup, std::slice::from_ref(&root));
        assert!(reserve(41, 1).is_ok());
        assert!(reserve(41, 2).is_err());
    }

    #[test]
    fn dropped_budget_releases_unwritten_slots_and_keeps_actual_deletions() {
        let protection = Arc::new(std::sync::Mutex::new(MountProtectionState::new()));
        let rt = RuntimeConfig {
            scan_delete_protect_min_items: 50,
            scan_delete_protect_max_ratio_percent: 20,
            ..RuntimeConfig::default()
        };
        let mut budget =
            DeleteBudgetGuard::reserve(&protection, 1, 100, 20, &rt, false, &[]).unwrap();
        // Three IDs vanished concurrently and twelve slots were never used.
        let cleanup = items::DeletedMediaCleanup {
            version_ids: vec![1, 2, 3, 4, 5],
            ..Default::default()
        };
        budget.commit(8, &cleanup, &[]);
        drop(budget);
        assert!(DeleteBudgetGuard::reserve(&protection, 1, 95, 15, &rt, false, &[]).is_ok());
        assert!(DeleteBudgetGuard::reserve(&protection, 1, 95, 16, &rt, false, &[]).is_err());
        assert!(DeleteBudgetGuard::reserve(&protection, 2, 100, 20, &rt, false, &[]).is_ok());
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn full_scan_reconcile_aborts_when_mount_backoff_recorded_even_with_mass_delete()
    -> anyhow::Result<()> {
        let (temp, state) = mount_test_state().await?;
        let root = temp.path().join("Movies");
        let paths = mount_movie_paths(&root, 60);
        let options = serde_json::json!({ "LinlangAllowMassDelete": true });
        let library_id =
            seed_mount_test_library_and_movies(&state.db, &root, &options, &paths).await?;
        for path in &paths[..30] {
            tokio::fs::remove_file(path).await?;
        }

        let protection = Arc::new(std::sync::Mutex::new(MountProtectionState::new()));
        let roots = vec![root.clone()];
        check_scan_mounts(&roots, None, &protection)
            .await
            .map_err(anyhow::Error::msg)?;
        let lib = libraries::get_by_id(&state.db, library_id).await?.unwrap();
        let rt = state.runtime_config.read().await.clone();
        let scan = LibraryScan::new(
            &state,
            lib,
            roots,
            options,
            &rt,
            true,
            None,
            false,
            HashSet::new(),
            &protection,
        )
        .await;
        let mut ingestion = scan
            .discover(vec![ScanTarget::RecursiveDir(root.clone())])
            .await?;
        assert!(ingestion.errors.is_empty(), "{:?}", ingestion.errors);
        assert_eq!(ingestion.scanned_paths.len(), 30);
        ingestion.scanned_paths.sort_unstable();

        // A concurrent probe fails after the opening health check and discovery.
        record_mount_failure(&protection, &root);
        scan.finish_catalog(&ingestion.scanned_paths, &mut ingestion.changes, false)
            .await?;
        let remaining = count_library_physical_versions(&state.db, library_id).await?;
        libraries::delete(&state.db, library_id).await?;
        assert_eq!(remaining, 60);
        assert_eq!(ingestion.changes.removed_count, 0);
        Ok(())
    }

    #[tokio::test]
    async fn pending_scan_queue_preserves_fifo_fairness_and_concurrent_per_library_dispatch() {
        let pending = tokio::sync::Mutex::new(PendingScanQueue::new());
        for lib_id in [30_i64, 10, 50, 20, 40] {
            queue_scan_request(&pending, Some(lib_id), None).await;
        }

        // Library 30 is first in FIFO order. Mark 30 active and enqueue a follow-up event on 30.
        let mut active = HashSet::new();
        let first = take_next_runnable_scan_request(&pending, &active, false)
            .await
            .unwrap();
        assert_eq!(first.library_id, Some(30));
        active.insert(30);

        queue_incremental_scan_request(&pending, 30, PathBuf::from("/media/lib30/new.mkv")).await;

        // While library 30 is active, libraries 10, 50, 20, 40 dequeue in exact FIFO order
        // without blocking behind library 30!
        let mut concurrent_order = Vec::new();
        while let Some(req) = take_next_runnable_scan_request(&pending, &active, false).await {
            let id = req.library_id.unwrap();
            concurrent_order.push(id);
            active.insert(id);
        }
        assert_eq!(concurrent_order, vec![10, 50, 20, 40]);

        // Once library 30 finishes, its queued follow-up incremental scan becomes runnable.
        assert!(
            take_next_runnable_scan_request(&pending, &active, false)
                .await
                .is_none()
        );
        active.remove(&30);
        let follow_up = take_next_runnable_scan_request(&pending, &active, false)
            .await
            .expect("follow-up scan for library 30 must run after initial scan completes");
        assert_eq!(follow_up.library_id, Some(30));
        assert!(follow_up.incremental_paths.is_some());
    }

    #[tokio::test]
    async fn bulk_sidecar_edits_over_64_are_preserved_and_partitioned_across_split_chunks() {
        let pending = tokio::sync::Mutex::new(PendingScanQueue::new());
        let library_id = 77_i64;

        // 1. >64 sidecars inside a SINGLE season directory (collapses to 1 dir, keeps all 90 sidecars).
        for ep in 1..=90 {
            queue_incremental_scan_request(
                &pending,
                library_id,
                PathBuf::from(format!("/media/TV/Show/Season 01/S01E{ep:03}.nfo")),
            )
            .await;
        }
        let single_dir_req = take_scan_request(&pending).await.unwrap();
        assert_eq!(single_dir_req.changed_sidecars.len(), 90);

        // 2. 100 sidecars across 100 distinct movie folders -> splits into 2 chunks,
        //    each chunk carrying its own matching `changed_sidecars` with 0 dropped!
        let mut expected_sidecars = HashSet::new();
        for idx in 0..100 {
            let nfo = PathBuf::from(format!("/media/Movies/Film{idx:03}/movie.nfo"));
            expected_sidecars.insert(nfo.clone());
            queue_incremental_scan_request(&pending, library_id, nfo).await;
        }

        let mut observed_sidecars = HashSet::new();
        let mut chunk_count = 0usize;
        while let Some(req) = take_scan_request(&pending).await {
            let chunk_dirs = req.incremental_paths.expect("must stay incremental");
            assert!(chunk_dirs.len() <= MAX_INCREMENTAL_SCAN_PATHS);
            assert_eq!(
                req.changed_sidecars.len(),
                chunk_dirs.len(),
                "every split chunk must carry its own partitioned sidecars"
            );
            for sidecar in &req.changed_sidecars {
                assert!(
                    chunk_dirs.iter().any(|dir| sidecar.starts_with(dir)),
                    "sidecar {} was placed in wrong chunk {:?}",
                    sidecar.display(),
                    chunk_dirs
                );
            }
            observed_sidecars.extend(req.changed_sidecars);
            chunk_count += 1;
        }
        assert_eq!(chunk_count, 2);
        assert_eq!(observed_sidecars, expected_sidecars);
    }

    #[tokio::test]
    async fn root_file_plus_over_64_subdirs_preserves_all_nested_targets_across_chunks() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Movies");
        std::fs::create_dir_all(&root).unwrap();
        let root_file = root.join("LooseRoot.mkv");
        let root_poster = root.join("poster.jpg");
        std::fs::write(&root_file, b"video").unwrap();
        std::fs::write(&root_poster, b"poster").unwrap();

        let pending = tokio::sync::Mutex::new(PendingScanQueue::new());
        let library_id = 88_i64;
        queue_incremental_scan_request(&pending, library_id, root_file).await;
        queue_incremental_scan_request(&pending, library_id, root_poster.clone()).await;

        let mut expected_recursive = HashSet::new();
        let mut expected_sidecars = HashSet::from([root_poster]);
        for idx in 0..70 {
            let sub = root.join(format!("Film{idx:03}"));
            std::fs::create_dir_all(&sub).unwrap();
            let mkv = sub.join(format!("Film{idx:03}.mkv"));
            std::fs::write(&mkv, b"video").unwrap();
            queue_incremental_scan_request(&pending, library_id, mkv).await;
            if idx == 68 {
                let nfo = sub.join("movie.nfo");
                std::fs::write(&nfo, b"<movie/>").unwrap();
                expected_sidecars.insert(nfo.clone());
                queue_incremental_scan_request(&pending, library_id, nfo).await;
            }
            expected_recursive.insert(ScanTarget::RecursiveDir(sub));
        }

        let protection = Arc::new(std::sync::Mutex::new(MountProtectionState::new()));
        let mut observed_targets = HashSet::new();
        let mut observed_sidecars = HashSet::new();
        let mut chunks = 0usize;
        while let Some(req) = take_scan_request(&pending).await {
            let paths = req.incremental_paths.expect("must stay incremental");
            assert!(paths.len() <= MAX_INCREMENTAL_SCAN_PATHS);
            let targets =
                incremental_scan_targets_async(std::slice::from_ref(&root), &paths, &protection)
                    .await;
            observed_targets.extend(targets);
            observed_sidecars.extend(req.changed_sidecars);
            chunks += 1;
        }
        assert_eq!(chunks, 2);
        assert!(observed_targets.contains(&ScanTarget::ShallowDir(root.clone())));
        for expected in &expected_recursive {
            assert!(
                observed_targets.contains(expected),
                "missing nested recursive target {expected:?} after root-file collapse"
            );
        }
        assert_eq!(observed_sidecars, expected_sidecars);
    }

    #[tokio::test]
    async fn full_scan_coalescing_preserves_and_rebases_changed_sidecars_and_closed_queue_fails_late_callers()
     {
        let pending = Arc::new(tokio::sync::Mutex::new(PendingScanQueue::new()));
        let library_id = 42_i64;
        let nfo_before = PathBuf::from("/real/Movies/FilmA/movie.nfo");
        let poster_before = PathBuf::from("/real/Movies/FilmB/poster.jpg");
        let nfo_after = PathBuf::from("/real/Movies/FilmC/movie.nfo");

        queue_incremental_scan_request(&pending, library_id, nfo_before.clone()).await;
        queue_incremental_scan_request(&pending, library_id, poster_before.clone()).await;
        // Coalesce pending incremental requests into a per-library full scan.
        queue_scan_request(&pending, Some(library_id), None).await;
        // An incremental sidecar arriving while the full scan is queued must also be retained.
        queue_incremental_scan_request(&pending, library_id, nfo_after.clone()).await;

        let full_req = take_next_runnable_scan_request(&pending, &HashSet::new(), false)
            .await
            .expect("full scan request must be runnable");
        assert_eq!(full_req.library_id, Some(library_id));
        assert!(full_req.incremental_paths.is_none());
        assert_eq!(
            full_req.changed_sidecars,
            HashSet::from([nfo_before, poster_before, nfo_after])
        );

        #[cfg(unix)]
        {
            let temp = tempfile::tempdir().unwrap();
            let real_root = temp.path().join("real_movies");
            let symlink_root = temp.path().join("configured_link");
            let film_dir = real_root.join("FilmA");
            std::fs::create_dir_all(&film_dir).unwrap();
            std::os::unix::fs::symlink(&real_root, &symlink_root).unwrap();
            let watcher_nfo = film_dir.join("movie.nfo");
            std::fs::write(&watcher_nfo, b"<movie/>").unwrap();

            let protection = Arc::new(std::sync::Mutex::new(MountProtectionState::new()));
            let configured = [symlink_root.clone()];
            let roots = collect_incremental_roots(&configured, &protection).await;
            let rebased = rebase_changed_sidecars_for_roots(
                &roots,
                &HashSet::from([watcher_nfo]),
                &protection,
            )
            .await;
            assert_eq!(
                rebased,
                HashSet::from([symlink_root.join("FilmA/movie.nfo")])
            );
        }

        // Shutdown closes the queue and fails both queued and late completion requests.
        let (queued_tx, queued_rx) = oneshot::channel();
        queue_synchronous_scan_request(
            &pending,
            LibraryScanRequest {
                library_id,
                skip_enrichment: true,
                completion: queued_tx,
            },
        )
        .await;
        fail_unstarted_scans_on_shutdown(&pending).await;
        assert_eq!(
            queued_rx.await.unwrap(),
            Err(SHUTDOWN_SCAN_WORKER_STOPPED_ERR.to_string())
        );

        let (late_sync_tx, late_sync_rx) = oneshot::channel();
        queue_synchronous_scan_request(
            &pending,
            LibraryScanRequest {
                library_id,
                skip_enrichment: true,
                completion: late_sync_tx,
            },
        )
        .await;
        assert_eq!(
            late_sync_rx.await.unwrap(),
            Err(SHUTDOWN_SCAN_WORKER_STOPPED_ERR.to_string())
        );

        let (late_refresh_tx, late_refresh_rx) = oneshot::channel();
        queue_scan_request(
            &pending,
            Some(library_id),
            Some(ScheduledRefresh {
                cancel_rx: watch::channel(false).1,
                completion: late_refresh_tx,
            }),
        )
        .await;
        assert_eq!(
            late_refresh_rx.await.unwrap(),
            Err(SHUTDOWN_SCAN_WORKER_STOPPED_ERR.to_string())
        );
        assert!(take_scan_request(&pending).await.is_none());
    }
}
