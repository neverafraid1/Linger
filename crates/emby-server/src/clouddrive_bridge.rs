//! Bridges CloudDrive2 `PushMessage` file-system changes into Linlang's
//! `fs_event_tx` scanner pipeline without triggering accidental cloud full scans.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use emby_clouddrive::{CloudDriveService, CloudFsChange, CloudFsChangeKind};
use emby_core::state::{AppState, FsEvent, FsEventKind};
use emby_db::models::LibraryRow;
use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};

use crate::mount_guard::configured_library_root_paths;
use crate::scanner_service::{SharedMountProtection, probe_with_backoff};
use crate::workers::wait_for_shutdown;

pub(crate) const DIRECTORY_DELETE_DIRECT_LIMIT: usize = 200;
const PREFETCH_SWEEP_INTERVAL: Duration = Duration::from_secs(300);
const BRIDGE_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const MAX_BRIDGE_RETRY_EVENTS: usize = 128;
const MAX_BRIDGE_RETRY_ATTEMPTS: u8 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FileDeleteAction {
    DeleteMedia(PathBuf),
    RefreshParent(PathBuf),
    Ignore,
}

struct RetryChange {
    change: CloudFsChange,
    attempts: u8,
    retry_at: Instant,
}

pub(crate) fn should_ingest_created_file(path: &Path) -> bool {
    emby_scanner::formats::is_media_file(path)
        || emby_scanner::formats::is_nfo_file(path)
        || emby_scanner::formats::is_subtitle_file(path)
        || emby_scanner::formats::is_image_file(path)
}

/// Normalize a CD2 `Create` / `Rename` destination for a specific library's roots:
/// - Plain directory `Create` is ignored (empty folder; child files emit their own events).
/// - Directory `Rename` destination is scanned directly (moving a populated folder emits
///   only one directory-level rename event).
/// - File created directly inside a library root keeps its **file path** so the
///   scanner runs a shallow (non-recursive) directory scan instead of walking the
///   entire library recursively.
/// - File created inside a nested subdirectory collapses onto its parent directory
///   so bursts of files (mkv + nfo + srt + jpg) coalesce onto one debounce key.
pub(crate) fn create_event_target_path_for_roots(
    path: &Path,
    is_directory: bool,
    is_rename_destination: bool,
    library_roots: &[PathBuf],
) -> Option<PathBuf> {
    if is_directory {
        return is_rename_destination.then(|| path.to_path_buf());
    }
    if !should_ingest_created_file(path) {
        return None;
    }
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Some(path.to_path_buf());
    };
    if library_roots.iter().any(|root| root == parent) {
        return Some(path.to_path_buf());
    }
    Some(parent.to_path_buf())
}

pub(crate) fn plan_file_delete_action(path: &Path) -> FileDeleteAction {
    if emby_scanner::formats::is_media_file(path) {
        return FileDeleteAction::DeleteMedia(path.to_path_buf());
    }
    if (emby_scanner::formats::is_nfo_file(path)
        || emby_scanner::formats::is_subtitle_file(path)
        || emby_scanner::formats::is_image_file(path))
        && let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
    {
        return FileDeleteAction::RefreshParent(parent.to_path_buf());
    }
    FileDeleteAction::Ignore
}

pub(crate) fn matching_libraries<'a>(
    libraries: &'a [LibraryRow],
    server_path: &Path,
) -> Vec<&'a LibraryRow> {
    let mut matched: Vec<&LibraryRow> = libraries
        .iter()
        .filter(|library| {
            configured_library_root_paths(&library.paths)
                .iter()
                .any(|root| server_path.starts_with(root))
        })
        .collect();
    matched.sort_by_key(|lib| lib.id);
    matched.dedup_by_key(|lib| lib.id);
    matched
}

#[cfg(test)]
pub(crate) fn matching_library_ids(libraries: &[LibraryRow], server_path: &Path) -> Vec<i64> {
    matching_libraries(libraries, server_path)
        .into_iter()
        .map(|lib| lib.id)
        .collect()
}

