//! Background retention, batching, and scheduled-task workers.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use emby_core::state::{AppState, PlaybackProgressUpdate};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::scanner_service::library_changed_item_ids;

pub(crate) const DEFAULT_LOG_RETENTION_DAYS: i64 = 3;
pub(crate) const MAX_LOG_RETENTION_DAYS: i64 = 90;
// Keep the retry buffers bounded as well as their input channels. If
// PostgreSQL is unavailable for an extended period, accepting new unique
// heartbeats into these collections would otherwise grow memory indefinitely.
pub(crate) const MAX_PENDING_ACTIVITY_UPDATES: usize = 8192;
pub(crate) const MAX_PENDING_PLAYBACK_PROGRESS_UPDATES: usize = 4096;
pub(crate) const PLAYBACK_PROGRESS_SLOT_COUNT: u64 = 30;
pub(crate) const RENDERED_IMAGE_CACHE_RETENTION_DAYS: u64 = 30;
/// Stagger daily cache maintenance away from cold boot so startup stays fast
/// and does not immediately walk large image cache directories.
pub(crate) const RENDERED_IMAGE_CACHE_INITIAL_DELAY: Duration = Duration::from_secs(5 * 60);
pub(crate) const ORPHANED_IMAGE_CACHE_INITIAL_DELAY: Duration = Duration::from_secs(10 * 60);
/// A `LibraryChanged` notification is replicated to every connected client.
/// Keep normal incremental changes precise, but do not turn an initial large
/// scan into a multi-megabyte WebSocket payload per connection.
pub(crate) const MAX_LIBRARY_CHANGED_ITEM_IDS: usize = 1_000;
pub(crate) const DELETED_MEDIA_REFRESH_INTERVAL: Duration = Duration::from_millis(500);
// A full reconciliation can remove hundreds of thousands of missing paths.

/// Resolve persisted log retention days fail-closed: only a legitimately
/// absent setting falls back to `DEFAULT_LOG_RETENTION_DAYS`. Database errors
/// or unparseable values skip pruning instead of silently deleting logs using
/// the short default retention.
pub(crate) fn resolve_log_retention_days<E: std::fmt::Display>(
    setting: Result<Option<String>, E>,
) -> Option<i64> {
    match setting {
        Ok(Some(value)) => match value.trim().parse::<i64>() {
            Ok(days) => Some(days),
            Err(error) => {
                warn!(%value, %error, "Invalid persisted log_file_retention_days; skipping log prune");
                None
            }
        },
        Ok(None) => Some(DEFAULT_LOG_RETENTION_DAYS),
        Err(error) => {
            warn!(%error, "Cannot load log_file_retention_days from database; skipping log prune");
            None
        }
    }
}

/// Resolves once `shutdown_rx` becomes `true` (or its sender is dropped).
/// Cancel-safe for use inside `tokio::select!`.
pub(crate) async fn wait_for_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    while !*shutdown_rx.borrow() {
        if shutdown_rx.changed().await.is_err() {
            break;
        }
    }
}

pub(crate) fn start_log_retention_worker(
    pool: emby_db::PgPool,
    log_dir: PathBuf,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let start = tokio::time::Instant::now() + Duration::from_secs(60 * 60);
        let mut interval = tokio::time::interval_at(start, Duration::from_secs(60 * 60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = wait_for_shutdown(&mut shutdown_rx) => break,
                _ = interval.tick() => {}
            }
            let Some(retention_days) = resolve_log_retention_days(
                emby_db::repo::settings::get(&pool, "log_file_retention_days").await,
            ) else {
                continue;
            };
            let prune_dir = log_dir.clone();
            let prune_result =
                tokio::task::spawn_blocking(move || prune_rolled_logs(&prune_dir, retention_days))
                    .await
                    .unwrap_or_else(|error| Err(std::io::Error::other(error.to_string())));
            match prune_result {
                Ok(removed) if removed > 0 => info!(removed, "Pruned expired log files"),
                Ok(_) => {}
                Err(error) => warn!(%error, "Cannot prune rolled log files"),
            }
        }
    });
}

