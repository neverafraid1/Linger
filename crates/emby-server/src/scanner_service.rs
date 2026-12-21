//! Library watcher, scan queue coalescing, reconciliation, and ingestion.

use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use emby_api::state::LibraryScanRequest;
use emby_core::config::AppConfig;
use emby_core::state::{AppState, FsEvent, non_empty_config_value};
use emby_media::probe::MediaProbeEngine;
use emby_metadata::fanart::FanartProvider;
use emby_metadata::tmdb::TmdbProvider;
use emby_metadata::tvdb::TvdbProvider;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, error, info, warn};

use crate::media_parser::*;
use crate::metadata_queue::*;
use crate::mount_guard::*;
use crate::workers::{
    DeletedMediaEvent, MAX_LIBRARY_CHANGED_ITEM_IDS, PendingLibraryRemovals,
    flush_deleted_media_events, start_deleted_media_refresher,
};
use crate::{intro_detection, video_previews};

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
    config: &AppConfig,
    shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    let debounce_secs = config.fs_watcher_debounce_secs;
    let fs_event_buffer = config.fs_watcher_channel_buffer;
    let (debounced_tx, mut debounced_rx) = mpsc::channel::<FsEvent>(fs_event_buffer.max(1));
    let (deleted_media_tx, deleted_media_rx) =
        mpsc::channel::<DeletedMediaEvent>(fs_event_buffer.max(1));
    let deleted_media_handle =
        start_deleted_media_refresher(deleted_media_rx, app_state.clone(), shutdown_rx);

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
    let intro_event_running = Arc::new(AtomicBool::new(false));
    tokio::spawn(async move {
        while let Some(event) = debounced_rx.recv().await {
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
                let running = Arc::clone(&intro_event_running);
                tokio::spawn(async move {
                    if let Err(error) =
                        intro_detection::detect_intro_markers(&state, event.library_id).await
                    {
                        warn!("Intro marker detection failed: {error:#}");
                    }
                    running.store(false, Ordering::Release);
                });
                continue;
            }

            if let emby_core::state::FsEventKind::RunScheduledTask { key } = event.kind {
                if key == emby_db::repo::tasks::INTRO_MARKERS_TASK_KEY {
                    let state = state_for_events.clone();
                    tokio::spawn(async move {
                        let is_cancelling =
                            match emby_db::repo::tasks::is_cancelling(&state.db, &key).await {
                                Ok(cancelling) => cancelling,
                                Err(error) => {
                                    warn!(
                                        task_key = %key,
                                        %error,
                                        "Failed to check scheduled task cancellation state"
                                    );
                                    false
                                }
                            };
                        if is_cancelling {
                            if let Err(error) =
                                emby_db::repo::tasks::finish_by_key(&state.db, &key, None).await
                            {
                                warn!(
                                    "Cannot record cancelled intro marker task completion: {error}"
                                );
                            }
                            state.notify_scheduled_tasks();
                            return;
                        }
                        let outcome = intro_detection::detect_intro_markers_for_task(
                            &state,
                            None,
                            Some(&key),
                        )
                        .await
                        .map_err(|error| error.to_string());
                        if let Err(error) = &outcome {
                            warn!("Scheduled intro marker detection failed: {error}");
                        }
                        if let Err(error) = emby_db::repo::tasks::finish_by_key(
                            &state.db,
                            &key,
                            outcome.as_ref().err().map(String::as_str),
                        )
                        .await
                        {
                            warn!("Cannot record scheduled task completion: {error}");
                        }
                        state.notify_scheduled_tasks();
                    });
                } else if key == emby_db::repo::tasks::REFRESH_LIBRARY_TASK_KEY {
                    queue_scan_request(&pending_for_events, None, Some(key)).await;
                    notify_for_events.notify_one();
                } else if key == emby_db::repo::tasks::REFRESH_CHAPTER_IMAGES_TASK_KEY {
                    let state = state_for_events.clone();
                    tokio::spawn(async move {
                        let outcome =
                            video_previews::extract_video_preview_thumbnails(&state, &key)
                                .await
                                .map_err(|error| error.to_string());
                        if let Err(error) = &outcome {
                            warn!("Scheduled video preview extraction failed: {error}");
                        }
                        if let Err(error) = emby_db::repo::tasks::finish_by_key(
                            &state.db,
                            &key,
                            outcome.as_ref().err().map(String::as_str),
                        )
                        .await
                        {
                            warn!("Cannot record scheduled video preview completion: {error}");
                        }
                        state.notify_scheduled_tasks();
                    });
                } else {
                    if let Err(error) = emby_db::repo::tasks::finish_by_key(
                        &state_for_events.db,
                        &key,
                        Some("Scheduled task is not implemented by Linger."),
                    )
                    .await
                    {
                        warn!("Cannot record unsupported scheduled task failure: {error}");
                    }
                    state_for_events.notify_scheduled_tasks();
                }
                continue;
            }

            // 文件删除事件：直接从数据库移除，不需要全量扫描
            if matches!(&event.kind, emby_core::state::FsEventKind::Deleted) {
                // Process indexed deletes on this bounded receiver instead of
                // spawning one task per file. A bulk directory removal can
                // otherwise create hundreds of thousands of parked tasks.
                match remove_deleted_media_item(&state_for_events, event.library_id, &event.path)
                    .await
                {
                    DeletedMediaRemovalOutcome::Removed(removed) => {
                        if let Err(error) = deleted_media_tx.send(removed).await {
                            warn!("Deleted-media refresh worker stopped unexpectedly");
                            let removed = error.0;
                            let mut fallback = std::collections::HashMap::new();
                            fallback.insert(
                                removed.library_id,
                                PendingLibraryRemovals {
                                    item_ids: vec![removed.public_id],
                                    change_count: 1,
                                },
                            );
                            flush_deleted_media_events(&state_for_events, &mut fallback).await;
                        }
                    }
                    DeletedMediaRemovalOutcome::NotIndexed => {
                        queue_scan_request(&pending_for_events, event.library_id, None).await;
                        notify_for_events.notify_one();
                    }
                    DeletedMediaRemovalOutcome::BlockedByMountProtection => {}
                }
                continue;
            }

            match &event.kind {
                // Native watcher and third-party "media updated" events should
                // only rescan the changed directory. Manual and scheduled
                // refreshes remain complete-library operations.
                emby_core::state::FsEventKind::Created
                | emby_core::state::FsEventKind::Modified => {
                    if let Some(library_id) = event.library_id {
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
                let outcome = if !include_active_imports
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
                    )
                    .await
                };
                if let Err(error) = &outcome {
                    warn!("Library scan failed: {error}");
                }
                let had_scheduled_tasks = !request.task_keys.is_empty();
                for task_key in request.task_keys {
                    if let Err(error) = emby_db::repo::tasks::finish_by_key(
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
                        warn!("Cannot record scheduled scan completion: {error}");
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
        poll_interval_secs: config.fs_watcher_poll_interval_secs,
        channel_buffer: config.fs_watcher_channel_buffer,
    };
    let watcher_state = app_state.clone();
    let watcher_tx = app_state.fs_event_tx.clone();
    tokio::spawn(async move {
        let mut manager = emby_scanner::watcher::FsWatcherManager::new(watcher_config, watcher_tx);
        let mut registered = std::collections::HashMap::<uuid::Uuid, Vec<PathBuf>>::new();
        let mut scheduled_refreshes = std::collections::HashMap::new();
        let mut initial_reconciliation = true;
        loop {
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
            reconcile_scheduled_refreshes(&watcher_state, &mut scheduled_refreshes).await;

            if watchers_ok {
                initial_reconciliation = false;
                notified.await;
            } else {
                // Retry after a short backoff only when the DB read failed.
                tokio::select! {
                    _ = notified => {}
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
            }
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
        manager.watch_library(library_id, &paths);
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
                request.incremental_paths.insert(path);
                if request.incremental_paths.len() > MAX_INCREMENTAL_SCAN_PATHS {
                    request.incremental_paths.clear();
                    request.full_scan = true;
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

pub(crate) enum DeletedMediaRemovalOutcome {
    Removed(DeletedMediaEvent),
    NotIndexed,
    BlockedByMountProtection,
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
            return DeletedMediaRemovalOutcome::NotIndexed;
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
            if !library_option_bool(&library.options, "LingerAllowMassDelete", false) {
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
                        if existing_count >= state.config.scan_delete_protect_min_items {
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

    let cleanup = match emby_db::repo::items::delete(&state.db, row.id).await {
        Ok(cleanup) => cleanup,
        Err(error) => {
            warn!("Failed to remove deleted item {path_str}: {error}");
            return DeletedMediaRemovalOutcome::NotIndexed;
        }
    };

    debug!("Auto-removed deleted file: {path_str}");
    remove_deleted_media_cache(&state.db, &state.config.cache_dir, &cleanup).await;
    DeletedMediaRemovalOutcome::Removed(DeletedMediaEvent {
        library_id: row.library_id,
        public_id: row.public_id,
    })
}

pub(crate) struct ScheduledLibraryRefresh {
    pub(crate) interval_days: u64,
    pub(crate) task: tokio::task::JoinHandle<()>,
}

pub(crate) async fn reconcile_scheduled_refreshes(
    state: &AppState,
    scheduled: &mut std::collections::HashMap<uuid::Uuid, ScheduledLibraryRefresh>,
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
        let task = tokio::spawn(async move {
            let interval = Duration::from_secs(interval_secs);
            loop {
                tokio::time::sleep(interval).await;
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

pub(crate) fn library_post_scan_task_concurrency(options: &serde_json::Value) -> usize {
    options
        .get("LingerPostScanTaskConcurrency")
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(2)
        .clamp(1, 16)
}

/// Reduce filesystem changes to the smallest set of containing directories to
/// scan. Scanning a parent directory keeps companion NFO, poster, subtitle,
/// and STRM files in the same ingestion pass while avoiding an unrelated
/// full-library traversal.
pub(crate) fn incremental_scan_paths(
    library_paths: &[PathBuf],
    changed_paths: &std::collections::HashSet<PathBuf>,
) -> Vec<PathBuf> {
    let mut candidates = std::collections::HashSet::new();

    for changed_path in changed_paths {
        let changed_directory = changed_path.parent().unwrap_or(changed_path);
        let Some((_, candidate)) = library_paths
            .iter()
            .filter_map(|root| {
                rebase_watcher_directory(root, changed_directory).map(|candidate| (root, candidate))
            })
            .max_by_key(|(root, _)| root.components().count())
        else {
            continue;
        };
        candidates.insert(candidate);
    }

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

/// Return the watcher directory using the configured library-root spelling.
/// FSEvents aliases `/var` as `/private/var`; this must also work after a
/// delete, when canonicalizing the changed directory is no longer possible.
pub(crate) fn rebase_watcher_directory(root: &Path, changed_directory: &Path) -> Option<PathBuf> {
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

    let normalized_root = std::fs::canonicalize(root).ok()?;
    let normalized_changed_directory = std::fs::canonicalize(changed_directory).ok()?;
    normalized_changed_directory
        .strip_prefix(normalized_root)
        .ok()
        .map(|relative| root.join(relative))
}

/// 扫描媒体库，把发现的文件写入数据库，并触发后续自动处理。
pub(crate) async fn run_library_scan(
    state: &emby_core::state::AppState,
    library_id: Option<uuid::Uuid>,
    incremental_paths: Option<&std::collections::HashSet<PathBuf>>,
    skip_enrichment: bool,
    include_active_imports: bool,
) -> anyhow::Result<()> {
    use emby_db::repo::items::MediaItemInsert;
    use emby_db::repo::{items, libraries};
    use emby_scanner::scanner::{ScanOptions, scan_directories_stream_with_options};
    use serde_json::json;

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
    let rt = state.runtime_config.read().await;
    let tmdb_key = rt
        .tmdb_api_key
        .clone()
        .and_then(|v| non_empty_config_value(Some(v)))
        .or_else(|| non_empty_config_value(state.config.tmdb_api_key.clone()));
    let tvdb_key = rt
        .tvdb_api_key
        .clone()
        .and_then(|v| non_empty_config_value(Some(v)))
        .or_else(|| non_empty_config_value(state.config.tvdb_api_key.clone()));
    let fanart_key = rt
        .fanart_api_key
        .clone()
        .and_then(|v| non_empty_config_value(Some(v)))
        .or_else(|| non_empty_config_value(state.config.fanart_api_key.clone()));
    let proxy_url = rt.http_proxy.clone();
    // 服务器全局元数据语言（fallback）
    let global_metadata_lang = rt
        .preferred_metadata_language
        .clone()
        .unwrap_or_else(|| "zh-CN".into());
    drop(rt);

    let tmdb_provider: Option<Arc<TmdbProvider>> = tmdb_key.as_ref().map(|key| {
        Arc::new(
            TmdbProvider::with_proxy(key.clone(), 5, proxy_url.as_deref())
                .with_shared_rate_limiter(state.tmdb_semaphore.clone())
                .with_language(&global_metadata_lang),
        )
    });
    let tvdb_provider: Option<Arc<TvdbProvider>> = tvdb_key.as_ref().map(|key| {
        Arc::new(
            TvdbProvider::with_proxy(key.clone(), 3, proxy_url.as_deref())
                .with_shared_rate_limiter(state.tvdb_semaphore.clone())
                .with_shared_token(state.tvdb_token.clone()),
        )
    });
    let fanart_provider: Option<Arc<FanartProvider>> = fanart_key.as_ref().map(|key| {
        Arc::new(
            FanartProvider::with_proxy(key.clone(), 3, proxy_url.as_deref())
                .with_shared_rate_limiter(state.fanart_semaphore.clone()),
        )
    });

    // 构建媒体探测引擎
    // Scans share the same probe budget as playback and manual refreshes.
    // A separate engine here would allow a library scan to overcommit FFmpeg
    // while clients are filling missing media information on demand.
    let probe_engine = Arc::new(MediaProbeEngine::with_semaphore(
        state.probe_semaphore.clone(),
    ));

    for lib in targets {
        let is_incremental_scan = incremental_paths.is_some();
        let library_paths = configured_library_root_paths(&lib.paths);

        if library_paths.is_empty() {
            warn!("Library {} has no paths configured", lib.name);
            continue;
        }

        // Older Linger libraries can predate persisted LibraryOptions. Treat
        // them as the same defaults Emby returns for a newly created library.
        let effective_options =
            emby_api::routes::system::effective_library_options(&lib.options, &lib.r#type);
        let opts = &effective_options;
        let mount_sentinel_file = library_mount_sentinel_file(opts);
        let allow_mass_delete = library_option_bool(opts, "LingerAllowMassDelete", false);

        let scan_paths = incremental_paths
            .map(|paths| incremental_scan_paths(&library_paths, paths))
            .filter(|paths| !paths.is_empty())
            .unwrap_or_else(|| library_paths.clone());
        let is_incremental_scan = is_incremental_scan && scan_paths != library_paths;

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
                "Incrementally scanning library: {} ({}) across {} changed directories",
                lib.name,
                lib.id,
                scan_paths.len()
            );
        } else {
            info!("Scanning library: {} ({})", lib.name, lib.id);
        }

        let extract_media_info = should_extract_media_info_during_scan(
            skip_enrichment,
            state.config.scan_extract_media_info,
            opts,
        );
        let refresh_metadata = !skip_enrichment
            && library_option_bool(opts, "LingerRefreshMetadataDuringLibraryScan", true);
        let detect_markers_after_scan = !skip_enrichment
            && library_option_bool(opts, "EnableMarkerDetection", false)
            && library_option_bool(opts, "EnableMarkerDetectionDuringLibraryScan", false);
        let extract_previews_after_scan = !skip_enrichment
            && library_option_bool(opts, "EnableChapterImageExtraction", false)
            && library_option_bool(opts, "ExtractChapterImagesDuringLibraryScan", false);

        // 元数据语言：媒体库 > 服务器全局 > zh-CN
        let metadata_lang = opts
            .get("PreferredMetadataLanguage")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&global_metadata_lang)
            .to_string();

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
        let scan_paths_for_task = scan_paths.clone();
        let scan_options_for_task = scan_opts.clone();
        let scan_semaphore = state.io_semaphore.clone();
        let scan_task = tokio::spawn(async move {
            scan_directories_stream_with_options(
                &scan_paths_for_task,
                scan_semaphore,
                &scan_options_for_task,
                &scan_tx,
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
        let mut removed_public_ids = Vec::new();
        let mut removed_count = 0usize;
        let mut new_items = MetadataWorkQueue::new(extract_previews_after_scan)?;
        // A full TV-library scan commonly sees hundreds of episodes for the
        // same show. Hierarchy rows are stable throughout this scan, so reuse
        // them instead of repeatedly querying/rewriting the same Series and
        // Season records. Metadata itself is still refreshed after the scan.
        let mut scanned_series: std::collections::HashMap<
            (String, Option<i32>),
            (HierarchyItem, SeriesImageContext),
        > = std::collections::HashMap::new();
        let mut scanned_seasons: std::collections::HashMap<
            (uuid::Uuid, Option<i32>),
            HierarchyItem,
        > = std::collections::HashMap::new();

        let mut discovered_batch = Vec::with_capacity(256);
        while scan_rx.recv_many(&mut discovered_batch, 256).await > 0 {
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
                    let strm_target_changed = if is_strm {
                        if let Some(strm_target) = resolved_strm_target.as_deref() {
                            let current_target = existing
                                .extra_data
                                .get("StrmTarget")
                                .and_then(|value| value.as_str());
                            let target_changed = current_target != Some(strm_target);
                            let mut extra_data = if existing.extra_data.is_object() {
                                existing.extra_data.clone()
                            } else {
                                json!({})
                            };
                            if let Some(obj) = extra_data.as_object_mut() {
                                obj.insert("StrmTarget".into(), json!(strm_target));
                            }
                            let media_sources =
                                replace_media_source_paths(&existing.media_sources, &strm_target);
                            let media_sources_changed = media_sources != existing.media_sources;
                            if target_changed || media_sources_changed {
                                items::update_strm_target(
                                    &state.db,
                                    existing.id,
                                    &extra_data,
                                    &media_sources,
                                )
                                .await?;
                                info!(
                                    "Updated STRM target/media source for '{}': {}",
                                    existing.name,
                                    media_target_for_log(strm_target)
                                );
                            }
                            target_changed
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if lib.r#type == "tvshows" && existing.r#type != "Episode" {
                        warn!(
                            "Rebuilding TV library item with wrong type: {} was {}",
                            existing.name, existing.r#type
                        );
                        let cleanup = items::delete(&state.db, existing.id).await?;
                        remove_deleted_media_cache(&state.db, &state.config.cache_dir, &cleanup)
                            .await;
                    } else if lib.r#type == "tvshows" {
                        let episode = parse_episode_name_for_path(
                            &file_stem,
                            &discovered.media_path,
                            &library_paths,
                        );
                        let series_key = series_scan_key(&episode);
                        let (series, series_image_context) = if let Some((series, context)) =
                            scanned_series.get(&series_key)
                        {
                            (series.clone(), context.clone())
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
                            )
                            .await?;
                            let series_id = resolved.id;
                            let row = items::get_by_id(&state.db, series_id)
                                .await?
                                .ok_or_else(|| anyhow::anyhow!("Series {series_id} disappeared"))?;
                            let has_identity = row.provider_ids != serde_json::json!({});
                            let series = HierarchyItem {
                                id: series_id,
                                needs_scrape: resolved.needs_scrape
                                    || item_needs_image_scrape(
                                        &row.r#type,
                                        &row.image_tags,
                                        opts,
                                        &[],
                                    ),
                                force_title_search: resolved.force_title_search,
                                display_name: Some(if has_identity {
                                    row.name.clone()
                                } else {
                                    episode.series_name.clone()
                                }),
                            };
                            let context = series_image_context_from_row(&row);
                            scanned_series.insert(series_key, (series.clone(), context.clone()));
                            (series, context)
                        };
                        let series_display_name = series
                            .display_name
                            .clone()
                            .unwrap_or_else(|| episode.series_name.clone());
                        let season_key = (series.id, episode.season_number);
                        let season = if let Some(season) = scanned_seasons.get(&season_key) {
                            season.clone()
                        } else {
                            let season = ensure_season_item(
                                &state.db,
                                lib.id,
                                series.id,
                                &series_display_name,
                                episode.season_number,
                            )
                            .await?;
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
                            )
                            .await?;
                        }
                        if refresh_metadata && season.needs_scrape {
                            queue_metadata_item(
                                &mut new_items,
                                season.id,
                                season_display_name.clone(),
                                None,
                                "Season",
                            )
                            .await?;
                        }

                        let parsed_episode_name = episode
                            .episode_title
                            .clone()
                            .unwrap_or_else(|| file_stem.to_string());
                        let mut extra_data = if existing.extra_data.is_object() {
                            existing.extra_data.clone()
                        } else {
                            json!({})
                        };
                        if let Some(obj) = extra_data.as_object_mut() {
                            obj.insert("SeriesName".into(), json!(series_display_name));
                            obj.insert("SeasonName".into(), json!(season_display_name));
                        }
                        apply_series_image_context(
                            &mut extra_data,
                            series.id,
                            &series_image_context,
                        );
                        items::update_tv_episode_structure(
                            &state.db,
                            existing.id,
                            season.id,
                            series.id,
                            season.id,
                            episode.episode_number,
                            episode.season_number,
                            &extra_data,
                        )
                        .await?;

                        // 未刮削、未探测或配置要求的封面仍缺失时重新入队。
                        // ProviderIds 只能说明识别成功，不能说明图片下载也已完成。
                        let not_scraped = existing.provider_ids == serde_json::json!({});
                        let not_probed = media_info_requires_background_probe(
                            &existing.media_streams,
                            &existing.extra_data,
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
                            tvdb_provider.is_some(),
                        );
                        let needs_probe = not_probed || strm_target_changed;
                        let needs_metadata =
                            not_scraped || missing_images || missing_tvdb_crosswalk;
                        if (extract_media_info && needs_probe)
                            || (refresh_metadata && needs_metadata)
                        {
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
                            )
                            .await?;
                        }
                        continue;
                    } else {
                        // ProviderIds 非空不代表图片下载完成；缺少配置要求的封面也要重试。
                        let not_scraped = existing.provider_ids == serde_json::json!({});
                        let not_probed = media_info_requires_background_probe(
                            &existing.media_streams,
                            &existing.extra_data,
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
                            tvdb_provider.is_some(),
                        );
                        let needs_probe = not_probed || strm_target_changed;
                        let needs_metadata =
                            not_scraped || missing_images || missing_tvdb_crosswalk;
                        if (extract_media_info && needs_probe)
                            || (refresh_metadata && needs_metadata)
                        {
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
                let mut series_image_context_for_dto = None;
                let (name, year, item_type) = if lib.r#type == "tvshows" {
                    let episode = parse_episode_name_for_path(
                        &file_stem,
                        &discovered.media_path,
                        &library_paths,
                    );
                    let series_key = series_scan_key(&episode);
                    let (series, image_context) =
                        if let Some((series, context)) = scanned_series.get(&series_key) {
                            (series.clone(), context.clone())
                        } else {
                            let series = ensure_series_item(
                                &state.db,
                                lib.id,
                                &episode.series_name,
                                &episode.series_search_name,
                                episode.year,
                            )
                            .await?;
                            let context = series_image_context(&state.db, series.id).await?;
                            scanned_series.insert(series_key, (series.clone(), context.clone()));
                            (series, context)
                        };
                    let season_key = (series.id, episode.season_number);
                    let season = if let Some(season) = scanned_seasons.get(&season_key) {
                        season.clone()
                    } else {
                        let season = ensure_season_item(
                            &state.db,
                            lib.id,
                            series.id,
                            &episode.series_name,
                            episode.season_number,
                        )
                        .await?;
                        scanned_seasons.insert(season_key, season.clone());
                        season
                    };
                    series_image_context_for_dto = Some(image_context);
                    if series.needs_scrape {
                        queue_series_metadata_item(
                            &mut new_items,
                            series.id,
                            episode.series_search_name.clone(),
                            episode.year,
                            series.force_title_search,
                        )
                        .await?;
                    }
                    if season.needs_scrape {
                        queue_metadata_item(
                            &mut new_items,
                            season.id,
                            season
                                .display_name
                                .clone()
                                .unwrap_or_else(|| season_display_name(episode.season_number)),
                            None,
                            "Season",
                        )
                        .await?;
                    }
                    parent_id = Some(season.id);
                    series_id = Some(series.id);
                    season_id = Some(season.id);
                    index_number = episode.episode_number;
                    parent_index_number = episode.season_number;
                    series_name_for_dto = Some(episode.series_name.clone());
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
                let mut extra_data = if is_strm {
                    json!({ "StrmTarget": actual_path })
                } else {
                    json!({})
                };
                if let Some(obj) = extra_data.as_object_mut() {
                    if let Some(series_name) = series_name_for_dto {
                        obj.insert("SeriesName".into(), json!(series_name));
                    }
                    if let Some(season_name) = season_name_for_dto {
                        obj.insert("SeasonName".into(), json!(season_name));
                    }
                }
                if let (Some(series_id), Some(context)) =
                    (series_id, series_image_context_for_dto.as_ref())
                {
                    apply_series_image_context(&mut extra_data, series_id, context);
                }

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
                    media_streams: json!([]),
                    provider_ids: json!({}),
                    image_tags: json!({}),
                    backdrop_image_tags: json!([]),
                    people: json!([]),
                    genres: json!([]),
                    studios: json!([]),
                    tags: json!([]),
                    // strm 的真实路径/URL 存到 extra_data，播放时读取
                    source_group: movie_folder.map(|context| context.source_group),
                    extra_data,
                    chapters: json!([]),
                    external_urls: json!([]),
                    remote_trailers: json!([]),
                    locked_fields: json!([]),
                    ..Default::default()
                };

                let id = items::insert(&state.db, &row).await?;
                inserted += 1;
                if inserted_ids.len() < MAX_LIBRARY_CHANGED_ITEM_IDS {
                    inserted_ids.push(id);
                }
                debug!("Added: {} ({})", name, id);
                queue_metadata_item_with_local(
                    &mut new_items,
                    id,
                    name,
                    year,
                    item_type,
                    Some(discovered.media_path.clone()),
                    Some(media_read_path.clone()),
                    discovered.nfo_path.clone(),
                    discovered.image_paths.clone(),
                )
                .await?;
            }
        }

        let result = scan_task
            .await
            .map_err(|error| anyhow::anyhow!("Scanner task failed: {error}"))??;
        let has_metadata_work = !new_items.is_empty();
        let metadata_work = new_items.finish().await?;
        info!(
            "Library {}: found {} media files, {} errors",
            lib.name,
            discovered_count,
            result.errors.len()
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
        if is_incremental_scan {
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
                state.config.scan_delete_protect_min_items,
                state.config.scan_delete_protect_max_ratio_percent,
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
                let mut pending_deletes: Vec<(uuid::Uuid, i64)> = Vec::new();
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
                            state.config.scan_delete_protect_min_items,
                            state.config.scan_delete_protect_max_ratio_percent,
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
                        pending_deletes.push((item_id, public_id));
                    }
                    if (page_len as i64) < RECONCILE_PATH_PAGE_SIZE {
                        break;
                    }
                }

                if !reconciliation_blocked && !pending_deletes.is_empty() {
                    removed_count = pending_deletes.len();
                    for (_, public_id) in pending_deletes.iter().take(MAX_LIBRARY_CHANGED_ITEM_IDS)
                    {
                        removed_public_ids.push(*public_id);
                    }
                    for chunk in pending_deletes.chunks(SCAN_RECONCILE_DELETE_BATCH_SIZE) {
                        let ids: Vec<uuid::Uuid> = chunk.iter().map(|(id, _)| *id).collect();
                        let cleanup = items::delete_many(&state.db, &ids).await?;
                        remove_deleted_media_cache(&state.db, &state.config.cache_dir, &cleanup)
                            .await;
                    }
                    info!(
                        "Library {}: removed {} deleted items",
                        lib.name, removed_count
                    );
                }
            }
        }

        if lib.r#type == "tvshows" && !reconciliation_blocked {
            let orphaned_public_ids =
                remove_orphaned_tv_hierarchy(&state.db, &state.config.cache_dir, lib.id).await?;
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
        if inserted > 0 || removed_count > 0 {
            let added_public_ids = if inserted <= MAX_LIBRARY_CHANGED_ITEM_IDS {
                emby_db::repo::public_ids::media_version_public_ids(&state.db, &inserted_ids)
                    .await?
            } else {
                Vec::new()
            };
            let added_ids = library_changed_item_ids(&added_public_ids, inserted);
            let removed_ids = library_changed_item_ids(&removed_public_ids, removed_count);
            let msg = emby_core::state::WsMessage {
                message_type: "LibraryChanged".into(),
                data: serde_json::json!({
                    "ItemsAdded": added_ids,
                    "ItemsRemoved": removed_ids,
                    "ItemsUpdated": [],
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
                omitted_item_ids = inserted > added_ids.len() || removed_count > removed_ids.len(),
                "Broadcast LibraryChanged"
            );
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
            let tmdb = tmdb_provider.clone();
            let tvdb = tvdb_provider.clone();
            let fanart = fanart_provider.clone();
            let probe = probe_engine.clone();
            let proxy_for_spawn = proxy_url.clone();
            let lang_for_spawn = metadata_lang.clone();
            let ffmpeg_path = state.ffmpeg_path().await;
            let ffprobe_path = state.ffprobe_path().await;
            let ffmpeg_environment = state.ffmpeg_environment().await;
            let lib_options_for_spawn = opts.clone();
            let state_for_marker_detection = state.clone();
            let post_scan_task_concurrency = library_post_scan_task_concurrency(opts);
            let marker_library_id = lib.id;
            // Preview extraction is disabled by default. Do not duplicate a
            // full library's IDs solely for an optional post-scan feature.
            let preview_item_ids = captured_ids;
            let state_for_preview_extraction = state.clone();

            // Keep post-scan work inside the serialized scan lifecycle. A scan
            // is not complete while its probes and metadata writes are still
            // running, otherwise the next watcher refresh can scrape the same
            // rows concurrently and scheduled-task progress becomes false.
            {
                let process_queued_item = |queued: QueuedMetadataItem| {
                    let pool = pool.clone();
                    let cache_dir = cache_dir.clone();
                    let tmdb = tmdb.clone();
                    let tvdb = tvdb.clone();
                    let fanart = fanart.clone();
                    let probe = probe.clone();
                    let background_budget = Arc::clone(&state.background_budget);
                    let proxy_for_spawn = proxy_for_spawn.clone();
                    let lang_for_spawn = lang_for_spawn.clone();
                    let ffmpeg_path = ffmpeg_path.clone();
                    let ffprobe_path = ffprobe_path.clone();
                    let ffmpeg_environment = ffmpeg_environment.clone();
                    let lib_options_for_spawn = lib_options_for_spawn.clone();
                    async move {
                        let item_id = queued.id;
                        let force_title_search = queued.force_title_search;
                        let name = queued.name;
                        let year = queued.year;
                        let item_type = queued.item_type;
                        let stored_row = match items::get_by_id(&pool, item_id).await {
                            Ok(Some(row)) => row,
                            Ok(None) => {
                                warn!("Skipping background processing for missing item {item_id}");
                                return;
                            }
                            Err(error) => {
                                warn!(
                                    "Cannot load item {item_id} for background processing: {error}"
                                );
                                return;
                            }
                        };
                        // 媒体探测
                        // strm 文件：用 extra_data.StrmTarget 里的真实路径/URL
                        let probe_path = stored_row
                            .extra_data
                            .get("StrmTarget")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                            .or_else(|| stored_row.path.clone());

                        if let Some(ref path) = probe_path {
                            let sidecar_probe = match stored_row.path.as_deref() {
                                Some(strm_path) => {
                                    emby_media::probe::probe_strm_mediainfo_sidecar(
                                        Path::new(strm_path),
                                        path,
                                    )
                                    .await
                                }
                                None => None,
                            };
                            let probe_outcome = if let Some(sidecar) = sidecar_probe {
                                Some(Ok(sidecar))
                            } else if extract_media_info {
                                // 根据路径类型选择 MediaSource
                                let source =
                                    emby_media::strm::MediaSource::from_resolved_strm_target(
                                        path.clone(),
                                    );
                                // A full scan must not open every remote STRM
                                // target: that both scales poorly and can
                                // trigger upstream storage throttling. The
                                // PlaybackInfo path probes a single missing
                                // source on demand (with its own per-item and
                                // global limits), so defer remote inspection
                                // until a client actually needs it.
                                if source.is_remote() {
                                    debug!(item_id = %item_id, "Deferring remote STRM media probe until playback request");
                                    None
                                } else {
                                    let budget_permit = background_budget.acquire().await.ok();
                                    let outcome = probe.probe(&source).await;
                                    drop(budget_permit);
                                    Some(outcome)
                                }
                            } else {
                                None
                            };

                            if let Some(probe_outcome) = probe_outcome {
                                match probe_outcome {
                                    Ok(probe_result) => {
                                        let si = &probe_result.source_info;
                                        let video_codec = si
                                            .media_streams
                                            .iter()
                                            .find(|s| {
                                                s.stream_type
                                                    == Some(emby_dto::enums::MediaStreamType::Video)
                                            })
                                            .and_then(|s| s.codec.as_deref())
                                            .map(String::from);
                                        let audio_codec = si
                                            .media_streams
                                            .iter()
                                            .find(|s| {
                                                s.stream_type
                                                    == Some(emby_dto::enums::MediaStreamType::Audio)
                                            })
                                            .and_then(|s| s.codec.as_deref())
                                            .map(String::from);
                                        let video_stream = si.media_streams.iter().find(|s| {
                                            s.stream_type
                                                == Some(emby_dto::enums::MediaStreamType::Video)
                                        });
                                        let width = video_stream.and_then(|s| s.width);
                                        let height = video_stream.and_then(|s| s.height);
                                        let fps = video_stream.and_then(|s| s.average_frame_rate);
                                        let media_streams_json =
                                            serde_json::to_value(&si.media_streams)
                                                .unwrap_or(json!([]));
                                        let media_sources_arr =
                                            json!([serde_json::to_value(si).unwrap_or(json!({}))]);

                                        if let Err(e) = items::update_media_info(
                                            &pool,
                                            item_id,
                                            &media_sources_arr,
                                            &media_streams_json,
                                            video_codec.as_deref(),
                                            audio_codec.as_deref(),
                                            width,
                                            height,
                                            fps,
                                            si.container.as_deref(),
                                            si.size,
                                            probe_result.run_time_ticks,
                                        )
                                        .await
                                        {
                                            warn!("Failed to update media info for {item_id}: {e}");
                                        } else {
                                            info!("Probed media info for '{name}'");
                                        }
                                    }
                                    Err(e) => warn!("Probe failed for '{name}': {e}"),
                                }
                            }
                        }

                        // 刮削元数据（使用媒体库指定的语言和选项）
                        if refresh_metadata {
                            {
                                use emby_metadata::provider::MetadataProvider as _;
                                let mut sources = Vec::new();
                                if let Some(provider) = tmdb.as_deref() {
                                    sources.push(emby_metadata::scraper::ScrapeSource {
                                        name: provider.name(),
                                        priority: provider.priority(),
                                        provider,
                                    });
                                }
                                if let Some(provider) = tvdb.as_deref() {
                                    sources.push(emby_metadata::scraper::ScrapeSource {
                                        name: provider.name(),
                                        priority: provider.priority(),
                                        provider,
                                    });
                                }
                                if let Some(provider) = fanart.as_deref() {
                                    sources.push(emby_metadata::scraper::ScrapeSource {
                                        name: provider.name(),
                                        priority: provider.priority(),
                                        provider,
                                    });
                                }

                                let has_local_metadata =
                                    queued.nfo_path.is_some() || !queued.image_paths.is_empty();
                                if sources.is_empty() && !has_local_metadata {
                                    debug!(
                                        "No metadata providers or local metadata configured, skipping scrape for '{name}'"
                                    );
                                    return;
                                }

                                // 本地条目路径用于 NFO 读写；媒体读取路径用于章节图等
                                // ffmpeg/ffprobe 操作，STRM 时必须使用解析后的真实目标。
                                let mpath = if queued.media_path.is_some() {
                                    queued.media_path.clone()
                                } else {
                                    stored_row.path.as_deref().map(std::path::PathBuf::from)
                                };
                                let media_read_path = if queued.media_read_path.is_some() {
                                    queued.media_read_path.clone()
                                } else {
                                    stored_row
                                        .extra_data
                                        .get("StrmTarget")
                                        .and_then(|value| value.as_str())
                                        .filter(|value| !value.is_empty())
                                        .map(PathBuf::from)
                                        .or_else(|| stored_row.path.as_deref().map(PathBuf::from))
                                        .or_else(|| mpath.clone())
                                };

                                let mut scrape_opts =
                                    scrape_options_for_item(&lib_options_for_spawn, &item_type);
                                scrape_opts.force_title_search = force_title_search;
                                let ffmpeg = if scrape_opts.extract_chapter_images {
                                    Some(ffmpeg_path.as_path())
                                } else {
                                    None
                                };
                                let ffprobe = if scrape_opts.extract_chapter_images {
                                    Some(ffprobe_path.as_path())
                                } else {
                                    None
                                };

                                if let Err(e) = emby_metadata::scraper::scrape_item_full(
                                    &pool,
                                    item_id,
                                    &name,
                                    year,
                                    &item_type,
                                    &sources,
                                    mpath.as_deref(),
                                    queued.nfo_path.as_deref(),
                                    &queued.image_paths,
                                    media_read_path.as_deref(),
                                    ffmpeg,
                                    ffprobe,
                                    &ffmpeg_environment,
                                    &cache_dir,
                                    Some(&lang_for_spawn),
                                    proxy_for_spawn.as_deref(),
                                    &scrape_opts,
                                )
                                .await
                                {
                                    warn!("Scrape failed for '{name}': {e}");
                                }
                            }
                        }
                    }
                };

                // Provider IDs for seasons and episodes are derived from their
                // series. A concurrent first scan can otherwise let an episode
                // observe an unscreened parent, skip the provider lookup, and
                // remain a filename until a later refresh. Finish the small
                // hierarchy layer first, then retain configured concurrency for
                // media-bearing items.
                for queued in hierarchy_items {
                    process_queued_item(queued).await;
                }

                // Do not spawn one parked task for every item in a large scan.
                // A 500k-item library may legitimately enqueue hundreds of
                // thousands of probes/scrapes; keeping only this bounded worker
                // set live prevents task metadata from exhausting memory before
                // any media work has completed.
                let mut processing_tasks = JoinSet::new();
                if let Some(spool) = spool {
                    let mut lines = BufReader::new(spool).lines();
                    while let Some(line) = lines.next_line().await? {
                        while processing_tasks.len() >= post_scan_task_concurrency {
                            if let Some(Err(error)) = processing_tasks.join_next().await {
                                warn!("Background library processing task failed: {error}");
                            }
                        }
                        let queued: QueuedMetadataItem = serde_json::from_str(&line)?;
                        processing_tasks.spawn(process_queued_item(queued));
                    }
                }
                for queued in media_items {
                    while processing_tasks.len() >= post_scan_task_concurrency {
                        if let Some(Err(error)) = processing_tasks.join_next().await {
                            warn!("Background library processing task failed: {error}");
                        }
                    }
                    processing_tasks.spawn(process_queued_item(queued));
                }
                while let Some(result) = processing_tasks.join_next().await {
                    if let Err(error) = result {
                        warn!("Background library processing task failed: {error}");
                    }
                }

                if let Some(preview_item_ids) = preview_item_ids {
                    if let Err(error) = video_previews::extract_new_video_previews(
                        &state_for_preview_extraction,
                        marker_library_id,
                        &preview_item_ids,
                    )
                    .await
                    {
                        warn!("Post-scan video preview extraction failed: {error:#}");
                    }
                }

                // Run only after the queued probe pass has supplied durations and
                // stream URLs for all newly discovered episodes.
                if detect_markers_after_scan {
                    if let Err(error) = intro_detection::detect_intro_markers(
                        &state_for_marker_detection,
                        Some(marker_library_id),
                    )
                    .await
                    {
                        warn!("Intro marker detection after scan failed: {error:#}");
                    }
                }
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

pub(crate) async fn remove_deleted_media_cache(
    pool: &emby_db::PgPool,
    cache_dir: &Path,
    cleanup: &emby_db::repo::items::DeletedMediaCleanup,
) {
    if let Err(error) = emby_metadata::images::remove_unreferenced_image_paths(
        pool,
        cache_dir,
        &cleanup.image_paths,
    )
    .await
    {
        warn!(%error, "Cannot remove deleted media artwork");
    }
}

pub(crate) async fn remove_orphaned_tv_hierarchy(
    pool: &emby_db::PgPool,
    cache_dir: &Path,
    library_id: uuid::Uuid,
) -> anyhow::Result<Vec<i64>> {
    async fn delete_candidates(
        pool: &emby_db::PgPool,
        cache_dir: &Path,
        ids: &[uuid::Uuid],
        removed_public_ids: &mut Vec<i64>,
    ) -> anyhow::Result<()> {
        for batch in ids.chunks(SCAN_RECONCILE_DELETE_BATCH_SIZE) {
            let cleanup = emby_db::repo::items::delete_many(pool, batch).await?;
            removed_public_ids.extend(cleanup.public_ids.iter().copied());
            remove_deleted_media_cache(pool, cache_dir, &cleanup).await;
        }
        Ok(())
    }

    // Delete empty seasons first so they no longer keep an otherwise empty
    // series alive. Synthetic rows are scanner-owned; real media versions are
    // never candidates for this maintenance pass.
    let orphaned_seasons =
        emby_db::repo::items::list_orphaned_synthetic_seasons(pool, library_id).await?;

    let mut removed_public_ids = Vec::new();
    delete_candidates(pool, cache_dir, &orphaned_seasons, &mut removed_public_ids).await?;

    let orphaned_series =
        emby_db::repo::items::list_orphaned_synthetic_series(pool, library_id).await?;
    delete_candidates(pool, cache_dir, &orphaned_series, &mut removed_public_ids).await?;

    Ok(removed_public_ids)
}