/// Plan the `FsEvent`s emitted for a CloudDrive2 `Rename` change across libraries.
/// Same-library renames preserve atomic `FsEventKind::Renamed { from }` semantics
/// so version IDs, watch progress, favorites, playlists, and collections are
/// retained in-place; cross-library or outside-to-inside moves split cleanly.
pub(crate) fn plan_rename_events(
    libraries: &[LibraryRow],
    old_path: &Path,
    new_path: &Path,
    is_directory: bool,
) -> Vec<FsEvent> {
    let old_libs = matching_libraries(libraries, old_path);
    let new_libs = matching_libraries(libraries, new_path);
    let old_ids: HashSet<i64> = old_libs.iter().map(|lib| lib.id).collect();
    let new_ids: HashSet<i64> = new_libs.iter().map(|lib| lib.id).collect();

    let mut events = Vec::new();

    // 1. Same-library renames -> atomic `FsEventKind::Renamed { from }` when
    //    both endpoints stay directories or both stay media/sidecar files.
    //    Media <-> non-media renames must split so old media entries are deleted
    //    instead of becoming permanent ghost rows in PostgreSQL.
    for lib in &new_libs {
        if old_ids.contains(&lib.id) {
            if is_directory {
                events.push(FsEvent {
                    library_id: Some(lib.id),
                    path: new_path.to_path_buf(),
                    kind: FsEventKind::Renamed {
                        from: old_path.to_path_buf(),
                    },
                });
                continue;
            }
            let old_is_media = emby_scanner::formats::is_media_file(old_path);
            let new_is_media = emby_scanner::formats::is_media_file(new_path);
            if old_is_media && new_is_media {
                events.push(FsEvent {
                    library_id: Some(lib.id),
                    path: new_path.to_path_buf(),
                    kind: FsEventKind::Renamed {
                        from: old_path.to_path_buf(),
                    },
                });
            } else if old_is_media {
                events.push(FsEvent {
                    library_id: Some(lib.id),
                    path: old_path.to_path_buf(),
                    kind: FsEventKind::Deleted,
                });
                let roots = configured_library_root_paths(&lib.paths);
                if let Some(target) =
                    create_event_target_path_for_roots(new_path, false, true, &roots)
                {
                    events.push(FsEvent {
                        library_id: Some(lib.id),
                        path: target,
                        kind: FsEventKind::Created,
                    });
                }
            } else if new_is_media {
                if let FileDeleteAction::RefreshParent(parent_dir) =
                    plan_file_delete_action(old_path)
                {
                    events.push(FsEvent {
                        library_id: Some(lib.id),
                        path: parent_dir,
                        kind: FsEventKind::Modified,
                    });
                }
                let roots = configured_library_root_paths(&lib.paths);
                if let Some(target) =
                    create_event_target_path_for_roots(new_path, false, true, &roots)
                {
                    events.push(FsEvent {
                        library_id: Some(lib.id),
                        path: target,
                        kind: FsEventKind::Created,
                    });
                }
            } else if should_ingest_created_file(old_path) || should_ingest_created_file(new_path) {
                events.push(FsEvent {
                    library_id: Some(lib.id),
                    path: new_path.to_path_buf(),
                    kind: FsEventKind::Renamed {
                        from: old_path.to_path_buf(),
                    },
                });
            }
        }
    }

    // 2. Libraries that lost the path (cross-library move out or move outside library)
    for lib in &old_libs {
        if !new_ids.contains(&lib.id) {
            if is_directory {
                events.push(FsEvent {
                    library_id: Some(lib.id),
                    path: old_path.to_path_buf(),
                    kind: FsEventKind::Deleted,
                });
            } else {
                match plan_file_delete_action(old_path) {
                    FileDeleteAction::DeleteMedia(media_path) => {
                        events.push(FsEvent {
                            library_id: Some(lib.id),
                            path: media_path,
                            kind: FsEventKind::Deleted,
                        });
                    }
                    FileDeleteAction::RefreshParent(parent_dir) => {
                        events.push(FsEvent {
                            library_id: Some(lib.id),
                            path: parent_dir,
                            kind: FsEventKind::Modified,
                        });
                    }
                    FileDeleteAction::Ignore => {}
                }
            }
        }
    }

    // 3. Libraries that gained the path (staging -> library archive or cross-library move in)
    for lib in &new_libs {
        if !old_ids.contains(&lib.id) {
            let roots = configured_library_root_paths(&lib.paths);
            if let Some(target) =
                create_event_target_path_for_roots(new_path, is_directory, true, &roots)
            {
                events.push(FsEvent {
                    library_id: Some(lib.id),
                    path: target,
                    kind: FsEventKind::Created,
                });
            }
        }
    }

    events
}