/// Rendered artwork is keyed by source image tag. Replacing metadata makes
/// older variants unreachable, so trim them outside the request path. A
/// cache miss is harmless: the existing per-variant lock recreates it.
pub(crate) fn start_rendered_image_cache_retention_worker(
    cache_dir: PathBuf,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let start = tokio::time::Instant::now() + RENDERED_IMAGE_CACHE_INITIAL_DELAY;
        let mut interval = tokio::time::interval_at(start, Duration::from_secs(24 * 60 * 60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = wait_for_shutdown(&mut shutdown_rx) => break,
                _ = interval.tick() => {}
            }
            let rendered_dir = cache_dir.join("images").join("rendered");
            let result = tokio::task::spawn_blocking(move || {
                prune_rendered_image_cache(&rendered_dir, RENDERED_IMAGE_CACHE_RETENTION_DAYS)
            })
            .await
            .unwrap_or_else(|error| Err(std::io::Error::other(error.to_string())));
            match result {
                Ok(removed) if removed > 0 => {
                    info!(removed, "Pruned expired rendered image variants")
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => warn!(%error, "Cannot prune rendered image variants"),
            }
        }
    })
}

pub(crate) const ORPHANED_IMAGE_CACHE_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// Reconcile physical artwork with database ownership once per day. A grace
/// period prevents the maintenance pass from racing an image that has been
/// published but whose owner row has not committed yet.
pub(crate) fn start_orphaned_image_cache_retention_worker(
    pool: emby_db::PgPool,
    cache_dir: PathBuf,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let start = tokio::time::Instant::now() + ORPHANED_IMAGE_CACHE_INITIAL_DELAY;
        let mut interval = tokio::time::interval_at(start, Duration::from_secs(24 * 60 * 60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = wait_for_shutdown(&mut shutdown_rx) => break,
                _ = interval.tick() => {}
            }
            let referenced: Vec<String> =
                match emby_db::repo::images::list_all_referenced_paths(&pool).await {
                    Ok(paths) => paths,
                    Err(error) => {
                        warn!(%error, "Cannot load image references for cache maintenance");
                        continue;
                    }
                };
            let referenced = referenced.into_iter().map(PathBuf::from).collect();
            let cache_dir = cache_dir.clone();
            let result = tokio::task::spawn_blocking(move || {
                prune_orphaned_image_cache(&cache_dir, &referenced, ORPHANED_IMAGE_CACHE_GRACE)
            })
            .await
            .unwrap_or_else(|error| Err(std::io::Error::other(error.to_string())));
            match result {
                Ok((removed, bytes)) if removed > 0 => {
                    info!(
                        removed,
                        reclaimed_bytes = bytes,
                        "Pruned orphaned image cache files"
                    )
                }
                Ok(_) => {}
                Err(error) => warn!(%error, "Cannot prune orphaned image cache files"),
            }
        }
    })
}

// runtime-guard: allow-blocking(spawn_blocking-orphaned-image-pruner)
pub(crate) fn prune_orphaned_image_cache(
    cache_dir: &Path,
    referenced: &HashSet<PathBuf>,
    grace: Duration,
) -> std::io::Result<(usize, u64)> {
    let Some(cutoff) = SystemTime::now().checked_sub(grace) else {
        return Ok((0, 0));
    };
    let images_dir = cache_dir.join("images");
    let rendered_dir = images_dir.join("rendered");
    let mut pending = Vec::new();
    // Legacy root files and every managed subdirectory are eligible. This
    // avoids traversing unrelated cache areas such as chapters/transcodes.
    match std::fs::read_dir(&images_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                if entry.file_type()?.is_dir() {
                    if path != rendered_dir {
                        pending.push(path);
                    }
                } else if entry.file_type()?.is_file() {
                    pending.push(path);
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    pending.push(cache_dir.join("emby-import-images"));
    let mut removed = 0;
    let mut bytes = 0_u64;
    while let Some(directory) = pending.pop() {
        if directory.is_file() {
            if referenced.contains(&directory) {
                continue;
            }
            let metadata = std::fs::metadata(&directory)?;
            if metadata.modified()? < cutoff {
                std::fs::remove_file(&directory)?;
                removed += 1;
                bytes = bytes.saturating_add(metadata.len());
            }
            continue;
        }
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                if path != rendered_dir {
                    pending.push(path);
                }
                continue;
            }
            if !file_type.is_file()
                || referenced.contains(&path)
                || path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with('.') && name.ends_with(".tmp"))
            {
                continue;
            }
            let metadata = entry.metadata()?;
            if metadata.modified()? >= cutoff {
                continue;
            }
            std::fs::remove_file(&path)?;
            removed += 1;
            bytes = bytes.saturating_add(metadata.len());
        }
    }
    Ok((removed, bytes))
}

