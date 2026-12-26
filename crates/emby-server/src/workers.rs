//! Background retention, batching, and scheduled-task workers.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use emby_core::concurrency::lock_unpoisoned;
use emby_core::state::{AppState, PlaybackProgressUpdate, WsMessage};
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
const PROGRESS_UPDATE_MIN_INTERVAL: Duration = Duration::from_secs(1);
pub(crate) const RENDERED_IMAGE_CACHE_RETENTION_DAYS: u64 = 30;
pub(crate) const NON_IMAGE_CACHE_RETENTION_DAYS: u64 = 30;
pub(crate) const DEFAULT_ACTIVITY_LOG_RETENTION_DAYS: i64 = 365;
pub(crate) const ACTIVITY_LOG_RETENTION_SETTING_KEY: &str = "activity_log_retention_days";
const MAX_ACTIVITY_LOG_RETENTION_DAYS: i64 = 36_500;
const ACTIVITY_LOG_PRUNE_BATCH_SIZE: i64 = 2_000;
/// Stagger daily cache maintenance away from cold boot so startup stays fast
/// and does not immediately walk large image cache directories.
pub(crate) const RENDERED_IMAGE_CACHE_INITIAL_DELAY: Duration = Duration::from_secs(5 * 60);
pub(crate) const ORPHANED_IMAGE_CACHE_INITIAL_DELAY: Duration = Duration::from_secs(10 * 60);
pub(crate) const DAILY_MAINTENANCE_INITIAL_DELAY: Duration = Duration::from_secs(15 * 60);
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

/// Resolve persisted `activity_log` retention days fail-closed:
/// - `Ok(None)` defaults to `DEFAULT_ACTIVITY_LOG_RETENTION_DAYS` (365 days);
/// - `Ok(Some("0"))` returns `Some(0)` (keep forever, skip pruning);
/// - `Ok(Some(positive))` returns `Some(days)`;
/// - negative values, parse errors, or database errors return `None` (skip pruning).
pub(crate) fn resolve_activity_log_retention_days<E: std::fmt::Display>(
    setting: Result<Option<String>, E>,
) -> Option<i64> {
    match setting {
        Ok(Some(value)) => match value.trim().parse::<i64>() {
            Ok(days) if days >= 0 => Some(days),
            Ok(days) => {
                warn!(
                    %value,
                    days,
                    "Invalid negative activity_log_retention_days; skipping activity_log prune"
                );
                None
            }
            Err(error) => {
                warn!(
                    %value,
                    %error,
                    "Invalid persisted activity_log_retention_days; skipping activity_log prune"
                );
                None
            }
        },
        Ok(None) => Some(DEFAULT_ACTIVITY_LOG_RETENTION_DAYS),
        Err(error) => {
            warn!(
                %error,
                "Cannot load activity_log_retention_days from database; skipping activity_log prune"
            );
            None
        }
    }
}

pub(crate) struct ProgressThrottle {
    last_report: Mutex<(Instant, f32)>,
}

impl ProgressThrottle {
    pub(crate) fn new() -> Self {
        Self {
            last_report: Mutex::new((Instant::now(), 0.0)),
        }
    }