pub(crate) fn start_clouddrive_bridge(
    app_state: AppState,
    service: Arc<CloudDriveService>,
    protection: SharedMountProtection,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let (change_tx, mut change_rx) = mpsc::channel::<CloudFsChange>(512);
    let monitor_handle = service.start_monitor(change_tx, shutdown_rx.clone());
    let service_for_sweep = Arc::clone(&service);

    tokio::spawn(async move {
        let mut sweep_interval = tokio::time::interval(PREFETCH_SWEEP_INTERVAL);
        sweep_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        sweep_interval.tick().await;

        let mut retry_interval = tokio::time::interval(BRIDGE_RETRY_INTERVAL);
        retry_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        retry_interval.tick().await;

        let mut retries: VecDeque<RetryChange> = VecDeque::new();

        loop {
            tokio::select! {
                _ = wait_for_shutdown(&mut shutdown_rx) => break,
                _ = sweep_interval.tick() => {
                    service_for_sweep.sweep_stale_prefetch_sessions().await;
                }
                _ = retry_interval.tick(), if !retries.is_empty() => {
                    drain_due_retries(&app_state, &mut retries, &protection).await;
                }
                maybe_change = change_rx.recv() => {
                    match maybe_change {
                        Some(change) => {
                            if let Err(error) = dispatch_cloud_change(&app_state, &change, &protection).await {
                                warn!(%error, "Failed dispatching CloudDrive2 change; queuing bounded retry");
                                enqueue_retry(&mut retries, change, 1);
                            }
                        }
                        None => break,
                    }
                }
            }
        }
        let _ = monitor_handle.await;
    })
}

fn enqueue_retry(retries: &mut VecDeque<RetryChange>, change: CloudFsChange, attempts: u8) {
    if attempts > MAX_BRIDGE_RETRY_ATTEMPTS {
        warn!("Dropping CloudDrive2 change after {MAX_BRIDGE_RETRY_ATTEMPTS} failed DB retries");
        return;
    }
    if retries.len() >= MAX_BRIDGE_RETRY_EVENTS {
        retries.pop_front();
    }
    let delay = BRIDGE_RETRY_INTERVAL.saturating_mul(u32::from(attempts));
    retries.push_back(RetryChange {
        change,
        attempts,
        retry_at: Instant::now() + delay,
    });
}

async fn drain_due_retries(
    state: &AppState,
    retries: &mut VecDeque<RetryChange>,
    protection: &SharedMountProtection,
) {
    let now = Instant::now();
    let mut deferred = VecDeque::new();
    while let Some(item) = retries.pop_front() {
        if item.retry_at > now {
            deferred.push_back(item);
            continue;
        }
        if let Err(error) = dispatch_cloud_change(state, &item.change, protection).await {
            warn!(
                attempt = item.attempts,
                %error,
                "Retrying CloudDrive2 change dispatch failed"
            );
            enqueue_retry(&mut deferred, item.change, item.attempts.saturating_add(1));
        }
    }
    *retries = deferred;
}