#[cfg(test)]
pub(crate) fn cache_test_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("linlang-{name}-{}", uuid::Uuid::new_v4()))
}

// runtime-guard: allow-blocking(spawn_blocking-rendered-image-pruner)
pub(crate) fn prune_rendered_image_cache(
    cache_dir: &Path,
    retention_days: u64,
) -> std::io::Result<usize> {
    let Some(cutoff) = SystemTime::now().checked_sub(Duration::from_secs(retention_days * 86_400))
    else {
        return Ok(0);
    };
    let mut removed = 0;
    for entry in std::fs::read_dir(cache_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() || entry.metadata()?.modified()? >= cutoff {
            continue;
        }
        std::fs::remove_file(entry.path())?;
        removed += 1;
    }
    Ok(removed)
}

// runtime-guard: allow-blocking(spawn_blocking-log-pruner)
pub(crate) fn prune_rolled_logs(log_dir: &Path, retention_days: i64) -> std::io::Result<usize> {
    let retention_days = retention_days.clamp(1, MAX_LOG_RETENTION_DAYS) as u64;
    let Some(cutoff) = SystemTime::now().checked_sub(Duration::from_secs(retention_days * 86_400))
    else {
        return Ok(0);
    };
    let mut removed = 0;
    for entry in std::fs::read_dir(log_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name != "linlangserver.log" && !name.starts_with("linlangserver.log.") {
            continue;
        }
        let modified = entry.metadata()?.modified()?;
        if modified < cutoff {
            std::fs::remove_file(entry.path())?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// 后台任务：每 30 秒批量更新活跃 session 的 last_activity_date。
/// 请求路径只需往 channel 发一个 token（非阻塞），不做任何数据库操作。
pub(crate) fn start_activity_updater(
    mut rx: mpsc::Receiver<String>,
    pool: emby_db::PgPool,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    let handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut pending: std::collections::HashSet<String> = std::collections::HashSet::new();

        loop {
            tokio::select! {
                _ = wait_for_shutdown(&mut shutdown_rx) => {
                    while let Ok(token) = rx.try_recv() {
                        if pending.len() >= MAX_PENDING_ACTIVITY_UPDATES
                            && !pending.contains(&token)
                        {
                            flush_session_activity(&pool, &mut pending).await;
                        }
                        if pending.len() < MAX_PENDING_ACTIVITY_UPDATES {
                            pending.insert(token);
                        }
                    }
                    flush_session_activity(&pool, &mut pending).await;
                    break;
                }
                token = rx.recv() => {
                    match token {
                        Some(token) => {
                            let was_empty = pending.is_empty();
                            if pending.len() >= MAX_PENDING_ACTIVITY_UPDATES
                                && !pending.contains(&token)
                            {
                                flush_session_activity(&pool, &mut pending).await;
                            }
                            if pending.len() < MAX_PENDING_ACTIVITY_UPDATES {
                                pending.insert(token);
                            }
                            if was_empty && !pending.is_empty() {
                                interval.reset();
                            }
                        }
                        None => {
                            flush_session_activity(&pool, &mut pending).await;
                            break;
                        }
                    }
                }
                _ = interval.tick(), if !pending.is_empty() => {
                    flush_session_activity(&pool, &mut pending).await;
                }
            }
        }
    });
    info!("Activity updater started (flush interval: 30s)");
    handle
}

/// Persists only the latest progress position per session. Sessions are
/// deterministically spread over thirty one-second slots, avoiding a periodic
/// write spike while keeping each active resume position at most ~30 seconds
/// behind. Playback stop remains synchronous, and the database predicate keeps
/// a delayed batch from resurrecting a stopped or switched session.
pub(crate) fn start_playback_progress_updater(
    mut rx: mpsc::Receiver<PlaybackProgressUpdate>,
    state: AppState,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    let handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut pending: std::collections::HashMap<String, PlaybackProgressUpdate> =
            std::collections::HashMap::new();
        let mut slot = 0;

        loop {
            tokio::select! {
                _ = wait_for_shutdown(&mut shutdown_rx) => {
                    while let Ok(update) = rx.try_recv() {
                        if pending.len() < MAX_PENDING_PLAYBACK_PROGRESS_UPDATES
                            || pending.contains_key(&update.session_id)
                        {
                            pending.insert(update.session_id.clone(), update);
                        }
                    }
                    flush_playback_progress(&state, &mut pending, None).await;
                    break;
                }
                update = rx.recv() => match update {
                    Some(update) => {
                        let was_empty = pending.is_empty();
                        if pending.len() >= MAX_PENDING_PLAYBACK_PROGRESS_UPDATES
                            && !pending.contains_key(&update.session_id)
                        {
                            // Progress is lossy and the client will report
                            // again. Do not turn queue saturation into one
                            // multi-thousand-row emergency write spike.
                            debug!(session_id = %update.session_id, "playback progress buffer full; dropping new session heartbeat");
                            continue;
                        }
                        if pending.len() < MAX_PENDING_PLAYBACK_PROGRESS_UPDATES
                            || pending.contains_key(&update.session_id)
                        {
                            pending.insert(update.session_id.clone(), update);
                        }
                        if was_empty && !pending.is_empty() {
                            interval.reset();
                        }
                    }
                    None => {
                        flush_playback_progress(&state, &mut pending, None).await;
                        break;
                    }
                },
                _ = interval.tick(), if !pending.is_empty() => {
                    flush_playback_progress(&state, &mut pending, Some(slot)).await;
                    slot = (slot + 1) % PLAYBACK_PROGRESS_SLOT_COUNT;
                },
            }
        }
    });
    info!("Playback progress updater started (30 one-second write slots)");
    handle
}

