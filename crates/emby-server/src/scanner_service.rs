//! Library watcher, scan queue coalescing, reconciliation, and ingestion.

use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use emby_api::state::LibraryScanRequest;
use emby_core::config::AppConfig;
use emby_core::state::{AppState, FsEvent};
use emby_media::artifacts::{remove_deleted_media_artifacts, remove_version_caches};
use emby_metadata::scraper::ProviderBundle;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, error, info, warn};

use crate::media_parser::*;
use crate::metadata_queue::*;
use crate::mount_guard::*;
use crate::workers::{
    DeletedMediaEvent, MAX_LIBRARY_CHANGED_ITEM_IDS, PendingLibraryRemovals,
    flush_deleted_media_events, start_deleted_media_refresher, wait_for_shutdown,
};
use crate::{intro_detection, video_previews};

/// Resets an `AtomicBool` flag on drop so even a task panic cannot permanently
/// lock out subsequent background triggers.
struct AtomicFlagResetGuard(Arc<AtomicBool>);

impl Drop for AtomicFlagResetGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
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

/// Runs a scheduled background task under a panic-catching supervisor so that
/// even an unexpected panic marks the persisted task row as Failed and wakes
/// the scheduler instead of stranding the task in `Running` until restart.
fn spawn_supervised_scheduled_task<F>(state: AppState, key: String, task_fut: F)
where
    F: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    tokio::spawn(async move {
        let handle = tokio::spawn(task_fut);
        let outcome = match handle.await {
            Ok(result) => result,
            Err(join_err) => {
                let msg = if join_err.is_panic() {
                    "Scheduled background task panicked"
                } else {
                    "Scheduled background task was cancelled"
                };
                error!(task_key = %key, %join_err, "{msg}");
                Err(msg.to_string())
            }
        };
        if let Err(error) = &outcome {
            warn!(task_key = %key, "Scheduled task failed: {error}");
        }
        match emby_db::repo::tasks::finish_by_key(
            &state.db,
            &key,
            outcome.as_ref().err().map(String::as_str),
        )
        .await
        {
            Ok(Some(completion)) => emit_task_completion_webhook(&state, completion),
            Ok(None) => {}
            Err(error) => {
                warn!(task_key = %key, "Cannot record scheduled task completion: {error}");
            }
        }
        state.notify_scheduled_tasks();
    });
}

// Bound each delete transaction so row locks, WAL retention and rollback work
// cannot monopolize PostgreSQL while active clients are reading the catalog.
pub(crate) const SCAN_RECONCILE_DELETE_BATCH_SIZE: usize = 1_000;
pub(crate) const MAX_RECONCILE_REMOVED_PATH_LOGS: usize = 100;