async fn dispatch_cloud_change(
    state: &AppState,
    change: &CloudFsChange,
    protection: &SharedMountProtection,
) -> Result<(), emby_core::error::AppError> {
    let libraries = emby_db::repo::libraries::get_all(&state.db).await?;

    match change.kind {
        CloudFsChangeKind::Create => {
            for raw_path in &change.server_paths {
                handle_create(
                    state,
                    &libraries,
                    Path::new(raw_path),
                    change.is_directory,
                    false,
                )
                .await;
            }
        }
        CloudFsChangeKind::Delete => {
            for raw_path in &change.server_paths {
                handle_delete(
                    state,
                    &libraries,
                    Path::new(raw_path),
                    change.is_directory,
                    protection,
                )
                .await;
            }
        }
        CloudFsChangeKind::Rename => {
            // Use explicit per-mount `(old_server, new_server)` pairs so mounts
            // covering both endpoints preserve atomic `FsEventKind::Renamed`,
            // while mounts covering only one endpoint cleanly delete or create
            // without ever cross-pairing unrelated mounts.
            let mut paired_old: HashSet<&str> = HashSet::new();
            let mut paired_new: HashSet<&str> = HashSet::new();
            for (raw_old, raw_new) in &change.rename_pairs {
                paired_old.insert(raw_old.as_str());
                paired_new.insert(raw_new.as_str());
                let old_path = Path::new(raw_old);
                let new_path = Path::new(raw_new);
                for lib in matching_libraries(&libraries, new_path) {
                    state.unmark_recently_deleted_path(lib.id, new_path);
                }
                let events =
                    plan_rename_events(&libraries, old_path, new_path, change.is_directory);
                for event in events {
                    if matches!(event.kind, FsEventKind::Deleted)
                        && let Some(library_id) = event.library_id
                        && !change.is_directory
                        && state.was_recently_deleted_by_app(library_id, &event.path)
                    {
                        continue;
                    }
                    if matches!(event.kind, FsEventKind::Modified)
                        && !cloud_path_exists(&libraries, &event.path, protection).await
                    {
                        continue;
                    }
                    send_fs_event(state, event).await;
                }
            }
            for raw_path in &change.server_paths {
                if !paired_old.contains(raw_path.as_str()) {
                    handle_delete(
                        state,
                        &libraries,
                        Path::new(raw_path),
                        change.is_directory,
                        protection,
                    )
                    .await;
                }
            }
            for raw_path in &change.new_server_paths {
                if !paired_new.contains(raw_path.as_str()) {
                    handle_create(
                        state,
                        &libraries,
                        Path::new(raw_path),
                        change.is_directory,
                        true,
                    )
                    .await;
                }
            }
        }
    }
    Ok(())
}

async fn handle_create(
    state: &AppState,
    libraries: &[LibraryRow],
    path: &Path,
    is_directory: bool,
    is_rename_destination: bool,
) {
    for lib in matching_libraries(libraries, path) {
        // Recreating a path clears any prior app-delete echo suppression for this library.
        state.unmark_recently_deleted_path(lib.id, path);
        let roots = configured_library_root_paths(&lib.paths);
        let Some(target) =
            create_event_target_path_for_roots(path, is_directory, is_rename_destination, &roots)
        else {
            continue;
        };
        send_fs_event(
            state,
            FsEvent {
                library_id: Some(lib.id),
                path: target,
                kind: FsEventKind::Created,
            },
        )
        .await;
    }
}

async fn cloud_path_exists(
    libraries: &[LibraryRow],
    path: &Path,
    protection: &SharedMountProtection,
) -> bool {
    let Some(root) = libraries
        .iter()
        .flat_map(|library| configured_library_root_paths(&library.paths))
        .filter(|root| path.starts_with(root))
        .max_by_key(|root| root.components().count())
    else {
        return false;
    };
    probe_with_backoff(
        protection,
        &root,
        path,
        crate::mount_guard::probe_path_exists(path),
    )
    .await
    .unwrap_or(false)
}

async fn handle_delete(
    state: &AppState,
    libraries: &[LibraryRow],
    path: &Path,
    is_directory: bool,
    protection: &SharedMountProtection,
) {
    let matched = matching_libraries(libraries, path);
    if matched.is_empty() {
        return;
    }

    if is_directory {
        // Forward a single directory `Deleted` event to the scanner service so
        // CD2 and native watchers share ONE unified, delete-ratio-protected
        // directory deletion pipeline.
        for lib in matched {
            send_fs_event(
                state,
                FsEvent {
                    library_id: Some(lib.id),
                    path: path.to_path_buf(),
                    kind: FsEventKind::Deleted,
                },
            )
            .await;
        }
        return;
    }

    match plan_file_delete_action(path) {
        FileDeleteAction::DeleteMedia(media_path) => {
            for lib in matched {
                if state.was_recently_deleted_by_app(lib.id, &media_path) {
                    debug!(
                        library_id = %lib.id,
                        path = %media_path.display(),
                        "Silently ignoring CloudDrive2 delete echo for app-deleted file"
                    );
                    continue;
                }
                send_fs_event(
                    state,
                    FsEvent {
                        library_id: Some(lib.id),
                        path: media_path.clone(),
                        kind: FsEventKind::Deleted,
                    },
                )
                .await;
            }
        }
        FileDeleteAction::RefreshParent(parent_dir) => {
            if cloud_path_exists(libraries, &parent_dir, protection).await {
                for lib in matched {
                    let roots = configured_library_root_paths(&lib.paths);
                    let target = if roots.iter().any(|root| root == &parent_dir) {
                        path.to_path_buf()
                    } else {
                        parent_dir.clone()
                    };
                    send_fs_event(
                        state,
                        FsEvent {
                            library_id: Some(lib.id),
                            path: target,
                            kind: FsEventKind::Modified,
                        },
                    )
                    .await;
                }
            }
        }
        FileDeleteAction::Ignore => {}
    }
}