#[derive(Clone, Copy)]
pub(crate) struct DeletedMediaEvent {
    pub(crate) library_id: i64,
    pub(crate) item_id: i64,
    pub(crate) season_id: Option<i64>,
    pub(crate) series_id: Option<i64>,
}

#[derive(Default)]
pub(crate) struct PendingLibraryRemovals {
    pub(crate) item_ids: Vec<i64>,
    pub(crate) change_count: usize,
    pub(crate) candidate_seasons: std::collections::HashSet<i64>,
    pub(crate) candidate_series: std::collections::HashSet<i64>,
}

fn record_deleted_media_event(
    pending: &mut std::collections::HashMap<i64, PendingLibraryRemovals>,
    event: DeletedMediaEvent,
) {
    let library = pending.entry(event.library_id).or_default();
    library.change_count += 1;
    if library.item_ids.len() < MAX_LIBRARY_CHANGED_ITEM_IDS {
        library.item_ids.push(event.item_id);
    }
    if let Some(season_id) = event.season_id {
        library.candidate_seasons.insert(season_id);
    }
    if let Some(series_id) = event.series_id {
        library.candidate_series.insert(series_id);
    }
}

/// Coalesces watcher-driven removals before refreshing the compact count table,
/// invalidating shared read caches, and notifying clients. A directory delete
/// can emit hundreds of thousands of file events; doing those operations once
/// per file would turn an otherwise bounded delete worker into a DB/Redis storm.
pub(crate) fn start_deleted_media_refresher(
    mut rx: mpsc::Receiver<DeletedMediaEvent>,
    state: AppState,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut pending = std::collections::HashMap::<i64, PendingLibraryRemovals>::new();
        loop {
            if pending.is_empty() {
                tokio::select! {
                    _ = wait_for_shutdown(&mut shutdown_rx) => {
                        while let Ok(event) = rx.try_recv() {
                            record_deleted_media_event(&mut pending, event);
                        }
                        flush_deleted_media_events(&state, &mut pending).await;
                        break;
                    }
                    event = rx.recv() => match event {
                        Some(event) => record_deleted_media_event(&mut pending, event),
                        None => break,
                    }
                }
                continue;
            }
            tokio::select! {
                _ = wait_for_shutdown(&mut shutdown_rx) => {
                    while let Ok(event) = rx.try_recv() {
                        record_deleted_media_event(&mut pending, event);
                    }
                    flush_deleted_media_events(&state, &mut pending).await;
                    break;
                }
                received = tokio::time::timeout(DELETED_MEDIA_REFRESH_INTERVAL, rx.recv()) => {
                    match received {
                        Ok(Some(event)) => record_deleted_media_event(&mut pending, event),
                        Ok(None) => {
                            flush_deleted_media_events(&state, &mut pending).await;
                            break;
                        }
                        Err(_) => flush_deleted_media_events(&state, &mut pending).await,
                    }
                }
            }
        }
    })
}