    pub(crate) fn should_report(&self, pct: f32, finished: bool) -> bool {
        let mut last = lock_unpoisoned(&self.last_report);
        let (last_at, last_pct) = *last;
        if finished || pct - last_pct >= 2.0 || last_at.elapsed() >= PROGRESS_UPDATE_MIN_INTERVAL {
            *last = (Instant::now(), pct);
            true
        } else {
            false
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

fn maintenance_interval(delay: Duration, period: Duration) -> tokio::time::Interval {
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + delay, period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval
}

async fn next_maintenance_tick(
    interval: &mut tokio::time::Interval,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        _ = wait_for_shutdown(shutdown) => false,
        _ = interval.tick() => true,
    }
}

pub(crate) fn start_log_retention_worker(
    pool: emby_db::PgPool,
    log_dir: PathBuf,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut interval =
            maintenance_interval(Duration::from_secs(60 * 60), Duration::from_secs(60 * 60));
        while next_maintenance_tick(&mut interval, &mut shutdown_rx).await {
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
        let mut interval = maintenance_interval(
            RENDERED_IMAGE_CACHE_INITIAL_DELAY,
            Duration::from_secs(24 * 60 * 60),
        );
        while next_maintenance_tick(&mut interval, &mut shutdown_rx).await {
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
pub(crate) const ORPHANED_VERSION_CACHE_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// Daily low-priority maintenance covering non-image disk cache TTL & orphan
/// directory reconciliation, `activity_log` retention, and lock-free PostgreSQL
/// `ANALYZE` / `VACUUM (ANALYZE)`.
pub(crate) fn start_daily_maintenance_worker(
    pool: emby_db::PgPool,
    cache_dir: PathBuf,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = maintenance_interval(
            DAILY_MAINTENANCE_INITIAL_DELAY,
            Duration::from_secs(24 * 60 * 60),
        );
        while next_maintenance_tick(&mut interval, &mut shutdown_rx).await {
            run_daily_maintenance_pass(&pool, &cache_dir, &shutdown_rx).await;
        }
    })
}

async fn run_daily_maintenance_pass(
    pool: &emby_db::PgPool,
    cache_dir: &Path,
    shutdown_rx: &watch::Receiver<bool>,
) {
    run_non_image_ttl_cache_prune(cache_dir).await;
    if *shutdown_rx.borrow() {
        return;
    }
    run_orphaned_version_cache_prune(pool, cache_dir).await;
    if *shutdown_rx.borrow() {
        return;
    }
    let activity_deleted = run_activity_log_retention_prune(pool, shutdown_rx).await;
    if *shutdown_rx.borrow() {
        return;
    }
    run_lock_free_pg_maintenance(pool, activity_deleted).await;
}

async fn run_non_image_ttl_cache_prune(cache_dir: &Path) {
    let dir = cache_dir.to_path_buf();
    let result = tokio::task::spawn_blocking(move || {
        prune_non_image_ttl_cache(&dir, NON_IMAGE_CACHE_RETENTION_DAYS)
    })
    .await
    .unwrap_or_else(|error| Err(std::io::Error::other(error.to_string())));
    match result {
        Ok((removed, bytes)) if removed > 0 => info!(
            removed,
            reclaimed_bytes = bytes,
            "Pruned expired subtitle and attachment cache files"
        ),
        Ok(_) => {}
        Err(error) => warn!(%error, "Cannot prune expired subtitle and attachment cache files"),
    }
}

async fn run_orphaned_version_cache_prune(pool: &emby_db::PgPool, cache_dir: &Path) {
    let live_version_ids = match emby_db::repo::images::list_all_version_ids(pool).await {
        Ok(ids) => ids,
        Err(error) => {
            warn!(%error, "Cannot load live media version IDs for orphaned cache maintenance");
            return;
        }
    };
    let dir = cache_dir.to_path_buf();
    let result = tokio::task::spawn_blocking(move || {
        prune_orphaned_version_caches(&dir, &live_version_ids, ORPHANED_VERSION_CACHE_GRACE)
    })
    .await
    .unwrap_or_else(|error| Err(std::io::Error::other(error.to_string())));
    match result {
        Ok((removed, bytes)) if removed > 0 => info!(
            removed,
            reclaimed_bytes = bytes,
            "Pruned orphaned version cache directories"
        ),
        Ok(_) => {}
        Err(error) => warn!(%error, "Cannot prune orphaned version cache directories"),
    }
}

async fn run_activity_log_retention_prune(
    pool: &emby_db::PgPool,
    shutdown_rx: &watch::Receiver<bool>,
) -> u64 {
    let Some(retention_days) = resolve_activity_log_retention_days(
        emby_db::repo::settings::get(pool, ACTIVITY_LOG_RETENTION_SETTING_KEY).await,
    ) else {
        return 0;
    };
    if retention_days == 0 {
        return 0;
    }
    let cutoff = chrono::Utc::now()
        - chrono::Duration::days(retention_days.min(MAX_ACTIVITY_LOG_RETENTION_DAYS));
    match emby_db::repo::activity::delete_older_than_batched(
        pool,
        cutoff,
        ACTIVITY_LOG_PRUNE_BATCH_SIZE,
        Some(shutdown_rx),
    )
    .await
    {
        Ok(deleted) => {
            if deleted > 0 {
                info!(deleted, retention_days, "Pruned expired activity_log rows");
            }
            deleted
        }
        Err(error) => {
            warn!(%error, "Cannot prune expired activity_log rows");
            0
        }
    }
}

/// Runs lock-free daily PostgreSQL `ANALYZE` across core catalog tables and
/// lock-free `VACUUM (ANALYZE)` across high-churn tables. Never executes
/// table-locking `VACUUM FULL` or blocking `REINDEX`.
pub(crate) async fn run_lock_free_pg_maintenance(pool: &emby_db::PgPool, activity_deleted: u64) {
    use emby_db::repo::activity::LockFreeMaintenanceOp;

    let ops = [
        LockFreeMaintenanceOp::AnalyzeMediaEntities,
        LockFreeMaintenanceOp::AnalyzeMediaVersions,
        LockFreeMaintenanceOp::AnalyzePersonLibraryCredits,
        LockFreeMaintenanceOp::AnalyzeImages,
        LockFreeMaintenanceOp::AnalyzeUserItemData,
        if activity_deleted > 0 {
            LockFreeMaintenanceOp::VacuumAnalyzeActivityLog
        } else {
            LockFreeMaintenanceOp::AnalyzeActivityLog
        },
        LockFreeMaintenanceOp::VacuumAnalyzeSessions,
        LockFreeMaintenanceOp::VacuumAnalyzePlaybackActivity,
    ];
    for op in ops {
        let started = std::time::Instant::now();
        match emby_db::repo::activity::run_lock_free_maintenance_op(pool, op).await {
            Ok(true) => {
                tracing::debug!(
                    statement = op.sql(),
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "Completed lock-free PostgreSQL maintenance statement"
                );
            }
            Ok(false) => {
                tracing::debug!(
                    statement = op.sql(),
                    "Skipped PostgreSQL ANALYZE because planner statistics are fresh"
                );
            }
            Err(error) => {
                warn!(
                    statement = op.sql(),
                    %error,
                    "Lock-free PostgreSQL maintenance statement failed"
                );
            }
        }
    }
}

fn is_temp_cache_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".tmp") || name.starts_with(".attachment-"))
}