/// Start the filesystem watcher background task.
/// Returns the deleted-media refresher handle so shutdown can flush buffered
/// library count refreshes before the server process exits.
pub(crate) async fn start_fs_watcher(
    fs_event_rx: mpsc::Receiver<FsEvent>,
    mut library_scan_rx: mpsc::Receiver<LibraryScanRequest>,
    app_state: AppState,
    scrobble_state: Arc<emby_api::scrobble::ScrobbleState>,
    _config: &AppConfig,
    shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    let debounce_secs = emby_core::config::DEFAULT_FS_WATCHER_DEBOUNCE_SECS;
    let fs_event_buffer = emby_core::config::DEFAULT_FS_WATCHER_CHANNEL_BUFFER;
    let (debounced_tx, mut debounced_rx) = mpsc::channel::<FsEvent>(fs_event_buffer.max(1));
    let (deleted_media_tx, deleted_media_rx) =
        mpsc::channel::<DeletedMediaEvent>(fs_event_buffer.max(1));
    let deleted_media_handle =
        start_deleted_media_refresher(deleted_media_rx, app_state.clone(), shutdown_rx.clone());

    // Debounce loop
    tokio::spawn(async move {
        emby_scanner::watcher::run_debounce_loop(
            fs_event_rx,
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
    let pending_for_events = Arc::clone(&pending_scans);
    let notify_for_events = Arc::clone(&scan_notify);
    let state_for_events = app_state.clone();
    let scrobble_for_events = Arc::clone(&scrobble_state);
    let intro_event_running = Arc::new(AtomicBool::new(false));
    tokio::spawn(async move {
        let mut delete_retry_interval = tokio::time::interval(DELETE_RETRY_INTERVAL);
        delete_retry_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        delete_retry_interval.tick().await;
        let mut delete_retries = std::collections::VecDeque::<PendingDeleteRetry>::new();

        loop {
            let maybe_event = tokio::select! {
                _ = delete_retry_interval.tick(), if !delete_retries.is_empty() => {
                    drain_due_delete_retries(
                        &state_for_events,
                        &pending_for_events,
                        &notify_for_events,
                        &deleted_media_tx,
                        &mut delete_retries,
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

            if matches!(
                &event.kind,
                emby_core::state::FsEventKind::DetectIntroMarkers
            ) {
                if intro_event_running.swap(true, Ordering::AcqRel) {
                    debug!("Intro marker detection is already queued or running");
                    continue;
                }
                let state = state_for_events.clone();
                let guard = AtomicFlagResetGuard(Arc::clone(&intro_event_running));
                tokio::spawn(async move {
                    let _guard = guard;
                    if let Err(error) =
                        intro_detection::detect_intro_markers(&state, event.library_id).await
                    {
                        warn!("Intro marker detection failed: {error:#}");
                    }
                });
                continue;
            }

            if let emby_core::state::FsEventKind::RunScheduledTask { key } = event.kind {
                if key == emby_db::repo::tasks::INTRO_MARKERS_TASK_KEY {
                    let state = state_for_events.clone();
                    let task_state = state.clone();
                    let task_key = key.clone();
                    spawn_supervised_scheduled_task(state, key, async move {
                        let is_cancelling =
                            match emby_db::repo::tasks::is_cancelling(&task_state.db, &task_key)
                                .await
                            {
                                Ok(cancelling) => cancelling,
                                Err(error) => {
                                    warn!(
                                        task_key = %task_key,
                                        %error,
                                        "Failed to check scheduled task cancellation state"
                                    );
                                    false
                                }
                            };
                        if is_cancelling {
                            return Ok(());
                        }
                        intro_detection::detect_intro_markers_for_task(
                            &task_state,
                            None,
                            Some(&task_key),
                        )
                        .await
                        .map_err(|error| error.to_string())
                    });
                } else if key == emby_db::repo::tasks::REFRESH_LIBRARY_TASK_KEY {
                    queue_scan_request(&pending_for_events, None, Some(key)).await;
                    notify_for_events.notify_one();
                } else if key == emby_db::repo::tasks::REFRESH_CHAPTER_IMAGES_TASK_KEY {
                    let state = state_for_events.clone();
                    let task_state = state.clone();
                    let task_key = key.clone();
                    spawn_supervised_scheduled_task(state, key, async move {
                        video_previews::extract_video_preview_thumbnails(&task_state, &task_key)
                            .await
                            .map_err(|error| error.to_string())
                    });
                } else if key == emby_db::repo::tasks::REFRESH_RECENT_EPISODES_TASK_KEY {
                    let state = state_for_events.clone();
                    let task_state = state.clone();
                    let task_key = key.clone();
                    spawn_supervised_scheduled_task(state, key, async move {
                        crate::episode_catch_up::refresh_recent_episodes(&task_state, &task_key)
                            .await
                            .map_err(|error| error.to_string())
                    });
                } else if key == emby_db::repo::tasks::DUCKLOG_IMPORT_TASK_KEY
                    || key == emby_db::repo::tasks::TRAKT_IMPORT_TASK_KEY
                {
                    let provider = if key == emby_db::repo::tasks::DUCKLOG_IMPORT_TASK_KEY {
                        emby_api::scrobble::ScrobbleProvider::DuckLog
                    } else {
                        emby_api::scrobble::ScrobbleProvider::Trakt
                    };
                    let state = state_for_events.clone();
                    let task_state = state.clone();
                    let task_scrobble = Arc::clone(&scrobble_for_events);
                    let task_key = key.clone();
                    spawn_supervised_scheduled_task(state, key, async move {
                        let (mut cancel_rx, _cancel_guard) =
                            task_state.register_task_cancellation(&task_key);
                        if emby_db::repo::tasks::is_cancelling(&task_state.db, &task_key)
                            .await
                            .unwrap_or(false)
                        {
                            return Ok(());
                        }
                        emby_api::scrobble::run_scheduled_import_provider(
                            &task_state,
                            &task_scrobble,
                            provider,
                            &task_key,
                            &mut cancel_rx,
                        )
                        .await
                    });
                } else if key == emby_db::repo::tasks::DUCKLOG_EXPORT_TASK_KEY
                    || key == emby_db::repo::tasks::TRAKT_EXPORT_TASK_KEY
                {
                    let provider = if key == emby_db::repo::tasks::DUCKLOG_EXPORT_TASK_KEY {
                        emby_api::scrobble::ScrobbleProvider::DuckLog
                    } else {
                        emby_api::scrobble::ScrobbleProvider::Trakt
                    };
                    let state = state_for_events.clone();
                    let task_state = state.clone();
                    let task_scrobble = Arc::clone(&scrobble_for_events);
                    let task_key = key.clone();
                    spawn_supervised_scheduled_task(state, key, async move {
                        let (mut cancel_rx, _cancel_guard) =
                            task_state.register_task_cancellation(&task_key);
                        if emby_db::repo::tasks::is_cancelling(&task_state.db, &task_key)
                            .await
                            .unwrap_or(false)
                        {
                            return Ok(());
                        }
                        emby_api::scrobble::run_scheduled_export_provider(
                            &task_state,
                            &task_scrobble,
                            provider,
                            &task_key,
                            &mut cancel_rx,
                        )
                        .await
                    });
                } else if key == emby_db::repo::tasks::CLEAN_PLAYBACK_REPORTING_TASK_KEY {
                    let state = state_for_events.clone();
                    let task_state = state.clone();
                    let task_key = key.clone();
                    spawn_supervised_scheduled_task(state, key, async move {
                        let (cancel_rx, _cancel_guard) =
                            task_state.register_task_cancellation(&task_key);
                        if emby_db::repo::tasks::is_cancelling(&task_state.db, &task_key)
                            .await
                            .unwrap_or(false)
                        {
                            return Ok(());
                        }
                        let cfg = match emby_db::repo::settings::get(
                            &task_state.db,
                            emby_core::playback_reporting::PLAYBACK_REPORTING_SETTING_KEY,
                        )
                        .await
                        {
                            Ok(Some(raw)) => {
                                emby_core::playback_reporting::PlaybackReportingConfig::from_json_str(
                                    &raw,
                                )
                            }
                            Ok(None) => {
                                emby_core::playback_reporting::PlaybackReportingConfig::default()
                            }
                            Err(err) => return Err(format!("Cannot load playback reporting config: {err}")),
                        };
                        if cfg.retention_days <= 0 {
                            info!("Playback reporting retention_days is 0; skipping history prune");
                            return Ok(());
                        }
                        let cutoff = chrono::Utc::now()
                            - chrono::Duration::days(i64::from(cfg.retention_days));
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
                } else {
                    match emby_db::repo::tasks::finish_by_key(
                        &state_for_events.db,
                        &key,
                        Some("Scheduled task is not implemented by Linlang."),
                    )
                    .await
                    {
                        Ok(Some(completion)) => {
                            emit_task_completion_webhook(&state_for_events, completion);
                        }
                        Ok(None) => {}
                        Err(error) => {
                            warn!("Cannot record unsupported scheduled task failure: {error}");
                        }
                    }
                    state_for_events.notify_scheduled_tasks();
                }
                continue;
            }

            if let emby_core::state::FsEventKind::Renamed { from } = &event.kind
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
                )
                .await;
                continue;
            }

            // 文件删除事件（或平台在重命名源路径上发出的已不存在路径 Modified 事件）：
            // 统一经过防误删比例保护与失败重试处理，不盲目触发全量扫描
            let treat_as_deleted = matches!(&event.kind, emby_core::state::FsEventKind::Deleted)
                || (matches!(&event.kind, emby_core::state::FsEventKind::Modified)
                    && matches!(
                        tokio::fs::symlink_metadata(&event.path).await,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound
                    ));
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
                )
                .await;
                continue;
            }

            match &event.kind {
                // Native watcher and third-party "media updated" events should
                // only rescan the changed directory. Manual and scheduled
                // refreshes remain complete-library operations.
                emby_core::state::FsEventKind::Created
                | emby_core::state::FsEventKind::Modified => {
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

    tokio::spawn(async move {
        loop {
            scan_notify.notified().await;
            while let Some(request) = take_scan_request(&pending_scans).await {
                let include_active_imports = !request.completions.is_empty();
                let tracks_refresh_task = request
                    .task_keys
                    .iter()
                    .any(|key| key == emby_db::repo::tasks::REFRESH_LIBRARY_TASK_KEY);
                let (cancel_rx, _cancel_guard) = if tracks_refresh_task {
                    let (rx, guard) = state_for_scan
                        .register_task_cancellation(emby_db::repo::tasks::REFRESH_LIBRARY_TASK_KEY);
                    (Some(rx), Some(guard))
                } else {
                    (None, None)
                };
                let already_cancelling = if tracks_refresh_task {
                    emby_db::repo::tasks::is_cancelling(
                        &state_for_scan.db,
                        emby_db::repo::tasks::REFRESH_LIBRARY_TASK_KEY,
                    )
                    .await
                    .unwrap_or(false)
                } else {
                    false
                };
                let outcome = if already_cancelling {
                    Ok(())
                } else if !include_active_imports
                    && request
                        .library_id
                        .is_some_and(|id| state_for_scan.is_library_import_active(id))
                {
                    Err(anyhow::anyhow!(
                        "Library scan rejected because an Emby import is in progress"
                    ))
                } else {
                    run_library_scan(
                        &state_for_scan,
                        request.library_id,
                        request.incremental_paths.as_ref(),
                        request.skip_enrichment,
                        include_active_imports,
                        cancel_rx,
                    )
                    .await
                };
                if let Err(error) = &outcome {
                    warn!("Library scan failed: {error}");
                }
                let had_scheduled_tasks = !request.task_keys.is_empty();
                for task_key in request.task_keys {
                    match emby_db::repo::tasks::finish_by_key(
                        &state_for_scan.db,
                        &task_key,
                        outcome
                            .as_ref()
                            .err()
                            .map(|error| error.to_string())
                            .as_deref(),
                    )
                    .await
                    {
                        Ok(Some(completion)) => {
                            emit_task_completion_webhook(&state_for_scan, completion);
                        }
                        Ok(None) => {}
                        Err(error) => {
                            warn!("Cannot record scheduled scan completion: {error}");
                        }
                    }
                }
                if had_scheduled_tasks {
                    state_for_scan.notify_scheduled_tasks();
                }
                let completion_result = outcome.as_ref().map(|_| ()).map_err(ToString::to_string);
                for completion in request.completions {
                    let _ = completion.send(completion_result.clone());
                }
            }
        }
    });

    // ── 注册实际的文件系统监听（事件驱动，库配置变更时立即刷新）──
    let watcher_config = emby_scanner::watcher::WatcherConfig {
        debounce_secs,
        poll_interval_secs: emby_core::config::DEFAULT_FS_WATCHER_POLL_INTERVAL_SECS,
        channel_buffer: fs_event_buffer,
    };
    let watcher_state = app_state.clone();
    let watcher_tx = app_state.fs_event_tx.clone();
    let mut watcher_shutdown_rx = shutdown_rx;
    tokio::spawn(async move {
        let mut manager = emby_scanner::watcher::FsWatcherManager::new(watcher_config, watcher_tx);
        let mut registered = std::collections::HashMap::<uuid::Uuid, Vec<PathBuf>>::new();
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
    deleted_media_handle
}

pub(crate) async fn reconcile_library_watchers(
    state: &AppState,
    manager: &mut emby_scanner::watcher::FsWatcherManager,
    registered: &mut std::collections::HashMap<uuid::Uuid, Vec<PathBuf>>,
    initial_reconciliation: bool,
) -> bool {
    let libraries = match emby_db::repo::libraries::get_all(&state.db).await {
        Ok(libraries) => libraries,
        Err(error) => {
            warn!("Cannot reconcile library filesystem watchers: {error}");
            return false;
        }
    };
    let mut desired = std::collections::HashMap::<uuid::Uuid, (String, Vec<PathBuf>, bool)>::new();
    for library in libraries {
        let realtime = library
            .options
            .get("EnableRealtimeMonitor")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        if !realtime {
            continue;
        }
        let mut paths: Vec<PathBuf> = library
            .paths
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|value| value.as_str())
            .filter(|path| !path.trim().is_empty())
            .map(PathBuf::from)
            .collect();
        paths.sort();
        paths.dedup();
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

    let obsolete: Vec<uuid::Uuid> = registered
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

#[derive(Default)]
pub(crate) struct PendingScan {
    pub(crate) task_keys: std::collections::HashSet<String>,
    pub(crate) incremental_paths: std::collections::HashSet<PathBuf>,
    pub(crate) full_scan: bool,
    pub(crate) skip_enrichment: bool,
    pub(crate) completions: Vec<tokio::sync::oneshot::Sender<Result<(), String>>>,
}

pub(crate) type PendingScanQueue =
    std::collections::HashMap<Option<uuid::Uuid>, std::collections::VecDeque<PendingScan>>;

pub(crate) struct ScanRequest {
    pub(crate) library_id: Option<uuid::Uuid>,
    pub(crate) task_keys: std::collections::HashSet<String>,
    pub(crate) incremental_paths: Option<std::collections::HashSet<PathBuf>>,
    pub(crate) skip_enrichment: bool,
    pub(crate) completions: Vec<tokio::sync::oneshot::Sender<Result<(), String>>>,
}

pub(crate) async fn queue_synchronous_scan_request(
    pending: &tokio::sync::Mutex<PendingScanQueue>,
    request: LibraryScanRequest,
) {
    let mut pending = pending.lock().await;
    let scans = pending.entry(Some(request.library_id)).or_default();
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
        skip_enrichment: request.skip_enrichment,
        completions: vec![request.completion],
        ..PendingScan::default()
    });
}

pub(crate) async fn queue_scan_request(
    pending: &tokio::sync::Mutex<PendingScanQueue>,
    library_id: Option<uuid::Uuid>,
    task_key: Option<String>,
) {
    queue_scan_request_with_path(pending, library_id, task_key, None).await;
}

pub(crate) async fn queue_incremental_scan_request(
    pending: &tokio::sync::Mutex<PendingScanQueue>,
    library_id: uuid::Uuid,
    path: PathBuf,
) {
    queue_scan_request_with_path(pending, Some(library_id), None, Some(path)).await;
}

pub(crate) async fn queue_scan_request_with_path(
    pending: &tokio::sync::Mutex<PendingScanQueue>,
    library_id: Option<uuid::Uuid>,
    task_key: Option<String>,
    incremental_path: Option<PathBuf>,
) {
    let mut pending = pending.lock().await;
    if library_id.is_none() {
        let mut synchronous = PendingScanQueue::new();
        let mut global = PendingScan::default();
        for (library_id, requests) in pending.drain() {
            for request in requests {
                if request.completions.is_empty() {
                    global.task_keys.extend(request.task_keys);
                } else {
                    synchronous
                        .entry(library_id)
                        .or_default()
                        .push_back(request);
                }
            }
        }
        if let Some(task_key) = task_key {
            global.task_keys.insert(task_key);
        }
        global.full_scan = true;
        pending.insert(None, std::collections::VecDeque::from([global]));
        pending.extend(synchronous);
    } else if let Some(global) = pending.get_mut(&None).and_then(|scans| scans.front_mut()) {
        if let Some(task_key) = task_key {
            global.task_keys.insert(task_key);
        }
    } else {
        let requests = pending.entry(library_id).or_default();
        let regular_index = requests
            .iter()
            .position(|request| request.completions.is_empty());
        if regular_index.is_none() {
            requests.push_back(PendingScan::default());
        }
        let regular_index = regular_index.unwrap_or(requests.len() - 1);
        let request = &mut requests[regular_index];
        if let Some(task_key) = task_key {
            request.task_keys.insert(task_key);
        }
        match incremental_path {
            Some(path) if !request.full_scan => {
                let already_covered = request
                    .incremental_paths
                    .iter()
                    .any(|existing| existing != &path && path.starts_with(existing));
                if !already_covered {
                    request.incremental_paths.insert(path);
                }
                if request.incremental_paths.len() > MAX_INCREMENTAL_SCAN_PATHS {
                    // Collapse file paths in the same folder to their parent
                    // directories and deduplicate parent/child directories.
                    let collapsed_dirs: std::collections::HashSet<PathBuf> = request
                        .incremental_paths
                        .drain()
                        .map(|p| collapse_incremental_target_dir(&p))
                        .collect();
                    let minimized = minimize_scan_candidates(collapsed_dirs);
                    if minimized.len() <= MAX_INCREMENTAL_SCAN_PATHS {
                        request.incremental_paths.extend(minimized);
                    } else {
                        // Split large bursts into bounded targeted incremental batches
                        // instead of degrading into a full recursive cloud-drive scan.
                        let mut chunks = minimized.chunks(MAX_INCREMENTAL_SCAN_PATHS);
                        if let Some(first_chunk) = chunks.next() {
                            request
                                .incremental_paths
                                .extend(first_chunk.iter().cloned());
                        }
                        for extra_chunk in chunks {
                            let mut batch = PendingScan::default();
                            batch.incremental_paths.extend(extra_chunk.iter().cloned());
                            requests.push_back(batch);
                        }
                    }
                }
            }
            Some(_) => {}
            None => {
                request.incremental_paths.clear();
                request.full_scan = true;
            }
        }
    }
}

pub(crate) async fn take_scan_request(
    pending: &tokio::sync::Mutex<PendingScanQueue>,
) -> Option<ScanRequest> {
    let mut pending = pending.lock().await;
    if let Some(requests) = pending.get_mut(&None) {
        let request = requests.pop_front()?;
        if requests.is_empty() {
            pending.remove(&None);
        }
        return Some(ScanRequest {
            library_id: None,
            task_keys: request.task_keys,
            incremental_paths: None,
            skip_enrichment: request.skip_enrichment,
            completions: request.completions,
        });
    }
    let next = *pending.keys().next()?;
    let requests = pending.get_mut(&next)?;
    let request = requests.pop_front()?;
    if requests.is_empty() {
        pending.remove(&next);
    }
    Some(ScanRequest {
        library_id: next,
        task_keys: request.task_keys,
        incremental_paths: (!request.full_scan && !request.incremental_paths.is_empty())
            .then_some(request.incremental_paths),
        skip_enrichment: request.skip_enrichment,
        completions: request.completions,
    })
}

const DELETE_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const MAX_FAILED_DELETE_RETRIES: usize = 128;
const MAX_DELETE_RETRY_ATTEMPTS: u8 = 3;

pub(crate) struct PendingDeleteRetry {
    library_id: Option<uuid::Uuid>,
    path: PathBuf,
    attempts: u8,
    retry_at: std::time::Instant,
}

fn enqueue_delete_retry(
    retries: &mut std::collections::VecDeque<PendingDeleteRetry>,
    library_id: Option<uuid::Uuid>,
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
        let removed = error.0;
        let mut fallback = std::collections::HashMap::new();
        let mut batch = PendingLibraryRemovals {
            item_ids: vec![removed.public_id],
            change_count: 1,
            ..Default::default()
        };
        if let Some(season_id) = removed.season_id {
            batch.candidate_seasons.insert(season_id);
        }
        if let Some(series_id) = removed.series_id {
            batch.candidate_series.insert(series_id);
        }
        fallback.insert(removed.library_id, batch);
        flush_deleted_media_events(state, &mut fallback).await;
    }
}

/// Handle a same-library `Renamed { from -> to }` event atomically by updating
/// stored `path` values in PostgreSQL inside one transaction (preserving version
/// IDs, `user_item_data`, playlists, and collections), then triggering an
/// incremental scan on the destination for any sidecar/metadata updates.
#[allow(clippy::too_many_arguments)]
async fn handle_renamed_fs_event(
    state: &AppState,
    library_id: uuid::Uuid,
    from: &Path,
    to: &Path,
    pending_scans: &tokio::sync::Mutex<PendingScanQueue>,
    scan_notify: &tokio::sync::Notify,
    deleted_media_tx: &mpsc::Sender<DeletedMediaEvent>,
    delete_retries: &mut std::collections::VecDeque<PendingDeleteRetry>,
) {
    state.unmark_recently_deleted_path(library_id, to);
    let to_meta = match tokio::fs::metadata(to).await {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Destination already vanished -> process source as deleted.
            handle_deleted_fs_event(
                state,
                Some(library_id),
                from,
                pending_scans,
                scan_notify,
                deleted_media_tx,
                delete_retries,
                0,
            )
            .await;
            return;
        }
        Err(error) => {
            warn!(
                library_id = %library_id,
                from = %from.display(),
                to = %to.display(),
                %error,
                "Cannot inspect rename destination; skipping rename"
            );
            return;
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
    } else {
        // Sidecar (.nfo / .srt / image) rename: refresh both parent directories if present.
        if let Some(old_parent) = from.parent().filter(|p| !p.as_os_str().is_empty())
            && tokio::fs::try_exists(old_parent).await.unwrap_or(false)
        {
            queue_incremental_scan_request(pending_scans, library_id, from.to_path_buf()).await;
        }
        queue_incremental_scan_request(pending_scans, library_id, to.to_path_buf()).await;
        scan_notify.notify_one();
        return;
    };

    match migration_result {
        Ok(outcome) if outcome.conflicted => {
            warn!(
                library_id = %library_id,
                from = %from_str,
                to = %to_str,
                "In-place rename conflicted with existing target path; falling back to protected delete + scan"
            );
            handle_deleted_fs_event(
                state,
                Some(library_id),
                from,
                pending_scans,
                scan_notify,
                deleted_media_tx,
                delete_retries,
                0,
            )
            .await;
            queue_incremental_scan_request(pending_scans, library_id, to.to_path_buf()).await;
            scan_notify.notify_one();
        }
        Ok(outcome) => {
            if outcome.migrated_count > 0 {
                info!(
                    library_id = %library_id,
                    from = %from_str,
                    to = %to_str,
                    migrated = outcome.migrated_count,
                    "Migrated renamed media path(s) in-place, preserving user watch data"
                );
                state.invalidate_media_read_cache().await;
                let updated_ids: Vec<String> = outcome
                    .affected_public_ids
                    .iter()
                    .take(MAX_LIBRARY_CHANGED_ITEM_IDS)
                    .map(ToString::to_string)
                    .collect();
                state.broadcast_ws(emby_core::state::WsMessage {
                    message_type: "LibraryChanged".into(),
                    data: serde_json::json!({
                        "ItemsAdded": [],
                        "ItemsRemoved": [],
                        "ItemsUpdated": updated_ids,
                        "FoldersAddedTo": [],
                        "FoldersRemovedFrom": [],
                        "IsEmpty": false,
                    }),
                    message_id: uuid::Uuid::new_v4().to_string(),
                });
            }
            // Queue incremental scan on destination to pick up any updated NFO/subtitles/artwork
            // or newly moved unindexed files.
            queue_incremental_scan_request(pending_scans, library_id, to.to_path_buf()).await;
            scan_notify.notify_one();
        }
        Err(error) => {
            warn!(
                library_id = %library_id,
                from = %from_str,
                to = %to_str,
                %error,
                "Failed to migrate renamed media path(s) in database; preserving catalog until next scan"
            );
        }
    }
}

/// Unified realtime deletion handler shared by CloudDrive2 push events and
/// native filesystem watchers, enforcing mount health, delete-ratio safety
/// ceilings, library-scoped echo suppression, and bounded retries on DB errors.
#[allow(clippy::too_many_arguments)]
async fn handle_deleted_fs_event(
    state: &AppState,
    library_id: Option<uuid::Uuid>,
    path: &Path,
    pending_scans: &tokio::sync::Mutex<PendingScanQueue>,
    scan_notify: &tokio::sync::Notify,
    deleted_media_tx: &mpsc::Sender<DeletedMediaEvent>,
    delete_retries: &mut std::collections::VecDeque<PendingDeleteRetry>,
    attempt: u8,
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

    match remove_deleted_media_item(state, library_id, path).await {
        DeletedMediaRemovalOutcome::Removed(removed) => {
            emit_deleted_media_event(state, deleted_media_tx, removed).await;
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
        }
        DeletedMediaRemovalOutcome::BlockedByMountProtection => {}
        DeletedMediaRemovalOutcome::NotIndexed => {
            if emby_scanner::formats::is_media_file(path) {
                debug!(
                    path = %path.display(),
                    "Silently ignoring delete for already-unindexed media file"
                );
            } else if emby_scanner::formats::is_nfo_file(path)
                || emby_scanner::formats::is_subtitle_file(path)
                || emby_scanner::formats::is_image_file(path)
            {
                if let (Some(lib_id), Some(parent)) = (
                    library_id,
                    path.parent().filter(|p| !p.as_os_str().is_empty()),
                ) && tokio::fs::try_exists(parent).await.unwrap_or(false)
                {
                    queue_incremental_scan_request(pending_scans, lib_id, path.to_path_buf()).await;
                    scan_notify.notify_one();
                }
            } else if let Some(lib_id) = library_id {
                handle_deleted_directory_event(
                    state,
                    lib_id,
                    path,
                    deleted_media_tx,
                    delete_retries,
                    attempt,
                )
                .await;
            }
        }
    }
}

/// Protected bulk directory deletion shared by CloudDrive2 and native watchers.
/// Enforces exact `evaluate_reconcile_delete_protection` BEFORE deleting ANY
/// descendant so a missing sub-mount can never bypass the library's safety ceiling.
pub(crate) async fn handle_deleted_directory_event(
    state: &AppState,
    library_id: uuid::Uuid,
    dir_path: &Path,
    deleted_media_tx: &mpsc::Sender<DeletedMediaEvent>,
    delete_retries: &mut std::collections::VecDeque<PendingDeleteRetry>,
    attempt: u8,
) {
    let prefix = dir_path.to_string_lossy();
    let direct_limit = crate::clouddrive_bridge::DIRECTORY_DELETE_DIRECT_LIMIT;
    let first_page = match emby_db::repo::items::list_library_paths_under_prefix(
        &state.db,
        library_id,
        &prefix,
        (direct_limit + 1) as i64,
    )
    .await
    {
        Ok(paths) => paths,
        Err(error) => {
            warn!(
                %library_id,
                path = %prefix,
                %error,
                "Failed to list indexed descendants under deleted directory; scheduling bounded retry"
            );
            enqueue_delete_retry(
                delete_retries,
                Some(library_id),
                dir_path.to_path_buf(),
                attempt.saturating_add(1),
            );
            return;
        }
    };

    // Check truncation BEFORE filtering suppressed app-deleted paths so a large
    // directory cannot be misclassified as small.
    let truncated = first_page.len() > direct_limit;
    let non_suppressed: Vec<String> = first_page
        .into_iter()
        .filter(|child| !state.was_recently_deleted_by_app(library_id, Path::new(child)))
        .collect();
    if non_suppressed.is_empty() && !truncated {
        debug!(
            path = %prefix,
            "Silently ignoring directory delete with no indexed descendants"
        );
        return;
    }

    // Confirm the directory itself is truly NotFound (not an I/O error or still present).
    match tokio::fs::symlink_metadata(dir_path).await {
        Ok(_) => {
            debug!(
                path = %prefix,
                "Skipping realtime directory deletion because directory still exists on disk"
            );
            return;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            warn!(
                path = %prefix,
                %error,
                "Blocking realtime directory deletion because path check returned a non-NotFound I/O error"
            );
            return;
        }
    }

    let library = match emby_db::repo::libraries::get_by_id(&state.db, library_id).await {
        Ok(Some(lib)) => lib,
        Ok(None) => return,
        Err(error) => {
            warn!(
                %library_id,
                path = %prefix,
                %error,
                "Cannot load library metadata for directory delete protection; scheduling retry"
            );
            enqueue_delete_retry(
                delete_retries,
                Some(library_id),
                dir_path.to_path_buf(),
                attempt.saturating_add(1),
            );
            return;
        }
    };

    let roots = configured_library_root_paths(&library.paths);
    let sentinel = library_mount_sentinel_file(&library.options);
    if let Some(root) = roots
        .iter()
        .filter(|r| dir_path.starts_with(r))
        .max_by_key(|r| r.components().count())
        && let Err(reason) =
            check_library_mount_health(std::slice::from_ref(root), sentinel.as_deref()).await
    {
        warn!(
            library = %library.name,
            path = %prefix,
            reason,
            "Blocking realtime directory deletion because library mount health check failed"
        );
        return;
    }

    // Evaluate library-wide delete ratio protection against the FULL candidate count!
    let missing_count = if truncated {
        match emby_db::repo::items::count_library_paths_under_prefix(&state.db, library_id, &prefix)
            .await
        {
            Ok(count) => count,
            Err(error) => {
                warn!(
                    %library_id,
                    path = %prefix,
                    %error,
                    "Cannot count indexed descendants for delete protection; scheduling retry"
                );
                enqueue_delete_retry(
                    delete_retries,
                    Some(library_id),
                    dir_path.to_path_buf(),
                    attempt.saturating_add(1),
                );
                return;
            }
        }
    } else {
        non_suppressed.len()
    };

    let existing_count = match count_library_physical_versions(&state.db, library_id).await {
        Ok(count) => count,
        Err(error) => {
            warn!(
                %library_id,
                path = %prefix,
                %error,
                "Cannot count library items for delete protection; scheduling retry"
            );
            enqueue_delete_retry(
                delete_retries,
                Some(library_id),
                dir_path.to_path_buf(),
                attempt.saturating_add(1),
            );
            return;
        }
    };
    let (delete_protect_min_items, delete_protect_max_ratio_percent) = {
        let rt = state.runtime_config.read().await;
        (
            rt.scan_delete_protect_min_items,
            rt.scan_delete_protect_max_ratio_percent,
        )
    };
    let allow_mass_delete = library_option_bool(&library.options, "LinlangAllowMassDelete", false);
    if let Err(reason) = evaluate_reconcile_delete_protection(
        existing_count,
        existing_count.saturating_sub(missing_count),
        missing_count,
        delete_protect_min_items,
        delete_protect_max_ratio_percent,
        allow_mass_delete,
    ) {
        warn!(
            library = %library.name,
            path = %prefix,
            missing_count,
            existing_count,
            reason,
            "Blocking realtime directory deletion to protect library catalog against mass data loss"
        );
        return;
    }

    // Safety checks passed: remove descendants in bounded pages without triggering
    // a full recursive cloud-drive scan.
    let mut batch = non_suppressed;
    let max_pages = (missing_count / direct_limit.max(1)).saturating_add(4);
    for _ in 0..max_pages {
        if batch.is_empty() {
            break;
        }
        let mut made_progress = false;
        for child in batch {
            let child_path = Path::new(&child);
            if state.was_recently_deleted_by_app(library_id, child_path) {
                continue;
            }
            match remove_deleted_media_item(state, Some(library_id), child_path).await {
                DeletedMediaRemovalOutcome::Removed(removed) => {
                    made_progress = true;
                    emit_deleted_media_event(state, deleted_media_tx, removed).await;
                }
                DeletedMediaRemovalOutcome::Failed(error) => {
                    warn!(
                        %library_id,
                        child = %child,
                        %error,
                        "Directory descendant deletion failed; scheduling bounded retry"
                    );
                    enqueue_delete_retry(
                        delete_retries,
                        Some(library_id),
                        dir_path.to_path_buf(),
                        attempt.saturating_add(1),
                    );
                    return;
                }
                DeletedMediaRemovalOutcome::NotIndexed
                | DeletedMediaRemovalOutcome::BlockedByMountProtection => {}
            }
        }
        if !truncated || !made_progress {
            break;
        }
        match emby_db::repo::items::list_library_paths_under_prefix(
            &state.db,
            library_id,
            &prefix,
            direct_limit as i64,
        )
        .await
        {
            Ok(next_page) => {
                batch = next_page
                    .into_iter()
                    .filter(|c| !state.was_recently_deleted_by_app(library_id, Path::new(c)))
                    .collect();
            }
            Err(error) => {
                warn!(%library_id, path = %prefix, %error, "Failed paging directory descendants; scheduling retry");
                enqueue_delete_retry(
                    delete_retries,
                    Some(library_id),
                    dir_path.to_path_buf(),
                    attempt.saturating_add(1),
                );
                return;
            }
        }
    }
}

pub(crate) enum DeletedMediaRemovalOutcome {
    Removed(DeletedMediaEvent),
    NotIndexed,
    BlockedByMountProtection,
    Failed(String),
}

pub(crate) async fn remove_deleted_media_item(
    state: &AppState,
    library_id: Option<uuid::Uuid>,
    path: &std::path::Path,
) -> DeletedMediaRemovalOutcome {
    let path_str = path.to_string_lossy().to_string();
    let row = match library_id {
        Some(library_id) => {
            emby_db::repo::items::get_by_path_in_library(&state.db, library_id, &path_str).await
        }
        None => emby_db::repo::items::get_by_path(&state.db, &path_str).await,
    };
    let row = match row {
        Ok(row) => row,
        Err(error) => {
            warn!("Failed to look up deleted media item {path_str}: {error}");
            return DeletedMediaRemovalOutcome::Failed(error.to_string());
        }
    };
    let Some(row) = row else {
        return DeletedMediaRemovalOutcome::NotIndexed;
    };

    let library = match emby_db::repo::libraries::get_by_id(&state.db, row.library_id).await {
        Ok(library) => library,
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
    if let Some(library) = library {
        let roots = configured_library_root_paths(&library.paths);
        let sentinel = library_mount_sentinel_file(&library.options);
        let containing_root = roots
            .iter()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count());
        if let Some(root) = containing_root {
            if let Err(reason) =
                check_library_mount_health(std::slice::from_ref(root), sentinel.as_deref()).await
            {
                warn!(
                    library = %library.name,
                    path = %path_str,
                    reason,
                    "Blocking realtime media deletion because library mount health check failed"
                );
                return DeletedMediaRemovalOutcome::BlockedByMountProtection;
            }
            if !library_option_bool(&library.options, "LinlangAllowMassDelete", false) {
                match root_directory_is_empty(root).await {
                    Ok(true) => {
                        let existing_count = match count_library_physical_versions(
                            &state.db, library.id,
                        )
                        .await
                        {
                            Ok(count) => count,
                            Err(error) => {
                                warn!(
                                    library = %library.name,
                                    root = %root.display(),
                                    path = %path_str,
                                    %error,
                                    "Blocking realtime media deletion because existing item count could not be verified"
                                );
                                return DeletedMediaRemovalOutcome::BlockedByMountProtection;
                            }
                        };
                        let delete_protect_min_items = state
                            .runtime_config
                            .read()
                            .await
                            .scan_delete_protect_min_items;
                        if existing_count >= delete_protect_min_items {
                            warn!(
                                library = %library.name,
                                root = %root.display(),
                                existing_count,
                                path = %path_str,
                                "Blocking realtime media deletion because library root is empty"
                            );
                            return DeletedMediaRemovalOutcome::BlockedByMountProtection;
                        }
                    }
                    Ok(false) => {}
                    Err(error) => {
                        warn!(
                            library = %library.name,
                            root = %root.display(),
                            path = %path_str,
                            %error,
                            "Blocking realtime media deletion because library root directory could not be read"
                        );
                        return DeletedMediaRemovalOutcome::BlockedByMountProtection;
                    }
                }
            }
        }
    }

    // Verify the file is actually absent (ErrorKind::NotFound) rather than
    // inaccessible due to a transient FUSE/SMB/CloudDrive2 I/O or stale-handle
    // error, or a spurious rename/overwrite event where the path still exists.
    match tokio::fs::symlink_metadata(path).await {
        Ok(_) => {
            debug!(
                path = %path_str,
                "Skipping realtime media deletion because path still exists on disk"
            );
            return DeletedMediaRemovalOutcome::BlockedByMountProtection;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            warn!(
                path = %path_str,
                %error,
                "Blocking realtime media deletion because path check returned a non-NotFound I/O error"
            );
            return DeletedMediaRemovalOutcome::BlockedByMountProtection;
        }
    }

    let cleanup = match emby_db::repo::items::delete(&state.db, row.id).await {
        Ok(cleanup) => cleanup,
        Err(error) => {
            warn!("Failed to remove deleted item {path_str}: {error}");
            return DeletedMediaRemovalOutcome::Failed(error.to_string());
        }
    };

    debug!("Auto-removed deleted file: {path_str}");
    remove_deleted_media_cache(state, &cleanup).await;
    if !state.is_library_import_active(row.library_id)
        && matches!(
            row.r#type.as_str(),
            "Movie" | "Episode" | "Series" | "Season"
        )
    {
        state.emit_webhook(emby_core::webhook::WebhookEvent::LibraryDeleted {
            library_id: row.library_id,
            items: vec![row.to_deleted_webhook_summary()],
        });
    }
    DeletedMediaRemovalOutcome::Removed(DeletedMediaEvent {
        library_id: row.library_id,
        public_id: row.public_id,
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
    scheduled: &mut std::collections::HashMap<uuid::Uuid, ScheduledLibraryRefresh>,
    shutdown_rx: &watch::Receiver<bool>,
) {
    let libraries = match emby_db::repo::libraries::get_all(&state.db).await {
        Ok(libraries) => libraries,
        Err(error) => {
            warn!("Cannot reconcile automatic library refresh schedules: {error}");
            return;
        }
    };
    let desired: std::collections::HashMap<uuid::Uuid, u64> = libraries
        .into_iter()
        .filter_map(|library| {
            let days = library
                .options
                .get("AutomaticRefreshIntervalDays")
                .and_then(|value| value.as_i64())?;
            let days = u64::try_from(days).ok().filter(|days| *days > 0)?;
            Some((library.id, days))
        })
        .collect();

    let existing_ids: Vec<uuid::Uuid> = scheduled.keys().copied().collect();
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

/// Reduce filesystem changes to the smallest set of containing directories to
/// scan. Preserves shallow (non-recursive) targets when a file changes directly
/// inside a library root and skips vanished subdirectories instead of climbing
/// up to the library root.
pub(crate) async fn incremental_scan_targets_async(
    library_paths: &[PathBuf],
    changed_paths: &std::collections::HashSet<PathBuf>,
) -> Vec<emby_scanner::scanner::ScanTarget> {
    use emby_scanner::scanner::ScanTarget;

    let mut canonical_roots = Vec::with_capacity(library_paths.len());
    for root in library_paths {
        let canonical = tokio::fs::canonicalize(root).await.ok();
        let exists = tokio::fs::try_exists(root).await.unwrap_or(false);
        canonical_roots.push((root, canonical, exists));
    }

    let mut recursive_candidates = std::collections::HashSet::new();
    let mut shallow_candidates = std::collections::HashSet::new();

    for changed_path in changed_paths {
        let meta = tokio::fs::symlink_metadata(changed_path).await;
        let (target_dir, is_existing_dir, vanished) = match meta {
            Ok(m) if m.is_dir() => (changed_path.as_path(), true, false),
            Ok(_) => (changed_path.parent().unwrap_or(changed_path), false, false),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                (changed_path.parent().unwrap_or(changed_path), false, true)
            }
            Err(_) => (changed_path.parent().unwrap_or(changed_path), false, false),
        };

        let canonical_changed = canonicalize_existing_ancestor(target_dir).await;
        let Some((matched_root, root_exists, candidate)) = canonical_roots
            .iter()
            .filter_map(|(root, canonical_root, root_exists)| {
                rebase_watcher_directory_with_canonical(
                    root,
                    canonical_root.as_deref(),
                    target_dir,
                    canonical_changed.as_deref(),
                )
                .map(|candidate| (*root, *root_exists, candidate))
            })
            .max_by_key(|(root, _, _)| root.components().count())
        else {
            continue;
        };

        // If the library root exists on disk and the changed path vanished during
        // debounce, do NOT climb up to its parent directory (which may be the
        // library root and trigger a full recursive scan). Deletions are already
        // processed by `Deleted` events.
        if vanished && root_exists {
            let is_sidecar_file = emby_scanner::formats::is_nfo_file(changed_path)
                || emby_scanner::formats::is_subtitle_file(changed_path)
                || emby_scanner::formats::is_image_file(changed_path);
            if !is_sidecar_file {
                continue;
            }
            // Sidecar deletions still refresh their surviving immediate directory.
            if !tokio::fs::try_exists(&candidate).await.unwrap_or(false) {
                continue;
            }
        }

        if candidate == *matched_root {
            // A change directly inside a library root (e.g. `/media/Movies/A.mkv`)
            // MUST only shallow-scan the root directory, never recurse into every
            // movie subdirectory!
            let _ = is_existing_dir;
            shallow_candidates.insert(candidate);
        } else {
            recursive_candidates.insert(candidate);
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
    targets.sort_by(|a, b| a.path().cmp(b.path()));
    targets
}

#[cfg(test)]
pub(crate) async fn incremental_scan_paths_async(
    library_paths: &[PathBuf],
    changed_paths: &std::collections::HashSet<PathBuf>,
) -> Vec<PathBuf> {
    incremental_scan_targets_async(library_paths, changed_paths)
        .await
        .into_iter()
        .map(|target| target.path().to_path_buf())
        .collect()
}

async fn canonicalize_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut tail = Vec::new();
    for ancestor in path.ancestors() {
        if let Ok(mut canonical) = tokio::fs::canonicalize(ancestor).await {
            for component in tail.into_iter().rev() {
                canonical.push(component);
            }
            return Some(canonical);
        }
        if let Some(name) = ancestor.file_name() {
            tail.push(name.to_os_string());
        } else {
            break;
        }
    }
    None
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
) -> (Option<PathBuf>, Vec<PathBuf>) {
    let expected_nfo = if item_type.eq_ignore_ascii_case("Series") {
        "tvshow.nfo"
    } else if item_type.eq_ignore_ascii_case("Season") {
        "season.nfo"
    } else {
        return (None, Vec::new());
    };
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return (None, Vec::new());
    };
    let mut nfo_path = None;
    let mut image_paths = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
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
    (nfo_path, image_paths)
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

/// 扫描媒体库，把发现的文件写入数据库，并触发后续自动处理。
pub(crate) async fn run_library_scan(
    state: &emby_core::state::AppState,
    library_id: Option<uuid::Uuid>,
    incremental_paths: Option<&std::collections::HashSet<PathBuf>>,
    skip_enrichment: bool,
    include_active_imports: bool,
    cancel_rx: Option<watch::Receiver<bool>>,
) -> anyhow::Result<()> {
    use emby_db::repo::items::MediaItemInsert;
    use emby_db::repo::{items, libraries};
    use emby_scanner::scanner::{
        ScanOptions, ScanTarget, scan_targets_stream_with_options_cancelable,
    };
    use serde_json::json;

    if scan_is_cancelled(&cancel_rx) {
        return Ok(());
    }

    // 获取要扫描的媒体库列表
    let libs = libraries::get_all(&state.db).await?;
    let targets: Vec<_> = if let Some(lid) = library_id {
        libs.into_iter().filter(|l| l.id == lid).collect()
    } else {
        libs
    }
    .into_iter()
    .filter(|library| include_active_imports || !state.is_library_import_active(library.id))
    .collect();

    // 读取运行时配置
    let rt = state.runtime_config.read().await.clone();
    let proxy_url = rt.http_proxy.clone();
    let delete_protect_min_items = rt.scan_delete_protect_min_items;
    let delete_protect_max_ratio_percent = rt.scan_delete_protect_max_ratio_percent;
    let enhancements = rt.enhancements.clone().sanitized();
    // 服务器全局元数据语言与分级地区（fallback）
    let global_metadata_lang = rt
        .preferred_metadata_language
        .clone()
        .unwrap_or_else(|| "zh-CN".into());
    let global_metadata_country = rt.effective_metadata_country().to_string();
    let tvdb_available =
        emby_core::state::non_empty_config_value(rt.tvdb_api_key.clone()).is_some();

    for lib in targets {
        if scan_is_cancelled(&cancel_rx) {
            info!(
                "Library scan cancelled before starting library {}",
                lib.name
            );
            break;
        }
        let library_scan_lock = state.library_scan_lock(lib.id);
        let _library_scan_guard = library_scan_lock.lock().await;

        let is_incremental_scan = incremental_paths.is_some();
        let library_paths = configured_library_root_paths(&lib.paths);

        if library_paths.is_empty() {
            warn!("Library {} has no paths configured", lib.name);
            continue;
        }

        let effective_options =
            emby_core::library_options::effective_library_options(&lib.options, &lib.r#type);
        let opts = &effective_options;
        let mount_sentinel_file = library_mount_sentinel_file(opts);
        let allow_mass_delete = library_option_bool(opts, "LinlangAllowMassDelete", false);

        let scan_targets = match incremental_paths {
            Some(paths) => {
                let resolved = incremental_scan_targets_async(&library_paths, paths).await;
                if resolved.is_empty() {
                    debug!(
                        library = %lib.name,
                        library_id = %lib.id,
                        "Incremental scan had no surviving target paths; skipping without full-library fallback"
                    );
                    continue;
                }
                resolved
            }
            None => library_paths
                .iter()
                .cloned()
                .map(ScanTarget::RecursiveDir)
                .collect(),
        };

        if !is_incremental_scan
            && let Err(reason) =
                check_library_mount_health(&library_paths, mount_sentinel_file.as_deref()).await
        {
            error!(
                library = %lib.name,
                library_id = %lib.id,
                reason,
                "Aborting library scan because mount health check failed; preserving existing catalog"
            );
            continue;
        }

        if is_incremental_scan {
            info!(
                "Incrementally scanning library: {} ({}) across {} changed target(s)",
                lib.name,
                lib.id,
                scan_targets.len()
            );
        } else {
            info!("Scanning library: {} ({})", lib.name, lib.id);
        }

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
            tokio::fs::try_exists(state.config.data_dir.join("mediainfo"))
                .await
                .unwrap_or(false);

        // 元数据语言与分级地区：媒体库 > 服务器全局 > 默认值
        let metadata_lang = opts
            .get("PreferredMetadataLanguage")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&global_metadata_lang)
            .to_string();
        let metadata_country = opts
            .get("MetadataCountryCode")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_uppercase())
            .unwrap_or_else(|| global_metadata_country.clone());
        let provider_bundle =
            ProviderBundle::from_app_state(state, &rt, &metadata_lang, &metadata_country);

        // 扫描选项
        let scan_opts = ScanOptions {
            ignore_hidden: opts
                .get("IgnoreHiddenFiles")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            ignore_extensions: opts
                .get("IgnoreFileExtensions")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default(),
            sample_ignore_size: opts
                .get("SampleIgnoreSize")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
        };

        // EnableRealtimeMonitor — 已在 watcher 里处理，这里只记录
        let realtime = opts
            .get("EnableRealtimeMonitor")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !realtime {
            debug!("Library {}: realtime monitor disabled", lib.name);
        }

        // Stream discovered entries into a bounded queue. This lets a large
        // library scan overlap directory traversal with database ingestion
        // without retaining every DiscoveredItem in memory.
        let (scan_tx, mut scan_rx) = mpsc::channel(512);
        let scan_targets_for_task = scan_targets.clone();
        let scan_options_for_task = scan_opts.clone();
        let scan_semaphore = state.io_semaphore.clone();
        let cancel_rx_for_walk = cancel_rx.clone();
        let scan_task = tokio::spawn(async move {
            scan_targets_stream_with_options_cancelable(
                &scan_targets_for_task,
                scan_semaphore,
                &scan_options_for_task,
                &scan_tx,
                cancel_rx_for_walk,
            )
            .await
        });

        // Collect only compact paths for later deletion reconciliation.
        // A HashSet doubles the already unavoidable path allocation with a
        // large bucket table.  Full-library reconciliation only needs exact
        // membership, so a sorted unique vector has a much smaller memory
        // footprint for hundreds of thousands of files.
        let mut scanned_paths: Vec<String> = Vec::new();
        let mut discovered_count = 0usize;

        // 把发现的文件写入数据库（跳过已存在的）
        // 同时收集"已存在但未刮削"的 item，也加入刮削队列
        let mut inserted = 0;
        let mut inserted_ids = Vec::new();
        let mut new_entity_ids = std::collections::HashSet::new();
        let mut skip_enrichment_new_ids = Vec::new();
        let mut updated_ids = Vec::new();
        let mut updated_count = 0usize;
        let mut removed_public_ids = Vec::new();
        let mut removed_count = 0usize;
        let mut new_items = MetadataWorkQueue::new(extract_previews_after_scan)?;
        // A full TV-library scan commonly sees hundreds of episodes for the
        // same show. Hierarchy rows are stable throughout this scan, so reuse
        // them instead of repeatedly querying/rewriting the same Series and
        // Season records. Metadata itself is still refreshed after the scan.
        let mut scanned_series: std::collections::HashMap<SeriesScanKey, HierarchyItem> =
            std::collections::HashMap::new();
        let read_series_local_metadata =
            scrape_options_for_item(opts, "Series").read_local_metadata;
        let mut scanned_seasons: std::collections::HashMap<
            (uuid::Uuid, Option<i32>),
            HierarchyItem,
        > = std::collections::HashMap::new();
        let mut tv_folder_local_cache: std::collections::HashMap<
            (PathBuf, &'static str),
            (Option<PathBuf>, Vec<PathBuf>),
        > = std::collections::HashMap::new();
        let mut touched_series_ids: std::collections::HashSet<uuid::Uuid> =
            std::collections::HashSet::new();

        let mut discovered_batch = Vec::with_capacity(256);
        while scan_rx.recv_many(&mut discovered_batch, 256).await > 0 {
            if scan_is_cancelled(&cancel_rx) {
                discovered_batch.clear();
                break;
            }
            let batch_paths = discovered_batch
                .iter()
                .map(|item| item.media_path.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            let mut existing_by_path =
                items::get_scanner_items_by_paths(&state.db, lib.id, &batch_paths)
                    .await?
                    .into_iter()
                    .map(|item| (item.path.clone(), item))
                    .collect::<std::collections::HashMap<_, _>>();
            let mut batch_seen = std::collections::HashSet::with_capacity(discovered_batch.len());
            for discovered in discovered_batch.drain(..) {
                let path_str = discovered.media_path.to_string_lossy().to_string();
                if !batch_seen.insert(path_str.clone()) {
                    continue;
                }
                scanned_paths.push(path_str.clone());
                discovered_count += 1;
                let raw_file_stem = discovered
                    .media_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Unknown");
                let is_strm = is_strm_path(&path_str);
                // A number of importers write URL-escaped remote filenames as the
                // `.strm` filename. Decode that *display* value before parsing it,
                // but keep the filesystem path and target URL entirely verbatim.
                let file_stem = strm_display_file_stem(raw_file_stem, is_strm);
                let parsed_file_name = parse_media_name(&file_stem);
                let movie_folder = (lib.r#type == "movies")
                    .then(|| {
                        movie_folder_context(&discovered.media_path, &library_paths, &file_stem)
                    })
                    .flatten();
                let resolved_strm_source = if is_strm {
                    read_resolved_strm_source(&discovered.media_path).await
                } else {
                    None
                };
                let resolved_strm_target = resolved_strm_source
                    .as_ref()
                    .map(emby_media::strm::MediaSource::as_ffmpeg_input);
                let media_read_path = match resolved_strm_source.as_ref() {
                    Some(emby_media::strm::MediaSource::Local { path }) => path.clone(),
                    _ => discovered.media_path.clone(),
                };

                // 已存在：检查是否已刮削（provider_ids 非空说明已刮削过）
                if let Some(mut existing) = existing_by_path.remove(&path_str) {
                    if is_strm {
                        if let Some(decoded_name) =
                            decode_percent_encoded_display_text(&existing.name)
                        {
                            items::update_scanned_display_name(
                                &state.db,
                                existing.id,
                                &decoded_name,
                            )
                            .await?;
                            info!(
                                "Decoded URL-escaped STRM display name: '{}' -> '{}'",
                                existing.name, decoded_name
                            );
                            existing.name = decoded_name;
                        }
                    }
                    let strm_content_changed = if is_strm {
                        if let Some(strm_target) = resolved_strm_target.as_deref() {
                            let current_target = existing.strm_target.as_deref();
                            let target_changed = current_target != Some(strm_target);
                            let content_changed =
                                strm_target_content_changed(current_target, strm_target);
                            let patch_paths = |sources: &serde_json::Value| {
                                replace_media_source_paths(sources, strm_target)
                            };
                            if target_changed
                                || patch_paths(&existing.media_sources) != existing.media_sources
                            {
                                items::update_strm_target(
                                    &state.db,
                                    existing.id,
                                    strm_target,
                                    patch_paths,
                                )
                                .await?;
                                existing.strm_target = Some(strm_target.to_string());
                                info!(
                                    "Updated STRM target/media source for '{}': {}",
                                    existing.name,
                                    media_target_for_log(strm_target)
                                );
                            }
                            if content_changed {
                                items::invalidate_media_info_for_version(&state.db, existing.id)
                                    .await?;
                                remove_version_caches(&state.config.cache_dir, existing.id).await;
                                emby_media::probe::delete_central_mediainfo_sidecar(
                                    &state.config.data_dir,
                                    &discovered.media_path,
                                )
                                .await;
                                existing.media_streams = json!([]);
                                existing.size = Some(0);
                                info!(
                                    item_id = %existing.id,
                                    name = %existing.name,
                                    "STRM target asset path changed; invalidated stored media info and preview caches"
                                );
                            }
                            content_changed
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    // Detect in-place replacement of local non-STRM media files
                    // (e.g. upgrading 1080p -> 4K at the same path) so stale
                    // technical streams/resolution and preview caches are invalidated.
                    let local_file_size_changed = if !is_strm
                        && !media_streams_are_missing(&existing.media_streams)
                        && let Some(stored_size) = existing.size.filter(|s| *s > 0)
                    {
                        match tokio::fs::metadata(&discovered.media_path).await {
                            Ok(meta)
                                if meta.is_file()
                                    && i64::try_from(meta.len()).ok().is_some_and(
                                        |disk_size| disk_size > 0 && disk_size != stored_size,
                                    ) =>
                            {
                                items::invalidate_media_info_for_version(&state.db, existing.id)
                                    .await?;
                                remove_version_caches(&state.config.cache_dir, existing.id).await;
                                emby_media::probe::delete_central_mediainfo_sidecar(
                                    &state.config.data_dir,
                                    &discovered.media_path,
                                )
                                .await;
                                existing.media_streams = json!([]);
                                info!(
                                    item_id = %existing.id,
                                    path = %discovered.media_path.display(),
                                    stored_size,
                                    disk_size = meta.len(),
                                    "Local media file size changed; invalidated stored media info and preview caches"
                                );
                                true
                            }
                            _ => false,
                        }
                    } else {
                        false
                    };
                    // Synchronize sibling external subtitle additions/removals for
                    // already-indexed media without disturbing embedded streams.
                    if !(lib.r#type == "tvshows" && existing.r#type != "Episode") {
                        let desired_external_subtitles =
                            build_external_subtitle_streams(&discovered.subtitle_paths, &file_stem);
                        if existing_external_subtitles_differ(
                            &existing.media_streams,
                            &desired_external_subtitles,
                        ) && items::sync_external_subtitles(
                            &state.db,
                            existing.id,
                            &desired_external_subtitles,
                        )
                        .await?
                        {
                            updated_count += 1;
                            if updated_ids.len() < MAX_LIBRARY_CHANGED_ITEM_IDS {
                                updated_ids.push(existing.id);
                            }
                            debug!(
                                item_id = %existing.id,
                                name = %existing.name,
                                "Synced external subtitle streams during library scan"
                            );
                        }
                    }
                    if lib.r#type == "tvshows" && existing.r#type != "Episode" {
                        warn!(
                            "Rebuilding TV library item with wrong type: {} was {}",
                            existing.name, existing.r#type
                        );
                        let cleanup = items::delete(&state.db, existing.id).await?;
                        remove_deleted_media_cache(state, &cleanup).await;
                    } else if lib.r#type == "tvshows" {
                        let episode = parse_episode_name_for_path(
                            &file_stem,
                            &discovered.media_path,
                            &library_paths,
                        );
                        let (series_nfo, series_images) = if let Some(dir) =
                            episode.series_dir.as_ref()
                        {
                            let cache_key = (dir.clone(), "Series");
                            if let Some(cached) = tv_folder_local_cache.get(&cache_key) {
                                cached.clone()
                            } else {
                                let discovered_local =
                                    discover_tv_folder_local_metadata(dir, "Series").await;
                                tv_folder_local_cache.insert(cache_key, discovered_local.clone());
                                discovered_local
                            }
                        } else {
                            (None, Vec::new())
                        };
                        let (season_nfo, season_images) = if let Some(dir) =
                            episode.season_dir.as_ref()
                        {
                            let cache_key = (dir.clone(), "Season");
                            if let Some(cached) = tv_folder_local_cache.get(&cache_key) {
                                cached.clone()
                            } else {
                                let discovered_local =
                                    discover_tv_folder_local_metadata(dir, "Season").await;
                                tv_folder_local_cache.insert(cache_key, discovered_local.clone());
                                discovered_local
                            }
                        } else {
                            (None, Vec::new())
                        };
                        let series_key = series_scan_key(&episode);
                        let series = if let Some(series) = scanned_series.get(&series_key) {
                            series.clone()
                        } else {
                            // Resolve by the freshly parsed directory identity
                            // on every rescan. Reusing `existing.series_id`
                            // blindly preserves historical parser mistakes and
                            // leaves one physical show split across Series rows.
                            let resolved = ensure_series_item(
                                &state.db,
                                lib.id,
                                &episode.series_name,
                                &episode.series_search_name,
                                episode.year,
                                episode.series_dir.as_deref(),
                                series_nfo.as_deref(),
                                read_series_local_metadata,
                            )
                            .await?;
                            let series = HierarchyItem {
                                needs_scrape: resolved.needs_metadata_or_artwork(
                                    "Series",
                                    opts,
                                    &series_images,
                                    is_incremental_scan,
                                ),
                                display_name: Some(if resolved.has_provider_ids {
                                    resolved
                                        .display_name
                                        .clone()
                                        .unwrap_or_else(|| episode.series_name.clone())
                                } else {
                                    episode.series_name.clone()
                                }),
                                ..resolved
                            };
                            scanned_series.insert(series_key, series.clone());
                            series
                        };
                        let series_display_name = series
                            .display_name
                            .clone()
                            .unwrap_or_else(|| episode.series_name.clone());
                        let season_key = (series.id, episode.season_number);
                        let season = if let Some(season) = scanned_seasons.get(&season_key) {
                            season.clone()
                        } else {
                            let resolved = ensure_season_item(
                                &state.db,
                                lib.id,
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
                            scanned_seasons.insert(season_key, season.clone());
                            season
                        };
                        let season_display_name = season
                            .display_name
                            .clone()
                            .unwrap_or_else(|| season_display_name(episode.season_number));
                        if refresh_metadata && series.needs_scrape {
                            queue_series_metadata_item(
                                &mut new_items,
                                series.id,
                                episode.series_search_name.clone(),
                                episode.year,
                                series.force_title_search,
                                episode.series_dir.clone(),
                                series_nfo,
                                series_images,
                            )
                            .await?;
                        }
                        if refresh_metadata && season.needs_scrape {
                            queue_season_metadata_item(
                                &mut new_items,
                                season.id,
                                season_display_name.clone(),
                                episode.season_dir.clone(),
                                season_nfo,
                                season_images,
                            )
                            .await?;
                        }

                        let parsed_episode_name = episode
                            .episode_title
                            .clone()
                            .unwrap_or_else(|| file_stem.to_string());
                        let managed_extra_patch = json!({
                            "SeriesName": series_display_name,
                            "SeasonName": season_display_name,
                        });
                        let extra_managed_differs = existing.extra_data.get("SeriesName")
                            != managed_extra_patch.get("SeriesName")
                            || existing.extra_data.get("SeasonName")
                                != managed_extra_patch.get("SeasonName");
                        let needs_structure_update = existing.r#type != "Episode"
                            || existing.parent_id != Some(season.id)
                            || existing.series_id != Some(series.id)
                            || existing.season_id != Some(season.id)
                            || existing.index_number != episode.episode_number
                            || existing.parent_index_number != episode.season_number
                            || extra_managed_differs;
                        let structure_update = if needs_structure_update {
                            items::update_tv_episode_structure(
                                &state.db,
                                existing.id,
                                season.id,
                                series.id,
                                season.id,
                                episode.episode_number,
                                episode.season_number,
                                &managed_extra_patch,
                            )
                            .await?
                        } else {
                            items::EpisodeStructureUpdate::Unchanged
                        };
                        let episode_identity_reset =
                            structure_update == items::EpisodeStructureUpdate::IdentityReset;

                        // 未刮削、未探测、集号/父剧变更拆分，或配置要求的封面仍缺失时重新入队。
                        // ProviderIds 只能说明识别成功，不能说明图片下载也已完成。
                        let has_sibling_sidecar = enhancements.prefer_strm_mediainfo_sidecar
                            && discovered.mediainfo_sidecar_path.is_some();
                        let has_sidecar_candidate = has_sibling_sidecar
                            || (extract_media_info
                                && enhancements.prefer_strm_mediainfo_sidecar
                                && central_mediainfo_dir_exists);
                        let not_scraped = episode_identity_reset
                            || existing.provider_ids == serde_json::json!({});
                        let not_probed = media_info_requires_background_probe(
                            &existing.media_streams,
                            existing.strm_target.as_deref(),
                            enhancements.extract_remote_strm_media_info,
                            has_sidecar_candidate,
                        );
                        let missing_images = episode_identity_reset
                            || item_needs_image_scrape(
                                &existing.r#type,
                                &existing.image_tags,
                                opts,
                                &discovered.image_paths,
                            );
                        let missing_tvdb_crosswalk = item_needs_tvdb_crosswalk(
                            &existing.r#type,
                            &existing.provider_ids,
                            opts,
                            tvdb_available,
                        );
                        let needs_probe =
                            not_probed || strm_content_changed || local_file_size_changed;
                        let wants_media_info = (extract_media_info && needs_probe)
                            || (has_sibling_sidecar
                                && (media_streams_are_missing(&existing.media_streams)
                                    || strm_content_changed
                                    || local_file_size_changed));
                        let needs_metadata = episode_identity_reset
                            || existing_item_needs_metadata_refresh(
                                is_incremental_scan,
                                not_scraped,
                                missing_images,
                                missing_tvdb_crosswalk,
                                discovered.nfo_path.is_some(),
                                !discovered.image_paths.is_empty(),
                            );
                        if needs_structure_update
                            || strm_content_changed
                            || local_file_size_changed
                            || wants_media_info
                        {
                            touched_series_ids.insert(series.id);
                        }
                        if wants_media_info || (refresh_metadata && needs_metadata) {
                            debug!("Re-queuing incomplete item: {}", existing.name);
                            queue_metadata_item_with_local(
                                &mut new_items,
                                existing.id,
                                parsed_episode_name,
                                episode.year,
                                "Episode",
                                Some(discovered.media_path.clone()),
                                Some(media_read_path.clone()),
                                discovered.nfo_path.clone(),
                                discovered.image_paths.clone(),
                                discovered.mediainfo_sidecar_path.clone(),
                                true,
                                strm_content_changed || local_file_size_changed,
                            )
                            .await?;
                        }
                        continue;
                    } else {
                        // ProviderIds 非空不代表图片下载完成；缺少配置要求的封面也要重试。
                        let has_sibling_sidecar = enhancements.prefer_strm_mediainfo_sidecar
                            && discovered.mediainfo_sidecar_path.is_some();
                        let has_sidecar_candidate = has_sibling_sidecar
                            || (extract_media_info
                                && enhancements.prefer_strm_mediainfo_sidecar
                                && central_mediainfo_dir_exists);
                        let not_scraped = existing.provider_ids == serde_json::json!({});
                        let not_probed = media_info_requires_background_probe(
                            &existing.media_streams,
                            existing.strm_target.as_deref(),
                            enhancements.extract_remote_strm_media_info,
                            has_sidecar_candidate,
                        );
                        let missing_images = item_needs_image_scrape(
                            &existing.r#type,
                            &existing.image_tags,
                            opts,
                            &discovered.image_paths,
                        );
                        let missing_tvdb_crosswalk = item_needs_tvdb_crosswalk(
                            &existing.r#type,
                            &existing.provider_ids,
                            opts,
                            tvdb_available,
                        );
                        let needs_probe =
                            not_probed || strm_content_changed || local_file_size_changed;
                        let wants_media_info = (extract_media_info && needs_probe)
                            || (has_sibling_sidecar
                                && (media_streams_are_missing(&existing.media_streams)
                                    || strm_content_changed
                                    || local_file_size_changed));
                        let needs_metadata = existing_item_needs_metadata_refresh(
                            is_incremental_scan,
                            not_scraped,
                            missing_images,
                            missing_tvdb_crosswalk,
                            discovered.nfo_path.is_some(),
                            !discovered.image_paths.is_empty(),
                        );
                        if wants_media_info || (refresh_metadata && needs_metadata) {
                            debug!("Re-queuing incomplete item: {}", existing.name);
                            let existing_type = existing.r#type.clone();
                            queue_metadata_item_with_local(
                                &mut new_items,
                                existing.id,
                                existing.name,
                                existing.production_year,
                                existing_type,
                                Some(discovered.media_path.clone()),
                                Some(media_read_path.clone()),
                                discovered.nfo_path.clone(),
                                discovered.image_paths.clone(),
                                discovered.mediainfo_sidecar_path.clone(),
                                true,
                                strm_content_changed || local_file_size_changed,
                            )
                            .await?;
                        }
                        continue;
                    }
                }

                // strm 文件：读取内容获取真实路径/URL
                // path_str（strm 文件路径）作为数据库 key 用于去重
                // actual_path（真实路径/URL）存入 media_sources 供播放用
                let (db_path, actual_path, container, size) = if is_strm {
                    let Some(real_path) = resolved_strm_target.clone() else {
                        continue;
                    };

                    debug!(
                        "STRM: {} → {}",
                        discovered.media_path.display(),
                        media_target_for_log(&real_path)
                    );
                    // db_path = strm 文件路径（用于去重/删除检测）
                    // actual_path = 真实路径/URL（用于播放）
                    // Emby treats a .strm item as a STRM container entry. It keeps
                    // the target URL/path for playback, but does not derive the
                    // item's media info from the target file.
                    (path_str.clone(), real_path, Some("strm".into()), Some(0))
                } else {
                    let container = discovered
                        .media_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.to_lowercase());
                    let size = tokio::fs::metadata(&discovered.media_path)
                        .await
                        .map(|m| m.len() as i64)
                        .ok();
                    (path_str.clone(), path_str.clone(), container, size)
                };

                let mut parent_id = None;
                let mut series_id = None;
                let mut season_id = None;
                let mut index_number = None;
                let mut parent_index_number = None;
                let mut series_name_for_dto = None;
                let mut season_name_for_dto = None;
                let (name, year, item_type) = if lib.r#type == "tvshows" {
                    let episode = parse_episode_name_for_path(
                        &file_stem,
                        &discovered.media_path,
                        &library_paths,
                    );
                    let (series_nfo, series_images) = if let Some(dir) = episode.series_dir.as_ref()
                    {
                        let cache_key = (dir.clone(), "Series");
                        if let Some(cached) = tv_folder_local_cache.get(&cache_key) {
                            cached.clone()
                        } else {
                            let discovered_local =
                                discover_tv_folder_local_metadata(dir, "Series").await;
                            tv_folder_local_cache.insert(cache_key, discovered_local.clone());
                            discovered_local
                        }
                    } else {
                        (None, Vec::new())
                    };
                    let (season_nfo, season_images) = if let Some(dir) = episode.season_dir.as_ref()
                    {
                        let cache_key = (dir.clone(), "Season");
                        if let Some(cached) = tv_folder_local_cache.get(&cache_key) {
                            cached.clone()
                        } else {
                            let discovered_local =
                                discover_tv_folder_local_metadata(dir, "Season").await;
                            tv_folder_local_cache.insert(cache_key, discovered_local.clone());
                            discovered_local
                        }
                    } else {
                        (None, Vec::new())
                    };
                    let series_key = series_scan_key(&episode);
                    let series = if let Some(series) = scanned_series.get(&series_key) {
                        series.clone()
                    } else {
                        let resolved = ensure_series_item(
                            &state.db,
                            lib.id,
                            &episode.series_name,
                            &episode.series_search_name,
                            episode.year,
                            episode.series_dir.as_deref(),
                            series_nfo.as_deref(),
                            read_series_local_metadata,
                        )
                        .await?;
                        let series = HierarchyItem {
                            needs_scrape: resolved.needs_metadata_or_artwork(
                                "Series",
                                opts,
                                &series_images,
                                is_incremental_scan,
                            ),
                            ..resolved
                        };
                        scanned_series.insert(series_key, series.clone());
                        series
                    };
                    let season_key = (series.id, episode.season_number);
                    let season = if let Some(season) = scanned_seasons.get(&season_key) {
                        season.clone()
                    } else {
                        let resolved_series_name = series
                            .display_name
                            .as_deref()
                            .unwrap_or(&episode.series_name);
                        let resolved = ensure_season_item(
                            &state.db,
                            lib.id,
                            series.id,
                            resolved_series_name,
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
                        scanned_seasons.insert(season_key, season.clone());
                        season
                    };
                    if !skip_enrichment && series.needs_scrape {
                        queue_series_metadata_item(
                            &mut new_items,
                            series.id,
                            episode.series_search_name.clone(),
                            episode.year,
                            series.force_title_search,
                            episode.series_dir.clone(),
                            series_nfo,
                            series_images,
                        )
                        .await?;
                    }
                    if !skip_enrichment && season.needs_scrape {
                        queue_season_metadata_item(
                            &mut new_items,
                            season.id,
                            season
                                .display_name
                                .clone()
                                .unwrap_or_else(|| season_display_name(episode.season_number)),
                            episode.season_dir.clone(),
                            season_nfo,
                            season_images,
                        )
                        .await?;
                    }
                    parent_id = Some(season.id);
                    series_id = Some(series.id);
                    season_id = Some(season.id);
                    index_number = episode.episode_number;
                    parent_index_number = episode.season_number;
                    series_name_for_dto = Some(
                        series
                            .display_name
                            .clone()
                            .unwrap_or_else(|| episode.series_name.clone()),
                    );
                    season_name_for_dto = season
                        .display_name
                        .clone()
                        .or_else(|| Some(season_display_name(episode.season_number)));
                    (
                        episode
                            .episode_title
                            .clone()
                            .unwrap_or_else(|| file_stem.to_string()),
                        episode.year,
                        "Episode".to_string(),
                    )
                } else {
                    let item_type = match lib.r#type.as_str() {
                        "movies" => "Movie",
                        _ => "Video",
                    };
                    let (name, year) = movie_folder
                        .as_ref()
                        .map(|context| (context.name.clone(), context.year))
                        .unwrap_or(parsed_file_name);
                    (name, year, item_type.to_string())
                };
                let mut extra_data = json!({});
                if let Some(obj) = extra_data.as_object_mut() {
                    if let Some(series_name) = series_name_for_dto {
                        obj.insert("SeriesName".into(), json!(series_name));
                    }
                    if let Some(season_name) = season_name_for_dto {
                        obj.insert("SeasonName".into(), json!(season_name));
                    }
                }

                let external_subtitle_streams =
                    build_external_subtitle_streams(&discovered.subtitle_paths, &file_stem);
                let row = MediaItemInsert {
                    name: name.clone(),
                    sort_name: Some(name.to_lowercase()),
                    item_type: item_type.to_string(),
                    library_id: lib.id,
                    parent_id,
                    series_id,
                    season_id,
                    index_number,
                    parent_index_number,
                    // path 始终存文件系统路径（strm 文件路径 / 普通媒体文件路径）
                    // 用于去重检测和删除检测，保证与 scanned_paths 一致
                    path: Some(db_path),
                    production_year: year,
                    date_created: chrono::Utc::now(),
                    container,
                    size,
                    is_folder: false,
                    media_sources: json!([]),
                    media_streams: serde_json::Value::Array(external_subtitle_streams),
                    provider_ids: json!({}),
                    image_tags: json!({}),
                    backdrop_image_tags: json!([]),
                    people: json!([]),
                    genres: json!([]),
                    studios: json!([]),
                    tags: json!([]),
                    // strm 的真实路径/URL 存入强类型 strm_target 列，播放时读取
                    strm_target: is_strm.then_some(actual_path),
                    source_group: if item_type == "Episode" {
                        None
                    } else {
                        movie_folder.map(|context| context.source_group)
                    },
                    extra_data,
                    chapters: json!([]),
                    external_urls: json!([]),
                    remote_trailers: json!([]),
                    locked_fields: json!([]),
                    ..Default::default()
                };

                let (id, entity_id, created_new_entity) =
                    items::insert_with_status(&state.db, &row).await?;
                inserted += 1;
                if let Some(sid) = series_id {
                    touched_series_ids.insert(sid);
                }
                if inserted_ids.len() < MAX_LIBRARY_CHANGED_ITEM_IDS {
                    inserted_ids.push(id);
                }
                let is_playable_media = matches!(item_type.as_str(), "Movie" | "Episode");
                if created_new_entity && is_playable_media {
                    new_entity_ids.insert(entity_id);
                }
                debug!("Added: {} ({})", name, id);
                if skip_enrichment {
                    if created_new_entity
                        && is_playable_media
                        && !state.is_library_import_active(lib.id)
                    {
                        skip_enrichment_new_ids.push(id);
                    }
                } else {
                    queue_metadata_item_with_local_flag(
                        &mut new_items,
                        id,
                        name,
                        year,
                        item_type,
                        Some(discovered.media_path.clone()),
                        Some(media_read_path.clone()),
                        discovered.nfo_path.clone(),
                        discovered.image_paths.clone(),
                        discovered.mediainfo_sidecar_path.clone(),
                        true,
                        false,
                        is_playable_media,
                    )
                    .await?;
                }
            }
        }

        drop(scan_rx);
        let result = scan_task
            .await
            .map_err(|error| anyhow::anyhow!("Scanner task failed: {error}"))??;
        let scan_cancelled = scan_is_cancelled(&cancel_rx);
        let has_metadata_work = !new_items.is_empty();
        let metadata_work = new_items.finish().await?;
        info!(
            "Library {}: found {} media files, {} errors{}",
            lib.name,
            discovered_count,
            result.errors.len(),
            if scan_cancelled { " (cancelled)" } else { "" }
        );
        let scan_had_errors = !result.errors.is_empty();
        for err in &result.errors {
            warn!("Scan error: {err}");
        }
        scanned_paths.sort_unstable();
        scanned_paths.dedup();

        info!("Library {}: inserted {} new items", lib.name, inserted);

        // ── 清理已删除的文件 ──────────────────────────────────────────
        let mut reconciliation_blocked = false;
        if scan_cancelled {
            info!(
                "Library {}: skipping deleted-file reconciliation because scan was cancelled",
                lib.name
            );
            reconciliation_blocked = true;
        } else if is_incremental_scan {
            debug!(
                "Library {}: skipping deleted-file reconciliation for incremental scan",
                lib.name
            );
        } else if scan_had_errors {
            warn!(
                "Library {}: skipping deleted-file reconciliation because the scan had errors",
                lib.name
            );
            reconciliation_blocked = true;
        } else {
            let existing_db_count = count_library_physical_versions(&state.db, lib.id).await?;
            if let Err(reason) = evaluate_reconcile_delete_protection(
                existing_db_count,
                scanned_paths.len(),
                existing_db_count,
                delete_protect_min_items,
                delete_protect_max_ratio_percent,
                allow_mass_delete,
            ) && scanned_paths.is_empty()
            {
                error!(
                    library = %lib.name,
                    library_id = %lib.id,
                    existing_db_count,
                    discovered_count = scanned_paths.len(),
                    reason,
                    "Mount-anomaly protection tripped: skipping deleted-file reconciliation"
                );
                reconciliation_blocked = true;
            } else {
                // Evaluate deletion candidates in bounded keyset pages before
                // executing any delete batch so a detached or partially mounted
                // library cannot lose its first batch before crossing the
                // protection threshold.
                let mut pending_deletes: Vec<(uuid::Uuid, i64, String)> = Vec::new();
                let mut cursor: Option<uuid::Uuid> = None;
                const RECONCILE_PATH_PAGE_SIZE: i64 = 5_000;
                'reconcile_pages: loop {
                    let page = items::list_library_physical_paths_after(
                        &state.db,
                        lib.id,
                        cursor,
                        RECONCILE_PATH_PAGE_SIZE,
                    )
                    .await?;
                    if page.is_empty() {
                        break;
                    }
                    cursor = page.last().map(|(id, _, _)| *id);
                    let page_len = page.len();
                    for (item_id, public_id, path) in page {
                        if scanned_paths.binary_search(&path).is_ok() {
                            continue;
                        }
                        let next_missing = pending_deletes.len() + 1;
                        if let Err(reason) = evaluate_reconcile_delete_protection(
                            existing_db_count,
                            scanned_paths.len(),
                            next_missing,
                            delete_protect_min_items,
                            delete_protect_max_ratio_percent,
                            allow_mass_delete,
                        ) {
                            error!(
                                library = %lib.name,
                                library_id = %lib.id,
                                existing_db_count,
                                discovered_count = scanned_paths.len(),
                                missing_at_least = next_missing,
                                reason,
                                "Mass-deletion protection tripped: aborting reconciliation with zero deletions"
                            );
                            reconciliation_blocked = true;
                            pending_deletes.clear();
                            break 'reconcile_pages;
                        }
                        if pending_deletes.len() < MAX_RECONCILE_REMOVED_PATH_LOGS {
                            debug!("Queued deleted file for removal: {path}");
                        } else if pending_deletes.len() == MAX_RECONCILE_REMOVED_PATH_LOGS {
                            debug!(
                                "Additional removed paths omitted from debug logging during this scan"
                            );
                        }
                        pending_deletes.push((item_id, public_id, path));
                    }
                    if (page_len as i64) < RECONCILE_PATH_PAGE_SIZE {
                        break;
                    }
                }

                if !reconciliation_blocked && !pending_deletes.is_empty() {
                    removed_count = pending_deletes.len();
                    for (_, public_id, _) in
                        pending_deletes.iter().take(MAX_LIBRARY_CHANGED_ITEM_IDS)
                    {
                        removed_public_ids.push(*public_id);
                    }
                    for chunk in pending_deletes.chunks(SCAN_RECONCILE_DELETE_BATCH_SIZE) {
                        let ids: Vec<uuid::Uuid> = chunk.iter().map(|(id, _, _)| *id).collect();
                        let deleted_summaries: Vec<emby_core::webhook::DeletedItemSummary> =
                            if state.has_deleted_webhook_subscribers()
                                && !state.is_library_import_active(lib.id)
                            {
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
                                        warn!(library_id = %lib.id, %error, "Failed to load item snapshots for library.deleted webhook");
                                        Vec::new()
                                    }
                                }
                            } else {
                                Vec::new()
                            };
                        let cleanup = items::delete_many(&state.db, &ids).await?;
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
                        lib.name, removed_count
                    );
                }
            }
        }

        let deferred_orphan_prune = state.take_tv_orphan_prune_needed(lib.id);
        if lib.r#type == "tvshows"
            && !reconciliation_blocked
            && (!is_incremental_scan || deferred_orphan_prune)
        {
            let orphaned_public_ids =
                remove_orphaned_tv_hierarchy(state, lib.id, None, None).await?;
            if !orphaned_public_ids.is_empty() {
                info!(
                    library = %lib.name,
                    removed = orphaned_public_ids.len(),
                    "Removed orphaned synthetic TV hierarchy items"
                );
                let remaining =
                    MAX_LIBRARY_CHANGED_ITEM_IDS.saturating_sub(removed_public_ids.len());
                removed_public_ids.extend(orphaned_public_ids.iter().take(remaining).copied());
                removed_count += orphaned_public_ids.len();
            }
        }

        emby_db::repo::libraries::touch_scan(&state.db, lib.id).await?;
        emby_db::repo::items::refresh_library_item_counts(&state.db, lib.id).await?;
        state.invalidate_media_read_cache().await;

        // ── LibraryChanged 广播（防抖：只在有实际变化时广播一次）────────
        // 不在每个 item 插入时广播，而是整个库扫描完成后统一广播一次
        // 这样大批量入库时也只触发一次客户端刷新
        if inserted > 0 || removed_count > 0 || updated_count > 0 {
            let added_public_ids = if inserted <= MAX_LIBRARY_CHANGED_ITEM_IDS {
                emby_db::repo::public_ids::media_version_public_ids(&state.db, &inserted_ids)
                    .await?
            } else {
                Vec::new()
            };
            let updated_public_ids = if updated_count <= MAX_LIBRARY_CHANGED_ITEM_IDS {
                emby_db::repo::public_ids::media_version_public_ids(&state.db, &updated_ids).await?
            } else {
                Vec::new()
            };
            let added_ids = library_changed_item_ids(&added_public_ids, inserted);
            let removed_ids = library_changed_item_ids(&removed_public_ids, removed_count);
            let broadcast_updated_ids =
                library_changed_item_ids(&updated_public_ids, updated_count);
            let msg = emby_core::state::WsMessage {
                message_type: "LibraryChanged".into(),
                data: serde_json::json!({
                    "ItemsAdded": added_ids,
                    "ItemsRemoved": removed_ids,
                    "ItemsUpdated": broadcast_updated_ids,
                    "FoldersAddedTo": [lib.public_id.to_string()],
                    "FoldersRemovedFrom": [],
                    "IsEmpty": false,
                }),
                message_id: uuid::Uuid::new_v4().to_string(),
            };
            state.broadcast_ws(msg);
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
            state.emit_webhook(emby_core::webhook::WebhookEvent::LibraryNew {
                library_id: lib.id,
                item_ids: skip_enrichment_new_ids,
            });
        }
        if scan_cancelled {
            break;
        }
        if has_metadata_work {
            let MetadataWork {
                hierarchy_items,
                media_items,
                spool,
                captured_ids,
            } = metadata_work;
            let pool = state.db.clone();
            let cache_dir = state.config.cache_dir.clone();
            let data_dir = state.config.data_dir.clone();
            let providers_for_spawn = provider_bundle.clone();
            let proxy_for_spawn = proxy_url.clone();
            let lang_for_spawn = metadata_lang.clone();
            let lib_options_for_spawn = opts.clone();
            let state_for_marker_detection = state.clone();
            let post_scan_task_concurrency = enhancements
                .media_info_concurrency
                .max(enhancements.metadata_scrape_concurrency)
                .clamp(1, 16);
            let probe_semaphore = Arc::clone(&state.probe_semaphore);
            let background_probe_gate = Arc::clone(&state.background_probe_gate);
            let metadata_scrape_gate = Arc::clone(&state.metadata_scrape_gate);
            let remote_strm_throttle = Arc::clone(&state.remote_strm_throttle);
            let enhancements_for_spawn = enhancements.clone();
            let marker_library_id = lib.id;
            let preview_item_ids = captured_ids;
            let state_for_preview_extraction = state.clone();
            let defer_movie_collection_sync = lib.r#type == "movies"
                && opts
                    .get("ImportCollections")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
            let touched_tmdb_collections: Arc<
                tokio::sync::Mutex<std::collections::HashMap<String, Option<String>>>,
            > = Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
            let metadata_updated = Arc::new(AtomicBool::new(false));
            let cancel_rx_for_post = cancel_rx.clone();
            let scan_new_entity_ids = Arc::new(new_entity_ids);
            let notified_new_entities: Arc<
                std::sync::Mutex<std::collections::HashSet<uuid::Uuid>>,
            > = Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));

            {
                let process_queued_item =
                    |queued: QueuedMetadataItem,
                     preloaded_row: Option<emby_db::models::MediaItemRow>| {
                        let pool = pool.clone();
                        let cache_dir = cache_dir.clone();
                        let data_dir = data_dir.clone();
                        let providers_for_spawn = providers_for_spawn.clone();
                        let probe_semaphore = Arc::clone(&probe_semaphore);
                        let background_probe_gate = Arc::clone(&background_probe_gate);
                        let metadata_scrape_gate = Arc::clone(&metadata_scrape_gate);
                        let remote_strm_throttle = Arc::clone(&remote_strm_throttle);
                        let enhancements = enhancements_for_spawn.clone();
                        let proxy_for_spawn = proxy_for_spawn.clone();
                        let lang_for_spawn = lang_for_spawn.clone();
                        let lib_options_for_spawn = lib_options_for_spawn.clone();
                        let touched_tmdb_collections = Arc::clone(&touched_tmdb_collections);
                        let metadata_updated = Arc::clone(&metadata_updated);
                        let cancel_rx = cancel_rx_for_post.clone();
                        let state_for_webhook = state_for_marker_detection.clone();
                        let scan_new_entity_ids = Arc::clone(&scan_new_entity_ids);
                        let notified_new_entities = Arc::clone(&notified_new_entities);
                        async move {
                            if scan_is_cancelled(&cancel_rx) {
                                return;
                            }
                            let item_id = queued.id;
                            let force_title_search = queued.force_title_search;
                            let is_new = queued.is_new;
                            let name = queued.name;
                            let year = queued.year;
                            let item_type = queued.item_type;
                            let stored_row = match preloaded_row {
                                Some(row) => row,
                                None => match items::get_by_id(&pool, item_id).await {
                                    Ok(Some(row)) => row,
                                    Ok(None) => {
                                        warn!(
                                            "Skipping background processing for missing item {item_id}"
                                        );
                                        return;
                                    }
                                    Err(error) => {
                                        warn!(
                                            "Cannot load item {item_id} for background processing: {error}"
                                        );
                                        return;
                                    }
                                },
                            };

                            // 媒体探测（统一走 resolve_media_probe，复用目录枚举到的 sidecar 提示避免网盘多余 stat）
                            if stored_row.is_playable()
                                && let Some(path) = stored_row.play_path()
                            {
                                let has_sidecar_candidate = !queued.force_live_probe
                                    && enhancements.prefer_strm_mediainfo_sidecar
                                    && (queued.mediainfo_sidecar_path.is_some()
                                        || central_mediainfo_dir_exists);
                                let needs_media_info = queued.force_live_probe
                                    || media_info_requires_background_probe(
                                        &stored_row.media_streams,
                                        stored_row.strm_target(),
                                        enhancements.extract_remote_strm_media_info,
                                        has_sidecar_candidate,
                                    );
                                if needs_media_info {
                                    let source =
                                        emby_media::strm::MediaSource::from_resolved_strm_target(
                                            path.to_owned(),
                                        );
                                    let known_sibling_sidecar = queued
                                        .sibling_sidecar_checked
                                        .then_some(queued.mediainfo_sidecar_path.as_deref());
                                    match emby_media::probe::resolve_media_probe(
                                        emby_media::probe::MediaProbeRequest {
                                            intent: emby_media::probe::ProbeIntent::Scan,
                                            source: &source,
                                            media_path: stored_row.path.as_deref().map(Path::new),
                                            data_dir: &data_dir,
                                            prefer_sidecar: !queued.force_live_probe
                                                && enhancements.prefer_strm_mediainfo_sidecar,
                                            persist_mode: enhancements.persist_media_info_mode,
                                            allow_live_probe: extract_media_info,
                                            allow_remote_strm_probe: enhancements
                                                .extract_remote_strm_media_info,
                                            remote_strm_interval_ms: enhancements
                                                .remote_strm_probe_interval_ms,
                                            probe_semaphore: &probe_semaphore,
                                            background_probe_gate: Some(&background_probe_gate),
                                            remote_strm_throttle: Some(&remote_strm_throttle),
                                            known_sibling_sidecar,
                                            check_central_sidecar: central_mediainfo_dir_exists,
                                            known_local_file_size: stored_row.size,
                                        },
                                    )
                                    .await
                                    {
                                        Ok(Some(resolved)) => {
                                            if let Err(e) = items::persist_probed_media(
                                                &pool,
                                                item_id,
                                                &resolved.result.to_db_fields(),
                                            )
                                            .await
                                            {
                                                warn!(
                                                    "Failed to update media info for {item_id}: {e}"
                                                );
                                            } else {
                                                info!("Probed media info for '{name}'");
                                            }
                                        }
                                        Ok(None) => {}
                                        Err(e) => warn!("Probe failed for '{name}': {e}"),
                                    }
                                }
                            }

                            if scan_is_cancelled(&cancel_rx) {
                                return;
                            }

                            // 刮削元数据（使用媒体库指定的语言、分级地区和选项）
                            if refresh_metadata {
                                let sources = providers_for_spawn.scrape_sources();
                                let has_local_metadata =
                                    queued.nfo_path.is_some() || !queued.image_paths.is_empty();
                                if sources.is_empty() && !has_local_metadata {
                                    debug!(
                                        "No metadata providers or local metadata configured, skipping scrape for '{name}'"
                                    );
                                } else {
                                    let mpath = if queued.media_path.is_some() {
                                        queued.media_path.clone()
                                    } else {
                                        stored_row.path.as_deref().map(std::path::PathBuf::from)
                                    };

                                    let mut scrape_opts =
                                        scrape_options_for_item(&lib_options_for_spawn, &item_type);
                                    scrape_opts.force_title_search = force_title_search;
                                    scrape_opts.defer_collection_sync = defer_movie_collection_sync
                                        && item_type.eq_ignore_ascii_case("Movie");
                                    scrape_opts.reuse_existing_canonical = true;

                                    let _scrape_permit = metadata_scrape_gate.acquire().await;
                                    if scan_is_cancelled(&cancel_rx) {
                                        return;
                                    }
                                    match emby_metadata::scraper::scrape_item_full(
                                        &pool,
                                        item_id,
                                        &name,
                                        year,
                                        &item_type,
                                        &sources,
                                        mpath.as_deref(),
                                        queued.nfo_path.as_deref(),
                                        &queued.image_paths,
                                        &cache_dir,
                                        Some(&lang_for_spawn),
                                        proxy_for_spawn.as_deref(),
                                        &scrape_opts,
                                    )
                                    .await
                                    {
                                        Ok(emby_metadata::scraper::ScrapeOutcome::Updated {
                                            tmdb_collection_id,
                                            tmdb_collection_name,
                                        }) => {
                                            metadata_updated.store(true, Ordering::Relaxed);
                                            if let Some(collection_id) =
                                                tmdb_collection_id.filter(|_| {
                                                    defer_movie_collection_sync
                                                        && item_type.eq_ignore_ascii_case("Movie")
                                                })
                                            {
                                                let mut guard =
                                                    touched_tmdb_collections.lock().await;
                                                guard
                                                    .entry(collection_id)
                                                    .and_modify(|existing| {
                                                        if existing.is_none()
                                                            && tmdb_collection_name.is_some()
                                                        {
                                                            *existing =
                                                                tmdb_collection_name.clone();
                                                        }
                                                    })
                                                    .or_insert(tmdb_collection_name);
                                            }
                                        }
                                        // A newly bound version can reuse or join an
                                        // existing complete/locked entity without
                                        // writing new metadata; invalidate read cache
                                        // so the new MediaSource is immediately visible.
                                        Ok(
                                            emby_metadata::scraper::ScrapeOutcome::ReusedExisting,
                                        ) => {
                                            metadata_updated.store(true, Ordering::Relaxed);
                                        }
                                        Ok(
                                            emby_metadata::scraper::ScrapeOutcome::SkippedLocked,
                                        ) if !stored_row.is_locked() => {
                                            metadata_updated.store(true, Ordering::Relaxed);
                                        }
                                        Ok(_) => {}
                                        Err(e) => warn!("Scrape failed for '{name}': {e}"),
                                    }
                                }
                            }

                            if is_new
                                && matches!(item_type.as_str(), "Movie" | "Episode")
                                && state_for_webhook.webhook_tx.is_some()
                                && !state_for_webhook.is_library_import_active(marker_library_id)
                            {
                                // Resolve the version's final canonical entity after scraping:
                                // emit exactly once per entity newly created in this scan, so
                                // concurrent multi-version scrapes emit once and attaching to
                                // an already-existing (even locked) entity never misfires.
                                let final_entity_id = match items::entity_id_for_version(
                                    &pool, item_id,
                                )
                                .await
                                {
                                    Ok(Some(entity_id)) => entity_id,
                                    Ok(None) => return,
                                    Err(error) => {
                                        warn!(%item_id, %error, "Failed to resolve final entity for library.new webhook");
                                        return;
                                    }
                                };
                                if scan_new_entity_ids.contains(&final_entity_id) {
                                    let first_for_entity = notified_new_entities
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner())
                                        .insert(final_entity_id);
                                    if first_for_entity {
                                        state_for_webhook.emit_webhook(
                                            emby_core::webhook::WebhookEvent::LibraryNew {
                                                library_id: marker_library_id,
                                                item_ids: vec![item_id],
                                            },
                                        );
                                    }
                                }
                            }
                        }
                    };

                // Finish the small hierarchy layer first so seasons and episodes
                // observe resolved series provider IDs.
                for chunk in hierarchy_items.chunks(256) {
                    if scan_is_cancelled(&cancel_rx) {
                        break;
                    }
                    let ids: Vec<uuid::Uuid> = chunk.iter().map(|item| item.id).collect();
                    let mut preloaded: std::collections::HashMap<_, _> =
                        items::get_by_ids(&pool, &ids)
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .map(|row| (row.id, row))
                            .collect();
                    for queued in chunk {
                        if scan_is_cancelled(&cancel_rx) {
                            break;
                        }
                        let row = preloaded.remove(&queued.id);
                        process_queued_item(queued.clone(), row).await;
                    }
                }

                // Batch-load rows in chunks of 256 to eliminate per-item
                // `get_by_id` round trips while keeping the live task set bounded.
                const POST_SCAN_LOAD_CHUNK: usize = 256;
                let mut processing_tasks = JoinSet::new();
                let mut pending_batch: Vec<QueuedMetadataItem> =
                    Vec::with_capacity(POST_SCAN_LOAD_CHUNK);
                let mut spool_lines = spool.map(|file| BufReader::new(file).lines());
                let mut media_iter = media_items.into_iter();
                let mut source_exhausted = false;

                while !source_exhausted && !scan_is_cancelled(&cancel_rx) {
                    while pending_batch.len() < POST_SCAN_LOAD_CHUNK {
                        if let Some(lines) = spool_lines.as_mut() {
                            if let Some(line) = lines.next_line().await? {
                                let queued: QueuedMetadataItem = serde_json::from_str(&line)?;
                                pending_batch.push(queued);
                                continue;
                            }
                            spool_lines = None;
                        }
                        if let Some(queued) = media_iter.next() {
                            pending_batch.push(queued);
                        } else {
                            source_exhausted = true;
                            break;
                        }
                    }
                    if pending_batch.is_empty() || scan_is_cancelled(&cancel_rx) {
                        break;
                    }
                    let ids: Vec<uuid::Uuid> = pending_batch.iter().map(|i| i.id).collect();
                    let mut preloaded: std::collections::HashMap<_, _> =
                        items::get_by_ids(&pool, &ids)
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .map(|row| (row.id, row))
                            .collect();
                    for queued in pending_batch.drain(..) {
                        if scan_is_cancelled(&cancel_rx) {
                            break;
                        }
                        while processing_tasks.len() >= post_scan_task_concurrency {
                            if let Some(Err(error)) = processing_tasks.join_next().await {
                                warn!("Background library processing task failed: {error}");
                            }
                        }
                        let row = preloaded.remove(&queued.id);
                        processing_tasks.spawn(process_queued_item(queued, row));
                    }
                }
                while let Some(result) = processing_tasks.join_next().await {
                    if let Err(error) = result {
                        warn!("Background library processing task failed: {error}");
                    }
                }

                if metadata_updated.load(Ordering::Relaxed) {
                    items::refresh_library_item_counts(&pool, lib.id).await?;
                }

                // Batch-sync only the automatic TMDB movie collections touched
                // during this scan instead of rescanning every collection in
                // the library on every incremental scan.
                if defer_movie_collection_sync && !scan_is_cancelled(&cancel_rx) {
                    let collections: Vec<(String, Option<String>)> = {
                        let mut guard = touched_tmdb_collections.lock().await;
                        guard.drain().collect()
                    };
                    if !collections.is_empty() {
                        let min_items = opts
                            .get("MinCollectionItems")
                            .and_then(serde_json::Value::as_u64)
                            .and_then(|v| usize::try_from(v).ok())
                            .unwrap_or(2)
                            .clamp(1, 50);
                        let image_lang = opts
                            .get("PreferredImageLanguage")
                            .and_then(serde_json::Value::as_str)
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                            .unwrap_or(&metadata_lang);
                        for (collection_tmdb_id, fallback_name) in collections {
                            if scan_is_cancelled(&cancel_rx) {
                                break;
                            }
                            if let Err(error) =
                                emby_metadata::scraper::sync_library_tmdb_collection(
                                    &pool,
                                    lib.id,
                                    &collection_tmdb_id,
                                    fallback_name.as_deref(),
                                    min_items,
                                    &cache_dir,
                                    &metadata_lang,
                                    image_lang,
                                    proxy_url.as_deref(),
                                    providers_for_spawn.tmdb.as_deref(),
                                )
                                .await
                            {
                                warn!(
                                    collection_tmdb_id,
                                    "Failed to sync automatic TMDB collection for library '{}': {error}",
                                    lib.name
                                );
                            }
                        }
                    }
                }

                if !scan_is_cancelled(&cancel_rx)
                    && let Some(preview_item_ids) = preview_item_ids
                {
                    if let Err(error) = video_previews::extract_new_video_previews(
                        &state_for_preview_extraction,
                        marker_library_id,
                        &preview_item_ids,
                        cancel_rx.clone(),
                    )
                    .await
                    {
                        warn!("Post-scan video preview extraction failed: {error:#}");
                    }
                }

                // Run only after the queued probe pass has supplied durations and
                // stream URLs for all newly discovered episodes. On incremental
                // scans, limit detection strictly to shows with changed episodes.
                if !scan_is_cancelled(&cancel_rx) && detect_markers_after_scan {
                    let series_scope = is_incremental_scan.then_some(&touched_series_ids);
                    if let Err(error) = intro_detection::detect_intro_markers_scoped(
                        &state_for_marker_detection,
                        Some(marker_library_id),
                        series_scope,
                        cancel_rx.clone(),
                        None,
                    )
                    .await
                    {
                        warn!("Intro marker detection after scan failed: {error:#}");
                    }
                }

                // Invalidate media read & local item-detail caches AFTER post-scan
                // probes, scrapes, previews, and intro markers finish so clients
                // immediately observe the enriched metadata instead of stale stubs.
                state.invalidate_media_read_cache().await;
            }
        } else if !scan_is_cancelled(&cancel_rx)
            && detect_markers_after_scan
            && (!is_incremental_scan || !touched_series_ids.is_empty())
        {
            let series_scope = is_incremental_scan.then_some(&touched_series_ids);
            if let Err(error) = intro_detection::detect_intro_markers_scoped(
                state,
                Some(lib.id),
                series_scope,
                cancel_rx.clone(),
                None,
            )
            .await
            {
                warn!("Intro marker detection after scan failed: {error:#}");
            }
        }
    }

    Ok(())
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
        let is_default = tokens.iter().any(|t| *t == "default");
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

fn existing_external_subtitles_differ(
    existing_streams: &serde_json::Value,
    desired_external: &[serde_json::Value],
) -> bool {
    let existing_paths: std::collections::HashSet<&str> = existing_streams
        .as_array()
        .into_iter()
        .flatten()
        .filter(|stream| {
            stream
                .get("Type")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case("Subtitle"))
                && (stream
                    .get("IsExternal")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
                    || stream
                        .get("Path")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|p| !p.is_empty()))
        })
        .filter_map(|stream| stream.get("Path").and_then(serde_json::Value::as_str))
        .collect();
    let desired_paths: std::collections::HashSet<&str> = desired_external
        .iter()
        .filter_map(|stream| stream.get("Path").and_then(serde_json::Value::as_str))
        .collect();
    existing_paths != desired_paths
}

pub(crate) async fn remove_orphaned_tv_hierarchy(
    state: &AppState,
    library_id: uuid::Uuid,
    candidate_seasons: Option<&[uuid::Uuid]>,
    candidate_series: Option<&[uuid::Uuid]>,
) -> anyhow::Result<Vec<i64>> {
    // Delete empty seasons first so they no longer keep an otherwise empty
    // series alive. Each pass atomically locks and re-verifies `NOT EXISTS`
    // inside PostgreSQL so a concurrent insert cannot be orphaned.
    let mut removed_public_ids = Vec::new();

    let season_cleanup = emby_db::repo::items::delete_orphaned_synthetic_tv_containers(
        &state.db,
        library_id,
        "Season",
        candidate_seasons,
    )
    .await?;
    if !season_cleanup.public_ids.is_empty() {
        removed_public_ids.extend(season_cleanup.public_ids.iter().copied());
        remove_deleted_media_cache(state, &season_cleanup).await;
    }

    let series_cleanup = emby_db::repo::items::delete_orphaned_synthetic_tv_containers(
        &state.db,
        library_id,
        "Series",
        candidate_series,
    )
    .await?;
    if !series_cleanup.public_ids.is_empty() {
        removed_public_ids.extend(series_cleanup.public_ids.iter().copied());
        remove_deleted_media_cache(state, &series_cleanup).await;
    }

    Ok(removed_public_ids)
}