#[expect(
    clippy::cognitive_complexity,
    reason = "subproject-3: split library reconciliation and notifications"
)]
pub(crate) async fn flush_deleted_media_events(
    state: &AppState,
    pending: &mut std::collections::HashMap<i64, PendingLibraryRemovals>,
) {
    if pending.is_empty() {
        return;
    }
    let batches = std::mem::take(pending);
    let mut completed = Vec::with_capacity(batches.len());
    for (library_id, mut batch) in batches {
        let library = match emby_db::repo::libraries::get_by_id(&state.db, library_id).await {
            Ok(library) => library,
            Err(error) => {
                warn!(%library_id, %error, "Cannot resolve deleted media library metadata");
                None
            }
        };
        if library.as_ref().is_some_and(|lib| lib.r#type == "tvshows") {
            let scan_lock = state.library_scan_lock(library_id);
            match scan_lock.try_lock() {
                Ok(_scan_guard) => {
                    let seasons: Vec<i64> = batch.candidate_seasons.iter().copied().collect();
                    let series: Vec<i64> = batch.candidate_series.iter().copied().collect();
                    let seasons_opt = (!seasons.is_empty()).then_some(seasons.as_slice());
                    let series_opt = (!series.is_empty()).then_some(series.as_slice());
                    match crate::scanner_service::remove_orphaned_tv_hierarchy(
                        state,
                        library_id,
                        seasons_opt,
                        series_opt,
                    )
                    .await
                    {
                        Ok(orphaned_ids) if !orphaned_ids.is_empty() => {
                            let remaining =
                                MAX_LIBRARY_CHANGED_ITEM_IDS.saturating_sub(batch.item_ids.len());
                            batch
                                .item_ids
                                .extend(orphaned_ids.iter().take(remaining).copied());
                            batch.change_count += orphaned_ids.len();
                        }
                        Ok(_) => {}
                        Err(error) => {
                            warn!(%library_id, %error, "Cannot prune orphaned TV hierarchy after realtime media deletion");
                        }
                    }
                }
                Err(_) => {
                    // A scan is currently mutating this library's TV hierarchy;
                    // defer orphan pruning to the scan's own completion pass so
                    // newly created Series/Season shells are never raced.
                    state.mark_tv_orphan_prune_needed(library_id);
                }
            }
        }
        if let Err(error) =
            emby_db::repo::items::refresh_library_item_counts(&state.db, library_id).await
        {
            warn!(%library_id, %error, "Cannot refresh library counts after media deletion; retrying");
            pending.insert(library_id, batch);
        } else {
            let folder_ids = library
                .map(|lib| vec![lib.id.to_string()])
                .unwrap_or_default();
            completed.push((library_id, batch, folder_ids));
        }
    }
    if completed.is_empty() {
        return;
    }
    state.invalidate_media_read_cache().await;
    for (library_id, batch, folder_ids) in completed {
        info!(
            %library_id,
            removed = batch.change_count,
            "Processed watcher-driven media deletions"
        );
        state.broadcast_ws(emby_core::state::WsMessage {
            message_type: "LibraryChanged".into(),
            data: serde_json::json!({
                "ItemsAdded": [],
                "ItemsRemoved": library_changed_item_ids(&batch.item_ids, batch.change_count),
                "ItemsUpdated": [],
                "FoldersAddedTo": folder_ids,
                "FoldersRemovedFrom": [],
                "IsEmpty": false,
            }),
            message_id: uuid::Uuid::new_v4().to_string(),
        });
    }
}