enum TtlFilePruneOutcome {
    Kept,
    AlreadyGone,
    Removed(u64),
}

/// Prunes expired regular files under `cache/subtitles` and `cache/attachments`
/// (skipping `.tmp` files) and removes subdirectories emptied by pruning while
/// keeping top-level roots intact.
// runtime-guard: allow-blocking(spawn_blocking-non-image-ttl-pruner)
pub(crate) fn prune_non_image_ttl_cache(
    cache_dir: &Path,
    retention_days: u64,
) -> std::io::Result<(usize, u64)> {
    let Some(cutoff) =
        SystemTime::now().checked_sub(Duration::from_secs(retention_days.saturating_mul(86_400)))
    else {
        return Ok((0, 0));
    };
    let mut removed_files = 0usize;
    let mut reclaimed_bytes = 0u64;
    for subdir in ["subtitles", "attachments"] {
        let root = cache_dir.join(subdir);
        let (files, bytes, _) = prune_ttl_dir_recursive(&root, cutoff, false)?;
        removed_files = removed_files.saturating_add(files);
        reclaimed_bytes = reclaimed_bytes.saturating_add(bytes);
    }
    Ok((removed_files, reclaimed_bytes))
}

// runtime-guard: allow-blocking(spawn_blocking-non-image-ttl-pruner)
fn prune_ttl_dir_recursive(
    dir: &Path,
    cutoff: SystemTime,
    remove_if_empty: bool,
) -> std::io::Result<(usize, u64, bool)> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0, true)),
        Err(error) => return Err(error),
    };
    let mut removed_files = 0usize;
    let mut reclaimed_bytes = 0u64;
    let mut remaining_entries = 0usize;

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let path = entry.path();
        if file_type.is_dir() {
            let (child_files, child_bytes, child_removed) =
                prune_ttl_dir_recursive(&path, cutoff, true)?;
            removed_files = removed_files.saturating_add(child_files);
            reclaimed_bytes = reclaimed_bytes.saturating_add(child_bytes);
            if !child_removed {
                remaining_entries += 1;
            }
        } else if file_type.is_file() {
            match prune_ttl_file_entry(&entry, &path, cutoff)? {
                TtlFilePruneOutcome::Kept => remaining_entries += 1,
                TtlFilePruneOutcome::AlreadyGone => {}
                TtlFilePruneOutcome::Removed(bytes) => {
                    removed_files += 1;
                    reclaimed_bytes = reclaimed_bytes.saturating_add(bytes);
                }
            }
        } else {
            remaining_entries += 1;
        }
    }

    let removed_self = if remove_if_empty && remaining_entries == 0 {
        match std::fs::remove_dir(dir) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => false,
            Err(error) => return Err(error),
        }
    } else {
        false
    };
    Ok((removed_files, reclaimed_bytes, removed_self))
}