async fn send_fs_event(state: &AppState, event: FsEvent) {
    if let Err(error) = state.fs_event_tx.send(event).await {
        debug!(%error, "Cannot forward CloudDrive2 change to library scanner");
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use serde_json::json;

    use super::*;

    fn test_library(id: i64, paths: serde_json::Value, realtime: bool) -> LibraryRow {
        LibraryRow {
            id,
            name: "cloud".into(),
            r#type: "movies".into(),
            paths,
            options: json!({ "EnableRealtimeMonitor": realtime }),
            created_at: Utc::now(),
            last_scan_at: None,
        }
    }

    #[test]
    fn matching_library_ids_ignores_realtime_monitor_flag_and_enforces_boundaries() {
        let movies = 10;
        let tv = 11;
        let libs = vec![
            test_library(movies, json!(["/media/115/Movies"]), false),
            test_library(tv, json!(["/media/115/TV"]), false),
        ];

        assert_eq!(
            matching_library_ids(
                &libs,
                Path::new("/media/115/Movies/Inception/Inception.mkv")
            ),
            vec![movies]
        );
        assert!(matching_library_ids(&libs, Path::new("/media/115/Movies2/a.mkv")).is_empty());
    }

    #[test]
    fn file_create_and_delete_classification_never_triggers_full_scan_for_junk() {
        assert!(should_ingest_created_file(Path::new("/m/a.mkv")));
        assert!(should_ingest_created_file(Path::new("/m/a.nfo")));
        assert!(should_ingest_created_file(Path::new("/m/a.srt")));
        assert!(should_ingest_created_file(Path::new("/m/poster.jpg")));
        assert!(!should_ingest_created_file(Path::new("/m/a.mkv.tmp")));
        assert!(!should_ingest_created_file(Path::new("/m/.DS_Store")));

        assert_eq!(
            plan_file_delete_action(Path::new("/m/a.mkv")),
            FileDeleteAction::DeleteMedia(PathBuf::from("/m/a.mkv"))
        );
        assert_eq!(
            plan_file_delete_action(Path::new("/m/sub/a.nfo")),
            FileDeleteAction::RefreshParent(PathBuf::from("/m/sub"))
        );
        assert_eq!(
            plan_file_delete_action(Path::new("/m/sub/a.tmp")),
            FileDeleteAction::Ignore
        );
    }

    #[test]
    fn create_event_target_keeps_root_files_distinct_from_library_root_and_ignores_created_dirs() {
        let roots = vec![PathBuf::from("/media/Movies"), PathBuf::from("/media/TV")];

        // File in subdirectory collapses to its subdirectory.
        assert_eq!(
            create_event_target_path_for_roots(
                Path::new("/media/TV/Show/Season 01/S01E01.mkv"),
                false,
                false,
                &roots,
            ),
            Some(PathBuf::from("/media/TV/Show/Season 01"))
        );
        // File directly inside a library root MUST keep its file path (not collapse to `/media/Movies`)
        // so incremental scan runs a shallow root scan instead of a full recursive library scan!
        assert_eq!(
            create_event_target_path_for_roots(
                Path::new("/media/Movies/LooseMovie.mkv"),
                false,
                false,
                &roots,
            ),
            Some(PathBuf::from("/media/Movies/LooseMovie.mkv"))
        );
        // Junk file ignored.
        assert_eq!(
            create_event_target_path_for_roots(
                Path::new("/media/TV/Show/Season 01/S01E01.tmp"),
                false,
                false,
                &roots,
            ),
            None
        );
        // Empty new directory Create is ignored.
        assert_eq!(
            create_event_target_path_for_roots(
                Path::new("/media/Movies/Inception (2010)"),
                true,
                false,
                &roots,
            ),
            None
        );
        // Directory Rename/Move into library scans the moved directory directly.
        assert_eq!(
            create_event_target_path_for_roots(
                Path::new("/media/Movies/Inception (2010)"),
                true,
                true,
                &roots,
            ),
            Some(PathBuf::from("/media/Movies/Inception (2010)"))
        );
    }

    #[test]
    fn plan_rename_events_preserves_atomic_same_library_rename_and_splits_cross_library() {
        let movies = 10;
        let archive = 11;
        let libs = vec![
            test_library(movies, json!(["/media/Movies"]), false),
            test_library(archive, json!(["/media/Archive"]), false),
        ];

        // Same-library file rename -> atomic FsEventKind::Renamed { from }
        let same_file = plan_rename_events(
            &libs,
            Path::new("/media/Movies/Inception/Old.mkv"),
            Path::new("/media/Movies/Inception/New.mkv"),
            false,
        );
        assert_eq!(same_file.len(), 1);
        assert_eq!(same_file[0].library_id, Some(movies));
        assert_eq!(
            same_file[0].path,
            PathBuf::from("/media/Movies/Inception/New.mkv")
        );
        assert!(matches!(
            &same_file[0].kind,
            FsEventKind::Renamed { from } if from == Path::new("/media/Movies/Inception/Old.mkv")
        ));

        // Same-library directory rename -> atomic FsEventKind::Renamed { from }
        let same_dir = plan_rename_events(
            &libs,
            Path::new("/media/Movies/OldDir"),
            Path::new("/media/Movies/NewDir"),
            true,
        );
        assert_eq!(same_dir.len(), 1);
        assert_eq!(same_dir[0].library_id, Some(movies));
        assert!(matches!(
            &same_dir[0].kind,
            FsEventKind::Renamed { from } if from == Path::new("/media/Movies/OldDir")
        ));

        // Cross-library move -> Delete in old library + Create in new library
        let cross = plan_rename_events(
            &libs,
            Path::new("/media/Movies/ShowA"),
            Path::new("/media/Archive/ShowA"),
            true,
        );
        assert_eq!(cross.len(), 2);
        assert!(cross.iter().any(|e| {
            e.library_id == Some(movies)
                && matches!(e.kind, FsEventKind::Deleted)
                && e.path == Path::new("/media/Movies/ShowA")
        }));
        assert!(cross.iter().any(|e| {
            e.library_id == Some(archive)
                && matches!(e.kind, FsEventKind::Created)
                && e.path == Path::new("/media/Archive/ShowA")
        }));

        // Staging outside library -> library archive -> Create only
        let staging_in = plan_rename_events(
            &libs,
            Path::new("/media/Downloads/ShowB"),
            Path::new("/media/Movies/ShowB"),
            true,
        );
        assert_eq!(staging_in.len(), 1);
        assert_eq!(staging_in[0].library_id, Some(movies));
        assert!(matches!(staging_in[0].kind, FsEventKind::Created));
    }

    #[test]
    fn plan_rename_events_deletes_old_media_when_renamed_to_non_media_in_same_library() {
        let movies = 10;
        let libs = vec![test_library(movies, json!(["/media/Movies"]), false)];

        // Media -> junk (.mkv.bak): must emit Deleted for old media, NOT Renamed.
        let to_bak = plan_rename_events(
            &libs,
            Path::new("/media/Movies/Inception/Inception.mkv"),
            Path::new("/media/Movies/Inception/Inception.mkv.bak"),
            false,
        );
        assert_eq!(to_bak.len(), 1);
        assert_eq!(
            to_bak[0].path,
            PathBuf::from("/media/Movies/Inception/Inception.mkv")
        );
        assert!(
            matches!(to_bak[0].kind, FsEventKind::Deleted),
            "renaming media to .bak must emit Deleted, got {:?}",
            to_bak[0].kind
        );

        // Media -> sidecar (.nfo): must emit Deleted for old media + Created for sidecar parent.
        let to_nfo = plan_rename_events(
            &libs,
            Path::new("/media/Movies/Inception/Inception.mkv"),
            Path::new("/media/Movies/Inception/Inception.nfo"),
            false,
        );
        assert!(to_nfo.iter().any(|e| {
            matches!(e.kind, FsEventKind::Deleted)
                && e.path == Path::new("/media/Movies/Inception/Inception.mkv")
        }));
        assert!(to_nfo.iter().any(|e| {
            matches!(e.kind, FsEventKind::Created) && e.path == Path::new("/media/Movies/Inception")
        }));
    }
}