pub(crate) async fn flush_playback_progress(
    state: &AppState,
    pending: &mut std::collections::HashMap<String, PlaybackProgressUpdate>,
    slot: Option<u64>,
) {
    if pending.is_empty() {
        return;
    }
    let selected_session_ids: Vec<String> = pending
        .keys()
        .filter(|session_id| slot.is_none_or(|slot| playback_progress_slot(session_id) == slot))
        .cloned()
        .collect();
    if selected_session_ids.is_empty() {
        return;
    }
    let selected: Vec<PlaybackProgressUpdate> = selected_session_ids
        .iter()
        .filter_map(|session_id| pending.get(session_id).cloned())
        .collect();
    let session_updates: Vec<(String, i64, i64)> = selected
        .iter()
        .map(|update| {
            (
                update.session_id.clone(),
                update.item_id,
                update.position_ticks,
            )
        })
        .collect();
    let resume_updates: Vec<emby_db::repo::playstate::PlaybackProgressUpdate> = selected
        .iter()
        .filter(|update| !update.user_id.is_nil())
        .map(|update| {
            (
                update.session_id.clone(),
                update.user_id,
                update.item_id,
                update.position_ticks,
                update.run_time_ticks,
                update.played_to_completion,
                update.reported_at,
            )
        })
        .collect();
    let session_result =
        emby_db::repo::sessions::update_now_playing_positions_batch(&state.db, &session_updates)
            .await;
    let resume_result =
        emby_db::repo::playstate::record_playback_progress_batch(&state.db, &resume_updates).await;
    match (session_result, resume_result) {
        (Ok(_), Ok(affected_users)) => {
            for session_id in selected_session_ids {
                pending.remove(&session_id);
            }
            for user_id in affected_users {
                state.invalidate_user_media_read_cache(user_id).await;
            }
            debug!(
                count = selected.len(),
                "playback_progress_updater: persisted latest positions"
            );
        }
        (session_result, resume_result) => {
            if let Err(error) = session_result {
                warn!("playback_progress_updater: session update failed, will retry: {error}");
            }
            if let Err(error) = resume_result {
                warn!("playback_progress_updater: resume update failed, will retry: {error}");
            }
        }
    }
}

pub(crate) fn playback_progress_slot(session_id: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    session_id.hash(&mut hasher);
    hasher.finish() % PLAYBACK_PROGRESS_SLOT_COUNT
}

pub(crate) async fn flush_session_activity(
    pool: &emby_db::PgPool,
    pending: &mut std::collections::HashSet<String>,
) {
    if pending.is_empty() {
        return;
    }
    let tokens: Vec<String> = pending.iter().cloned().collect();
    let count = tokens.len();
    match emby_db::repo::sessions::touch_batch(pool, &tokens).await {
        Ok(_) => {
            pending.clear();
            debug!("activity_updater: updated {count} sessions");
        }
        Err(error) => warn!("activity_updater: update failed, will retry: {error}"),
    }
}