// runtime-guard: allow-blocking(spawn_blocking-non-image-ttl-pruner)
fn prune_ttl_file_entry(
    entry: &std::fs::DirEntry,
    path: &Path,
    cutoff: SystemTime,
) -> std::io::Result<TtlFilePruneOutcome> {
    if is_temp_cache_file(path) {
        return Ok(TtlFilePruneOutcome::Kept);
    }
    let metadata = match entry.metadata() {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(TtlFilePruneOutcome::AlreadyGone);
        }
        Err(error) => return Err(error),
    };
    if metadata.modified()? >= cutoff {
        return Ok(TtlFilePruneOutcome::Kept);
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(TtlFilePruneOutcome::Removed(metadata.len())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(TtlFilePruneOutcome::AlreadyGone)
        }
        Err(error) => Err(error),
    }
}

/// Removes orphaned `<version_id>` subdirectories under
/// `cache/{subtitles,attachments,chapters,bif}` whose IDs are absent from
/// `live_version_ids` and whose subtree has no modifications within `grace`.
// runtime-guard: allow-blocking(spawn_blocking-orphaned-version-cache-pruner)
pub(crate) fn prune_orphaned_version_caches(
    cache_dir: &Path,
    live_version_ids: &HashSet<i64>,
    grace: Duration,
) -> std::io::Result<(usize, u64)> {
    let Some(cutoff) = SystemTime::now().checked_sub(grace) else {
        return Ok((0, 0));
    };
    let mut removed_dirs = 0usize;
    let mut reclaimed_bytes = 0u64;
    for subdir in ["subtitles", "attachments", "chapters", "bif"] {
        let root = cache_dir.join(subdir);
        let (dirs, bytes) = prune_orphaned_version_root(&root, live_version_ids, cutoff)?;
        removed_dirs = removed_dirs.saturating_add(dirs);
        reclaimed_bytes = reclaimed_bytes.saturating_add(bytes);
    }
    Ok((removed_dirs, reclaimed_bytes))
}

// runtime-guard: allow-blocking(spawn_blocking-orphaned-version-cache-pruner)
fn prune_orphaned_version_root(
    root: &Path,
    live_version_ids: &HashSet<i64>,
    cutoff: SystemTime,
) -> std::io::Result<(usize, u64)> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(error) => return Err(error),
    };
    let mut removed_dirs = 0usize;
    let mut reclaimed_bytes = 0u64;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if let Some(dir_bytes) = try_prune_orphaned_version_dir(&entry, live_version_ids, cutoff)? {
            removed_dirs += 1;
            reclaimed_bytes = reclaimed_bytes.saturating_add(dir_bytes);
        }
    }
    Ok((removed_dirs, reclaimed_bytes))
}