async fn dispatch_due_tasks(
    state: &AppState,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> emby_core::error::AppResult<()> {
    // One query claims the entire batch. Cover it until every row has its
    // own queue guard, including rows still waiting for channel capacity.
    let _claiming = state.track_active_job();
    let due = emby_db::repo::tasks::take_due_tasks(&state.db, shutdown_rx).await?;
    for task in due {
        let key = task.key;
        if let Err(error) = emby_db::repo::tasks::enqueue_claimed_task(state, &key).await {
            warn!("Cannot queue scheduled task {key}: {error}");
        }
    }
    Ok(())
}

/// Runs persisted ScheduledTaskService entries with interval, daily, weekly,
/// or startup triggers. Actual work still goes through the same serialized
/// scanner and marker paths used by the rest of the server, so a scheduled
/// scan cannot race a watcher scan.
pub(crate) fn start_scheduled_task_runner(
    state: AppState,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if *shutdown_rx.borrow() {
            return;
        }
        if let Err(error) = emby_db::repo::tasks::ensure_builtin_tasks(&state.db).await {
            warn!("Cannot initialize scheduled tasks: {error}");
            return;
        }
        if let Err(error) = emby_db::repo::tasks::recover_interrupted_tasks(&state.db).await {
            warn!("Cannot recover interrupted scheduled tasks: {error}");
        }
        if let Err(error) = emby_db::repo::tasks::initialize_next_runs(&state.db).await {
            warn!("Cannot initialize scheduled task due times: {error}");
        }

        const MAX_SCHEDULE_SLEEP: Duration = Duration::from_secs(3_600);
        const ERROR_RETRY_DELAY: Duration = Duration::from_secs(15);

        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            // Enable the schedule notification listener before querying
            // PostgreSQL so a trigger update or task completion concurrent with
            // this pass immediately triggers a re-check.
            let notified = state.scheduled_tasks_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if let Err(error) = dispatch_due_tasks(&state, &mut shutdown_rx).await {
                warn!("Cannot retrieve due scheduled tasks: {error}");
                tokio::select! {
                    _ = wait_for_shutdown(&mut shutdown_rx) => break,
                    _ = notified => {}
                    _ = tokio::time::sleep(ERROR_RETRY_DELAY) => {}
                }
                continue;
            }
            if *shutdown_rx.borrow() {
                break;
            }

            let next_due = tokio::select! {
                _ = wait_for_shutdown(&mut shutdown_rx) => break,
                delay = emby_db::repo::tasks::next_due_delay_secs(&state.db) => delay,
            };
            match next_due {
                Ok(Some(delay_secs)) => {
                    let wait = if !delay_secs.is_finite() || delay_secs <= 0.0 {
                        // Guard against a tight spin if a due row remained idle
                        // for any transient reason.
                        Duration::from_millis(100)
                    } else {
                        Duration::from_secs_f64(delay_secs).min(MAX_SCHEDULE_SLEEP)
                    };
                    tokio::select! {
                        _ = wait_for_shutdown(&mut shutdown_rx) => break,
                        _ = notified => {}
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
                Ok(None) => {
                    tokio::select! {
                        _ = wait_for_shutdown(&mut shutdown_rx) => break,
                        _ = notified => {}
                    }
                }
                Err(error) => {
                    warn!("Cannot determine next scheduled task due time: {error}");
                    tokio::select! {
                        _ = wait_for_shutdown(&mut shutdown_rx) => break,
                        _ = notified => {}
                        _ = tokio::time::sleep(ERROR_RETRY_DELAY) => {}
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rendered_image_cache_worker_defers_boot_pass_and_exits_on_shutdown() {
        let dir = cache_test_path("deferred-rendered");
        let rendered_dir = dir.join("images").join("rendered");
        std::fs::create_dir_all(&rendered_dir).unwrap();
        let file = rendered_dir.join("stale.jpg");
        std::fs::write(&file, b"img").unwrap();

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = start_rendered_image_cache_retention_worker(dir.clone(), shutdown_rx);

        // Give the spawned task a moment to enter its initial deferred wait.
        tokio::task::yield_now().await;
        assert!(file.exists());

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("worker should exit promptly on shutdown")
            .unwrap();
        assert!(file.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn wait_for_shutdown_resolves_when_signalled_or_already_true() {
        let (tx, mut rx) = watch::channel(true);
        tokio::time::timeout(Duration::from_millis(100), wait_for_shutdown(&mut rx))
            .await
            .expect("already-true shutdown should resolve immediately");
        drop(tx);

        let (tx, mut rx) = watch::channel(false);
        let waiter = tokio::spawn(async move {
            wait_for_shutdown(&mut rx).await;
        });
        tx.send(false).unwrap();
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("signalled shutdown should resolve")
            .unwrap();
    }
}