// runtime-guard: allow-blocking(spawn_blocking-orphaned-version-cache-pruner)
fn try_prune_orphaned_version_dir(
    entry: &std::fs::DirEntry,
    live_version_ids: &HashSet<i64>,
    cutoff: SystemTime,
) -> std::io::Result<Option<u64>> {
    let file_type = match entry.file_type() {
        Ok(ft) => ft,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !file_type.is_dir() {
        return Ok(None);
    }
    let Some(version_id) = entry
        .file_name()
        .to_str()
        .and_then(|name| name.parse::<i64>().ok())
    else {
        return Ok(None);
    };
    if live_version_ids.contains(&version_id) {
        return Ok(None);
    }
    let path = entry.path();
    let Some((latest_mtime, dir_bytes)) = inspect_tree_mtime_and_bytes(&path)? else {
        return Ok(None);
    };
    if latest_mtime >= cutoff {
        return Ok(None);
    }
    match std::fs::remove_dir_all(&path) {
        Ok(()) => Ok(Some(dir_bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

// runtime-guard: allow-blocking(spawn_blocking-orphaned-version-cache-pruner)
fn inspect_tree_mtime_and_bytes(dir: &Path) -> std::io::Result<Option<(SystemTime, u64)>> {
    let root_meta = match std::fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut latest_mtime = root_meta.modified()?;
    let mut total_bytes = 0u64;
    let mut stack = vec![dir.to_path_buf()];

    while let Some(current) = stack.pop() {
        scan_dir_mtime_and_bytes(&current, &mut stack, &mut latest_mtime, &mut total_bytes)?;
    }
    Ok(Some((latest_mtime, total_bytes)))
}

// runtime-guard: allow-blocking(spawn_blocking-orphaned-version-cache-pruner)
fn scan_dir_mtime_and_bytes(
    current: &Path,
    stack: &mut Vec<PathBuf>,
    latest_mtime: &mut SystemTime,
    total_bytes: &mut u64,
) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(current) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let modified = meta.modified()?;
        if modified > *latest_mtime {
            *latest_mtime = modified;
        }
        if meta.is_dir() {
            stack.push(entry.path());
        } else if meta.is_file() {
            *total_bytes = total_bytes.saturating_add(meta.len());
        }
    }
    Ok(())
}

/// Reconcile physical artwork with database ownership once per day. A grace
/// period prevents the maintenance pass from racing an image that has been
/// published but whose owner row has not committed yet.
pub(crate) fn start_orphaned_image_cache_retention_worker(
    pool: emby_db::PgPool,
    cache_dir: PathBuf,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = maintenance_interval(
            ORPHANED_IMAGE_CACHE_INITIAL_DELAY,
            Duration::from_secs(24 * 60 * 60),
        );
        while next_maintenance_tick(&mut interval, &mut shutdown_rx).await {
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
fn normalize_referenced_image_paths(
    referenced: &HashSet<PathBuf>,
    raw_images_dir: &Path,
    canonical_images_dir: &Path,
    raw_import_dir: &Path,
    canonical_import_dir: &Path,
) -> HashSet<PathBuf> {
    let mut normalized = HashSet::with_capacity(referenced.len().saturating_mul(2));
    for ref_path in referenced {
        normalized.insert(ref_path.clone());
        if canonical_images_dir != raw_images_dir
            && let Ok(relative) = ref_path.strip_prefix(raw_images_dir)
        {
            normalized.insert(canonical_images_dir.join(relative));
            continue;
        }
        if canonical_import_dir != raw_import_dir
            && let Ok(relative) = ref_path.strip_prefix(raw_import_dir)
        {
            normalized.insert(canonical_import_dir.join(relative));
            continue;
        }
        if !ref_path.starts_with(canonical_images_dir)
            && !ref_path.starts_with(canonical_import_dir)
            && let Ok(canonical_ref) = std::fs::canonicalize(ref_path)
        {
            normalized.insert(canonical_ref);
        }
    }
    normalized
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
    let raw_images_dir = cache_dir.join("images");
    let images_dir =
        std::fs::canonicalize(&raw_images_dir).unwrap_or_else(|_| raw_images_dir.clone());
    let raw_import_dir = cache_dir.join("emby-import-images");
    let import_dir =
        std::fs::canonicalize(&raw_import_dir).unwrap_or_else(|_| raw_import_dir.clone());
    let rendered_dir = images_dir.join("rendered");
    let normalized_referenced = normalize_referenced_image_paths(
        referenced,
        &raw_images_dir,
        &images_dir,
        &raw_import_dir,
        &import_dir,
    );

    let mut pending = Vec::new();
    // Legacy root files and every managed subdirectory are eligible. This
    // avoids traversing unrelated cache areas such as chapters/transcodes.
    match std::fs::read_dir(&images_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                let ft = match entry.file_type() {
                    Ok(ft) => ft,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                let path = entry.path();
                if ft.is_dir() {
                    if path != rendered_dir {
                        pending.push(path);
                    }
                } else if ft.is_file() {
                    pending.push(path);
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    pending.push(import_dir);
    let mut removed = 0;
    let mut bytes = 0_u64;
    while let Some(directory) = pending.pop() {
        let dir_meta = match std::fs::symlink_metadata(&directory) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if dir_meta.is_file() {
            if normalized_referenced.contains(&directory) {
                continue;
            }
            let modified = match dir_meta.modified() {
                Ok(m) => m,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if modified < cutoff {
                match std::fs::remove_file(&directory) {
                    Ok(()) => {
                        removed += 1;
                        bytes = bytes.saturating_add(dir_meta.len());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            continue;
        }
        if !dir_meta.is_dir() {
            continue;
        }
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let path = entry.path();
            let file_type = match entry.file_type() {
                Ok(ft) => ft,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if file_type.is_dir() {
                if path != rendered_dir {
                    pending.push(path);
                }
                continue;
            }
            if !file_type.is_file()
                || normalized_referenced.contains(&path)
                || path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with('.') && name.ends_with(".tmp"))
            {
                continue;
            }
            let metadata = match entry.metadata() {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let modified = match metadata.modified() {
                Ok(m) => m,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if modified >= cutoff {
                continue;
            }
            match std::fs::remove_file(&path) {
                Ok(()) => {
                    removed += 1;
                    bytes = bytes.saturating_add(metadata.len());
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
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
                        pending.insert(update.session_id.clone(), update);
                        if was_empty {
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

pub(crate) fn broadcast_library_changed(
    state: &AppState,
    added: &[String],
    removed: &[String],
    updated: &[String],
    folders: &[String],
) {
    state.broadcast_ws(WsMessage {
        message_type: "LibraryChanged".into(),
        data: serde_json::json!({
            "ItemsAdded": added,
            "ItemsRemoved": removed,
            "ItemsUpdated": updated,
            "FoldersAddedTo": folders,
            "FoldersRemovedFrom": [],
            "IsEmpty": false,
        }),
        message_id: uuid::Uuid::new_v4().to_string(),
    });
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

pub(crate) fn record_deleted_media_event(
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
                    _ = wait_for_shutdown(&mut shutdown_rx) => break,
                    event = rx.recv() => match event {
                        Some(event) => record_deleted_media_event(&mut pending, event),
                        None => return,
                    }
                }
                continue;
            }
            tokio::select! {
                _ = wait_for_shutdown(&mut shutdown_rx) => break,
                received = tokio::time::timeout(DELETED_MEDIA_REFRESH_INTERVAL, rx.recv()) => {
                    match received {
                        Ok(Some(event)) => record_deleted_media_event(&mut pending, event),
                        Ok(None) => {
                            flush_deleted_media_events(&state, &mut pending).await;
                            return;
                        }
                        Err(_) => flush_deleted_media_events(&state, &mut pending).await,
                    }
                }
            }
        }
        while let Ok(event) = rx.try_recv() {
            record_deleted_media_event(&mut pending, event);
        }
        flush_deleted_media_events(&state, &mut pending).await;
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
        let removed = library_changed_item_ids(&batch.item_ids, batch.change_count);
        broadcast_library_changed(state, &[], &removed, &[], &folder_ids);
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
            state
                .invalidate_users_media_read_cache(&affected_users)
                .await;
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

/// Runs persisted ScheduledTaskService entries with interval, daily, weekly,
/// or startup triggers. Actual work still goes through the same serialized
/// scanner and marker paths used by the rest of the server, so a scheduled
/// scan cannot race a watcher scan.
pub(crate) fn start_scheduled_task_runner(
    state: AppState,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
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

            if let Err(error) =
                emby_db::repo::tasks::dispatch_due_tasks(&state, &mut shutdown_rx).await
            {
                warn!("Cannot dispatch due scheduled tasks: {error}");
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

    fn set_file_mtime(path: &Path, time: SystemTime) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    fn set_tree_mtime(dir: &Path, time: SystemTime) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                set_tree_mtime(&path, time);
            } else {
                set_file_mtime(&path, time);
            }
        }
        std::fs::File::open(dir)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    #[test]
    fn prune_non_image_ttl_cache_deletes_expired_and_prunes_empty_subdirs() {
        let cache_dir = cache_test_path("non-image-ttl");
        let subtitles = cache_dir.join("subtitles");
        let attachments = cache_dir.join("attachments");
        let chapters = cache_dir.join("chapters");
        let old_time = SystemTime::now() - Duration::from_secs(40 * 86_400);

        let mixed_dir = subtitles.join("10");
        let emptied_sub_dir = subtitles.join("11");
        let tmp_dir = subtitles.join("12");
        let nested_att_dir = attachments.join("20").join("nested");
        let chapter_dir = chapters.join("30");

        for dir in [
            &mixed_dir,
            &emptied_sub_dir,
            &tmp_dir,
            &nested_att_dir,
            &chapter_dir,
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }

        let expired_mixed = mixed_dir.join("expired.vtt");
        let fresh_mixed = mixed_dir.join("fresh.vtt");
        let expired_emptied = emptied_sub_dir.join("expired.srt");
        let expired_tmp = tmp_dir.join(".embedded-1-inflight.tmp");
        let expired_attachment = nested_att_dir.join("3_font.ttf");
        let unrelated_chapter = chapter_dir.join("chapter_0000.jpg");

        std::fs::write(&expired_mixed, b"1234").unwrap();
        std::fs::write(&fresh_mixed, b"fresh").unwrap();
        std::fs::write(&expired_emptied, b"12345").unwrap();
        std::fs::write(&expired_tmp, b"tmp-data").unwrap();
        std::fs::write(&expired_attachment, b"123456").unwrap();
        std::fs::write(&unrelated_chapter, b"chapter").unwrap();

        for path in [
            &expired_mixed,
            &expired_emptied,
            &expired_tmp,
            &expired_attachment,
            &unrelated_chapter,
        ] {
            set_file_mtime(path, old_time);
        }

        let (removed_files, reclaimed_bytes) =
            prune_non_image_ttl_cache(&cache_dir, NON_IMAGE_CACHE_RETENTION_DAYS).unwrap();

        assert_eq!(removed_files, 3);
        assert_eq!(reclaimed_bytes, 4 + 5 + 6);
        assert!(!expired_mixed.exists());
        assert!(fresh_mixed.exists());
        assert!(!emptied_sub_dir.exists());
        assert!(expired_tmp.exists());
        assert!(tmp_dir.exists());
        assert!(!attachments.join("20").exists());
        assert!(subtitles.exists());
        assert!(attachments.exists());
        assert!(unrelated_chapter.exists());

        std::fs::remove_dir_all(&cache_dir).unwrap();
    }

    #[test]
    fn prune_orphaned_version_caches_respects_live_ids_grace_and_numeric_names() {
        let cache_dir = cache_test_path("orphaned-versions");
        let old_time = SystemTime::now() - Duration::from_secs(48 * 3_600);
        let live_ids = HashSet::from([100_i64]);

        // Live version 100 across all 4 roots (old mtime, must be kept).
        let live_paths = [
            cache_dir.join("subtitles/100/sub.vtt"),
            cache_dir.join("attachments/100/font.ttf"),
            cache_dir.join("chapters/100/chapter_0000.jpg"),
            cache_dir.join("bif/100/320/index.bif"),
        ];
        for path in &live_paths {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"live").unwrap();
        }
        for root in ["subtitles", "attachments", "chapters", "bif"] {
            set_tree_mtime(&cache_dir.join(root).join("100"), old_time);
        }

        // Old orphaned version 200 across all 4 roots (must be removed).
        let orphan_old_entries = [
            (cache_dir.join("subtitles/200/sub.vtt"), b"1234".as_slice()),
            (
                cache_dir.join("attachments/200/font.ttf"),
                b"12345".as_slice(),
            ),
            (
                cache_dir.join("chapters/200/chapter_0000.jpg"),
                b"123456".as_slice(),
            ),
            (
                cache_dir.join("bif/200/320/index.bif"),
                b"1234567".as_slice(),
            ),
        ];
        for (path, data) in &orphan_old_entries {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, data).unwrap();
        }
        for root in ["subtitles", "attachments", "chapters", "bif"] {
            set_tree_mtime(&cache_dir.join(root).join("200"), old_time);
        }

        // Recent orphaned version 300 within 24h grace (must be kept).
        let recent_orphan = cache_dir.join("subtitles/300/sub.vtt");
        std::fs::create_dir_all(recent_orphan.parent().unwrap()).unwrap();
        std::fs::write(&recent_orphan, b"recent").unwrap();

        // Orphaned version 301 whose directory mtime is old but has a freshly
        // modified child file (must be kept so active writes are never raced).
        let active_write_dir = cache_dir.join("chapters/301");
        let active_write_file = active_write_dir.join("chapter_0001.jpg");
        std::fs::create_dir_all(&active_write_dir).unwrap();
        std::fs::write(&active_write_file, b"writing").unwrap();
        set_tree_mtime(&active_write_dir, old_time);
        set_file_mtime(&active_write_file, SystemTime::now());

        // Non-numeric directory name with old mtime (must be ignored).
        let non_numeric_dir = cache_dir.join("subtitles/notes");
        std::fs::create_dir_all(&non_numeric_dir).unwrap();
        std::fs::write(non_numeric_dir.join("readme.txt"), b"keep").unwrap();
        set_tree_mtime(&non_numeric_dir, old_time);

        let (removed_dirs, reclaimed_bytes) =
            prune_orphaned_version_caches(&cache_dir, &live_ids, ORPHANED_VERSION_CACHE_GRACE)
                .unwrap();

        assert_eq!(removed_dirs, 4);
        assert_eq!(reclaimed_bytes, 4 + 5 + 6 + 7);
        for root in ["subtitles", "attachments", "chapters", "bif"] {
            assert!(cache_dir.join(root).join("100").exists());
            assert!(!cache_dir.join(root).join("200").exists());
        }
        assert!(recent_orphan.exists());
        assert!(active_write_file.exists());
        assert!(non_numeric_dir.exists());

        std::fs::remove_dir_all(&cache_dir).unwrap();
    }

    #[test]
    fn resolve_activity_log_retention_days_handles_defaults_zero_and_fail_closed() {
        assert_eq!(
            resolve_activity_log_retention_days(Ok::<Option<String>, &str>(None)),
            Some(365)
        );
        assert_eq!(
            resolve_activity_log_retention_days(Ok::<Option<String>, &str>(Some("0".into()))),
            Some(0)
        );
        assert_eq!(
            resolve_activity_log_retention_days(Ok::<Option<String>, &str>(Some(" 180 ".into()))),
            Some(180)
        );
        assert_eq!(
            resolve_activity_log_retention_days(Ok::<Option<String>, &str>(Some("-7".into()))),
            None
        );
        assert_eq!(
            resolve_activity_log_retention_days(Ok::<Option<String>, &str>(Some(
                "not-a-number".into()
            ))),
            None
        );
        assert_eq!(
            resolve_activity_log_retention_days(Ok::<Option<String>, &str>(Some(String::new()))),
            None
        );
        assert_eq!(
            resolve_activity_log_retention_days(Err("database unavailable")),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn prune_orphaned_image_cache_preserves_referenced_files_across_symlinked_cache_dir() {
        let base = cache_test_path("symlink-image-prune");
        let real_cache = base.join("real_cache");
        let real_blobs = real_cache.join("images").join("blobs").join("bb");
        std::fs::create_dir_all(&real_blobs).unwrap();

        let linked_cache = base.join("linked_cache");
        std::os::unix::fs::symlink(&real_cache, &linked_cache).unwrap();

        let keep_via_canonical = real_blobs.join("keep_canonical.jpg");
        let keep_via_symlink = linked_cache
            .join("images")
            .join("blobs")
            .join("bb")
            .join("keep_symlink.jpg");
        let orphan = real_blobs.join("orphan.jpg");
        std::fs::write(&keep_via_canonical, b"canon").unwrap();
        std::fs::write(&keep_via_symlink, b"link").unwrap();
        std::fs::write(&orphan, b"delete").unwrap();

        let referenced = HashSet::from([
            std::fs::canonicalize(&keep_via_canonical).unwrap(),
            keep_via_symlink.clone(),
            real_blobs.join("already_vanished.jpg"),
        ]);
        let (removed, reclaimed) =
            prune_orphaned_image_cache(&linked_cache, &referenced, Duration::ZERO).unwrap();

        assert_eq!((removed, reclaimed), (1, 6));
        assert!(keep_via_canonical.exists());
        assert!(keep_via_symlink.exists());
        assert!(!orphan.exists());

        std::fs::remove_dir_all(&base).unwrap();
    }
}
