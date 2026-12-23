//! Filesystem watcher — detects media library changes in real time.
//!
//! Strategy:
//! 1. Primary: use `notify` crate (inotify on Linux, FSEvents on macOS)
//!    for kernel-level filesystem events.
//! 2. Fallback: periodic polling with inode+mtime comparison for
//!    network filesystems (NFS, SMB) where inotify doesn't work.
//!
//! Events are debounced to avoid triggering multiple scans during
//! batch file operations (e.g., copying a large library).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use emby_core::error::AppResult;
use emby_core::state::{FsEvent, FsEventKind};
use notify::{
    Event as NotifyEvent, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{ModifyKind, RenameMode},
};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

const MAX_POLL_CHANGE_EVENTS: usize = 4096;
/// Guard against a detached or partially degraded FUSE/CD2 mount that appears
/// empty or drops a large fraction of entries without returning an I/O error.
/// When a previously populated root suddenly loses >20% of tracked files,
/// preserve the previous snapshot and defer to the protected full-library scan
/// instead of emitting mass individual `Deleted` events.
const POLL_EMPTY_PROTECT_MIN_ITEMS: usize = 50;
const POLL_MASS_DELETE_MAX_RATIO_PERCENT: usize = 20;

/// Configuration for the filesystem watcher.
#[derive(Debug, Clone)]
pub struct WatcherConfig {
    /// Debounce window in seconds (events within this window are merged)
    pub debounce_secs: u64,
    /// Polling interval for network filesystems (seconds)
    pub poll_interval_secs: u64,
    /// Bounded channel buffer size (prevents memory growth during event storms)
    pub channel_buffer: usize,
}

impl Default for WatcherConfig {
    fn default() -> Self {
        Self {
            debounce_secs: 5,
            poll_interval_secs: 300,
            channel_buffer: 1000,
        }
    }
}

/// Manages filesystem watchers for all registered library paths.
pub struct FsWatcherManager {
    config: WatcherConfig,
    /// Sender for scan trigger events (consumed by the scanner)
    event_tx: mpsc::Sender<FsEvent>,
    /// Active native watchers: library_id → watcher
    watchers: HashMap<Uuid, RecommendedWatcher>,
    /// Polling fallbacks must be aborted when a library is removed or reconfigured.
    polling_tasks: HashMap<Uuid, Vec<tokio::task::JoinHandle<()>>>,
    /// A full refresh marker is queued once per library if the bounded raw
    /// event channel overflows. This preserves correctness without retaining
    /// a task or an event for every changed path.
    overflowed_libraries: Arc<Mutex<HashSet<Uuid>>>,
}

impl FsWatcherManager {
    pub fn new(config: WatcherConfig, event_tx: mpsc::Sender<FsEvent>) -> Self {
        Self {
            config,
            event_tx,
            watchers: HashMap::new(),
            polling_tasks: HashMap::new(),
            overflowed_libraries: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Register a library path for watching.
    /// Falls back to polling if native watching fails (e.g., NFS mount).
    pub fn watch_library(&mut self, library_id: Uuid, paths: &[PathBuf]) {
        self.stop_library_watchers(library_id);
        let tx = self.event_tx.clone();
        let lib_id = library_id;
        let overflowed_libraries = Arc::clone(&self.overflowed_libraries);
        let runtime = tokio::runtime::Handle::current();

        let mut watcher =
            match notify::recommended_watcher(move |res: notify::Result<NotifyEvent>| match res {
                Ok(event) => {
                    for (path, kind) in map_notify_event(&event) {
                        let fs_event = FsEvent {
                            library_id: Some(lib_id),
                            path,
                            kind,
                        };
                        enqueue_event_with_overflow_refresh(
                            &tx,
                            &overflowed_libraries,
                            &runtime,
                            lib_id,
                            fs_event,
                        );
                    }
                }
                Err(e) => {
                    error!("FS watcher error for library {lib_id}: {e}");
                }
            }) {
                Ok(w) => w,
                Err(e) => {
                    warn!(
                        "Cannot create native watcher for library {library_id}: {e}. \
                     Falling back to polling."
                    );
                    self.start_polling(library_id, paths);
                    return;
                }
            };

        let mut registered = false;
        for path in paths {
            if !path.exists() {
                warn!("Library path does not exist: {}", path.display());
                // Keep watching for the mount or directory to appear later.
                // Without this fallback a path missing during startup remains
                // invisible until the server or library configuration changes.
                self.start_polling_path(library_id, path);
                continue;
            }
            match watcher.watch(path, RecursiveMode::Recursive) {
                Ok(_) => {
                    info!("Watching library {library_id} path: {}", path.display());
                    registered = true;
                }
                Err(e) => {
                    warn!(
                        "Cannot watch {} for library {library_id}: {e}. Falling back to polling.",
                        path.display()
                    );
                    self.start_polling_path(library_id, path);
                }
            }
        }

        if registered {
            self.watchers.insert(library_id, watcher);
        }
    }

    /// Async wrapper around [`Self::watch_library`] that offloads recursive OS
    /// watch registration (which walks every subdirectory synchronously under
    /// Linux inotify) onto Tokio's blocking thread pool.
    pub async fn watch_library_async(&mut self, library_id: Uuid, paths: Vec<PathBuf>) {
        self.stop_library_watchers(library_id);
        let tx = self.event_tx.clone();
        let overflowed_libraries = Arc::clone(&self.overflowed_libraries);
        let runtime = tokio::runtime::Handle::current();
        let watch_paths = paths.clone();

        let registration = tokio::task::spawn_blocking(move || {
            let mut watcher = match notify::recommended_watcher(
                move |res: notify::Result<NotifyEvent>| match res {
                    Ok(event) => {
                        for (path, kind) in map_notify_event(&event) {
                            let fs_event = FsEvent {
                                library_id: Some(library_id),
                                path,
                                kind,
                            };
                            enqueue_event_with_overflow_refresh(
                                &tx,
                                &overflowed_libraries,
                                &runtime,
                                library_id,
                                fs_event,
                            );
                        }
                    }
                    Err(e) => {
                        error!("FS watcher error for library {library_id}: {e}");
                    }
                },
            ) {
                Ok(w) => w,
                Err(e) => {
                    warn!(
                        "Cannot create native watcher for library {library_id}: {e}. \
                         Falling back to polling."
                    );
                    return (None, watch_paths);
                }
            };

            let mut registered = false;
            let mut fallback_paths = Vec::new();
            for path in watch_paths {
                if !path.exists() {
                    warn!("Library path does not exist: {}", path.display());
                    fallback_paths.push(path);
                    continue;
                }
                match watcher.watch(&path, RecursiveMode::Recursive) {
                    Ok(_) => {
                        info!("Watching library {library_id} path: {}", path.display());
                        registered = true;
                    }
                    Err(e) => {
                        warn!(
                            "Cannot watch {} for library {library_id}: {e}. Falling back to polling.",
                            path.display()
                        );
                        fallback_paths.push(path);
                    }
                }
            }
            (registered.then_some(watcher), fallback_paths)
        })
        .await;

        match registration {
            Ok((watcher, fallback_paths)) => {
                if let Some(watcher) = watcher {
                    self.watchers.insert(library_id, watcher);
                }
                for path in fallback_paths {
                    self.start_polling_path(library_id, &path);
                }
            }
            Err(error) => {
                warn!(
                    "Blocking watcher setup panicked for library {library_id}: {error}; falling back to polling"
                );
                self.start_polling(library_id, &paths);
            }
        }
    }

    /// Unregister a library's watcher.
    pub fn unwatch_library(&mut self, library_id: Uuid) {
        self.stop_library_watchers(library_id);
        info!("Stopped watching library {library_id}");
    }

    fn stop_library_watchers(&mut self, library_id: Uuid) {
        self.watchers.remove(&library_id);
        if let Ok(mut overflowed_libraries) = self.overflowed_libraries.lock() {
            overflowed_libraries.remove(&library_id);
        }
        if let Some(tasks) = self.polling_tasks.remove(&library_id) {
            for task in tasks {
                task.abort();
            }
        }
    }

    /// Trigger a manual refresh for a specific path.
    /// Used by `POST /Library/Media/Updated` and `POST /Library/Refresh`.
    pub async fn trigger_manual_refresh(
        &self,
        library_id: Option<Uuid>,
        path: PathBuf,
    ) -> Result<(), mpsc::error::SendError<FsEvent>> {
        let event = FsEvent {
            library_id,
            path,
            kind: FsEventKind::ManualRefresh,
        };
        self.event_tx.send(event).await
    }

    /// Start polling mode for a library (all paths).
    fn start_polling(&mut self, library_id: Uuid, paths: &[PathBuf]) {
        for path in paths {
            self.start_polling_path(library_id, path);
        }
    }

    /// Start polling mode for a single path.
    fn start_polling_path(&mut self, library_id: Uuid, path: &Path) {
        if self.config.poll_interval_secs == 0 {
            info!(
                "Polling fallback disabled (FS_WATCHER_POLL_INTERVAL_SECS=0); skipping poll for library {library_id} path {}",
                path.display()
            );
            return;
        }
        let path = path.to_path_buf();
        let tx = self.event_tx.clone();
        let overflowed_libraries = Arc::clone(&self.overflowed_libraries);
        let runtime = tokio::runtime::Handle::current();
        let interval = Duration::from_secs(self.config.poll_interval_secs);

        let task = tokio::spawn(async move {
            info!(
                "Polling library {library_id} path {} every {}s",
                path.display(),
                interval.as_secs()
            );

            let mut known_state: HashMap<PathBuf, FileFingerprint> = HashMap::new();

            // Establish a baseline immediately. Otherwise the first poll reports
            // every existing file as newly created and floods the scan queue.
            if let Err(error) = establish_poll_baseline(&path, &mut known_state).await {
                warn!("Initial poll error for {}: {error}", path.display());
            }

            loop {
                tokio::time::sleep(interval).await;

                match poll_directory(&path, &mut known_state).await {
                    Ok(changes) => {
                        for (changed_path, kind) in changes {
                            let event = FsEvent {
                                library_id: Some(library_id),
                                path: changed_path,
                                kind,
                            };
                            enqueue_event_with_overflow_refresh(
                                &tx,
                                &overflowed_libraries,
                                &runtime,
                                library_id,
                                event,
                            );
                        }
                    }
                    Err(e) => {
                        warn!("Poll error for {}: {e}", path.display());
                    }
                }
            }
        });
        self.polling_tasks.entry(library_id).or_default().push(task);
    }
}

fn enqueue_event_with_overflow_refresh(
    tx: &mpsc::Sender<FsEvent>,
    overflowed_libraries: &Arc<Mutex<HashSet<Uuid>>>,
    runtime: &tokio::runtime::Handle,
    library_id: Uuid,
    event: FsEvent,
) {
    match tx.try_send(event) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Closed(_)) => {
            debug!(library_id = %library_id, "FS event channel closed");
        }
        Err(mpsc::error::TrySendError::Full(_)) => {
            let should_schedule = overflowed_libraries
                .lock()
                .map(|mut libraries| libraries.insert(library_id))
                .unwrap_or(false);
            if !should_schedule {
                return;
            }
            let tx = tx.clone();
            let overflowed_libraries = Arc::clone(overflowed_libraries);
            runtime.spawn(async move {
                // This waits behind the existing bounded queue rather than
                // blocking a notify callback or polling loop. Once accepted,
                // the full scan subsumes every event dropped during overflow.
                if tx.send(full_refresh_event(Some(library_id))).await.is_err() {
                    debug!(library_id = %library_id, "Cannot enqueue filesystem overflow refresh");
                }
                if let Ok(mut libraries) = overflowed_libraries.lock() {
                    libraries.remove(&library_id);
                }
            });
        }
    }
}

impl Drop for FsWatcherManager {
    fn drop(&mut self) {
        for tasks in self.polling_tasks.values_mut() {
            for task in tasks.drain(..) {
                task.abort();
            }
        }
    }
}

/// Poll a directory for changes using inode + mtime comparison.
async fn poll_directory(
    dir: &Path,
    known: &mut HashMap<PathBuf, FileFingerprint>,
) -> AppResult<Vec<(PathBuf, FsEventKind)>> {
    poll_directory_with_changes(dir, known, true).await
}

async fn establish_poll_baseline(
    dir: &Path,
    known: &mut HashMap<PathBuf, FileFingerprint>,
) -> AppResult<()> {
    poll_directory_with_changes(dir, known, false)
        .await
        .map(drop)
}

async fn poll_directory_with_changes(
    dir: &Path,
    known: &mut HashMap<PathBuf, FileFingerprint>,
    emit_changes: bool,
) -> AppResult<Vec<(PathBuf, FsEventKind)>> {
    use std::os::unix::fs::MetadataExt;

    let mut changes = Vec::new();
    let mut current: HashMap<PathBuf, FileFingerprint> = HashMap::new();
    let mut visited_directories: HashSet<(u64, u64)> = HashSet::new();

    // Build the new snapshot completely before comparing it with the previous
    // one. A transient mount/read error must not look like mass deletion.
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let directory_metadata = match tokio::fs::metadata(&d).await {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && d != dir => {
                // A subdirectory disappeared mid-sweep; ignore it so one
                // transient removal does not abort polling of the whole root.
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if !visited_directories.insert((directory_metadata.dev(), directory_metadata.ino())) {
            continue;
        }
        let mut rd = match tokio::fs::read_dir(&d).await {
            Ok(rd) => rd,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && d != dir => {
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        loop {
            let Some(entry) = rd.next_entry().await? else {
                break;
            };
            let path = entry.path();
            let file_type = match entry.file_type().await {
                Ok(file_type) => file_type,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            if file_type.is_dir() {
                stack.push(path);
                continue;
            }

            // Match the scanner's symlink semantics: a link may be a media
            // file, but it must never turn a library poll into a traversal of
            // a linked directory outside the configured root.
            let meta = if file_type.is_symlink() {
                match tokio::fs::metadata(&path).await {
                    Ok(target) if !target.is_dir() => target,
                    Ok(_) | Err(_) => match tokio::fs::symlink_metadata(&path).await {
                        Ok(meta) => meta,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(error.into()),
                    },
                }
            } else {
                match tokio::fs::metadata(&path).await {
                    Ok(meta) => meta,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.into()),
                }
            };
            current.insert(path, FileFingerprint::from_metadata(&meta));
        }
    }

    if emit_changes {
        let missing_count = known
            .keys()
            .filter(|path| !current.contains_key(*path))
            .count();
        if known.len() >= POLL_EMPTY_PROTECT_MIN_ITEMS && current.is_empty() {
            warn!(
                path = %dir.display(),
                previous_items = known.len(),
                "Polling saw an empty directory for a previously populated library root; preserving snapshot to protect against detached mount"
            );
            return Err(emby_core::error::AppError::IoError(std::io::Error::other(
                format!(
                    "Library root {} unexpectedly became empty (had {} tracked files); refusing mass delete",
                    dir.display(),
                    known.len()
                ),
            )));
        }
        if known.len() >= POLL_EMPTY_PROTECT_MIN_ITEMS
            && missing_count.saturating_mul(100)
                > known
                    .len()
                    .saturating_mul(POLL_MASS_DELETE_MAX_RATIO_PERCENT)
        {
            warn!(
                path = %dir.display(),
                previous_items = known.len(),
                missing_items = missing_count,
                "Polling detected abnormal mass missing ratio; preserving snapshot and deferring to protected full reconciliation"
            );
            return Ok(vec![(dir.to_path_buf(), FsEventKind::ManualRefresh)]);
        }
        let mut overflowed = false;
        // Detect new and modified files. Large bursts become one full refresh
        // before they can allocate an event per item in a very large library.
        for (path, fingerprint) in &current {
            match known.get(path) {
                None => record_poll_change(
                    &mut changes,
                    &mut overflowed,
                    dir,
                    path.clone(),
                    FsEventKind::Created,
                ),
                Some(previous) if previous != fingerprint => record_poll_change(
                    &mut changes,
                    &mut overflowed,
                    dir,
                    path.clone(),
                    FsEventKind::Modified,
                ),
                _ => {}
            }
        }

        // Detect deleted files.
        for path in known.keys() {
            if !current.contains_key(path) {
                record_poll_change(
                    &mut changes,
                    &mut overflowed,
                    dir,
                    path.clone(),
                    FsEventKind::Deleted,
                );
            }
        }
    }

    *known = current;
    Ok(changes)
}

fn record_poll_change(
    changes: &mut Vec<(PathBuf, FsEventKind)>,
    overflowed: &mut bool,
    root: &Path,
    path: PathBuf,
    kind: FsEventKind,
) {
    if *overflowed {
        return;
    }
    if changes.len() >= MAX_POLL_CHANGE_EVENTS {
        changes.clear();
        changes.push((root.to_path_buf(), FsEventKind::ManualRefresh));
        *overflowed = true;
        return;
    }
    changes.push((path, kind));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileFingerprint {
    device: u64,
    inode: u64,
    modified_seconds: i64,
    modified_nanoseconds: i64,
    size: u64,
}

impl FileFingerprint {
    #[cfg(unix)]
    fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            modified_seconds: metadata.mtime(),
            modified_nanoseconds: metadata.mtime_nsec(),
            size: metadata.len(),
        }
    }
}

/// Map a notify event into concrete `(path, FsEventKind)` pairs, distinguishing
/// rename source (`Deleted`) vs destination (`Created`) paths so moved media
/// items cleanly remove their old path and index their new path.
fn map_notify_event(event: &NotifyEvent) -> Vec<(PathBuf, FsEventKind)> {
    match &event.kind {
        EventKind::Modify(ModifyKind::Name(RenameMode::From)) => event
            .paths
            .iter()
            .cloned()
            .map(|path| (path, FsEventKind::Deleted))
            .collect(),
        EventKind::Modify(ModifyKind::Name(RenameMode::To)) => event
            .paths
            .iter()
            .cloned()
            .map(|path| (path, FsEventKind::Created))
            .collect(),
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) if event.paths.len() >= 2 => {
            vec![
                (event.paths[0].clone(), FsEventKind::Deleted),
                (event.paths[1].clone(), FsEventKind::Created),
            ]
        }
        other => match map_event_kind(other) {
            Some(kind) => event
                .paths
                .iter()
                .cloned()
                .map(|path| (path, kind.clone()))
                .collect(),
            None => Vec::new(),
        },
    }
}

/// Map notify event kinds to our internal FsEventKind.
fn map_event_kind(kind: &EventKind) -> Option<FsEventKind> {
    match kind {
        EventKind::Create(_) => Some(FsEventKind::Created),
        EventKind::Modify(_) => Some(FsEventKind::Modified),
        EventKind::Remove(_) => Some(FsEventKind::Deleted),
        // Reading or playing a media file must not trigger a library rescan.
        EventKind::Access(_) => None,
        _ => Some(FsEventKind::Modified),
    }
}

/// Debounce loop — merges rapid events into single scan triggers.
///
/// Run this as a background task. It reads from `raw_rx` and writes
/// debounced events to `debounced_tx`. An event is emitted only after its
/// path has been quiet for the complete debounce window; this prevents an
/// in-progress large copy from repeatedly starting probe/scrape work.
pub async fn run_debounce_loop(
    raw_rx: mpsc::Receiver<FsEvent>,
    debounced_tx: mpsc::Sender<FsEvent>,
    debounce_duration: Duration,
    max_pending_events: usize,
) {
    let max_wait = debounce_duration.saturating_mul(4);
    run_debounce_loop_with_max_wait(
        raw_rx,
        debounced_tx,
        debounce_duration,
        max_wait,
        max_pending_events,
    )
    .await;
}

pub async fn run_debounce_loop_with_max_wait(
    mut raw_rx: mpsc::Receiver<FsEvent>,
    debounced_tx: mpsc::Sender<FsEvent>,
    debounce_duration: Duration,
    max_wait: Duration,
    max_pending_events: usize,
) {
    struct PendingFsEvent {
        event: FsEvent,
        first_seen: Instant,
        due_at: Instant,
    }

    let debounce_duration = debounce_duration.max(Duration::from_millis(1));
    let max_wait = max_wait.max(debounce_duration);
    let max_pending_events = max_pending_events.max(1);
    // pending: (library, path) → latest event, initial arrival time, and capped deadline
    let mut pending: HashMap<(Option<Uuid>, PathBuf), PendingFsEvent> = HashMap::new();
    // A raw channel can be bounded while its consumer still accumulates every
    // distinct pathname during one debounce interval. When a burst exceeds
    // this limit, retain just one full-refresh marker per library instead of
    // risking unbounded memory use or dropping a media change silently.
    let mut overflowed_libraries: HashMap<Option<Uuid>, (Instant, Instant)> = HashMap::new();

    loop {
        let next_due_at = pending.values().map(|event| event.due_at).min();
        tokio::select! {
            event = raw_rx.recv() => {
                match event {
                    Some(event) => {
                        if matches!(&event.kind, FsEventKind::RunScheduledTask { .. }) {
                            if debounced_tx.send(event).await.is_err() {
                                return;
                            }
                            continue;
                        }
                        let library_id = event.library_id;
                        let now = Instant::now();
                        if let Some((first_seen, overflow_due_at)) = overflowed_libraries.get_mut(&library_id) {
                            *overflow_due_at = (now + debounce_duration).min(*first_seen + max_wait);
                            continue;
                        }
                        let key = (library_id, event.path.clone());
                        if !pending.contains_key(&key) && pending.len() >= max_pending_events {
                            pending.retain(|(pending_library_id, _), _| *pending_library_id != library_id);
                            overflowed_libraries.insert(library_id, (now, now + debounce_duration));
                            continue;
                        }
                        // The same path/directory may receive a rapid burst of writes.
                        // Reset the quiet-period timer up to `first_seen + max_wait` so
                        // bursts coalesce into one scan while sustained writes still flush.
                        // Preserve an already-queued `ManualRefresh` (full refresh)
                        // or `Renamed { from }` (atomic rename migration) when a
                        // follow-up incremental event hits the same path.
                        let (first_seen, merged_event) = match pending.get(&key) {
                            Some(existing) => {
                                let preserve_existing = matches!(
                                    (&existing.event.kind, &event.kind),
                                    (
                                        FsEventKind::ManualRefresh,
                                        FsEventKind::Created
                                            | FsEventKind::Modified
                                            | FsEventKind::Deleted
                                    ) | (
                                        FsEventKind::Renamed { .. },
                                        FsEventKind::Created | FsEventKind::Modified
                                    )
                                );
                                let merged = if preserve_existing {
                                    existing.event.clone()
                                } else {
                                    event
                                };
                                (existing.first_seen, merged)
                            }
                            None => (now, event),
                        };
                        let due_at = (now + debounce_duration).min(first_seen + max_wait);
                        pending.insert(key, PendingFsEvent {
                            event: merged_event,
                            first_seen,
                            due_at,
                        });
                    }
                    None => {
                        let mut remaining: Vec<FsEvent> =
                            pending.into_values().map(|p| p.event).collect();
                        remaining.sort_by_key(|event| flush_priority(&event.kind));
                        for event in remaining {
                            if debounced_tx.send(event).await.is_err() {
                                break;
                            }
                        }
                        for library_id in overflowed_libraries.into_keys() {
                            if debounced_tx.send(full_refresh_event(library_id)).await.is_err() {
                                break;
                            }
                        }
                        return;
                    }
                }
            }
            _ = async {
                let overflow_due_at = overflowed_libraries.values().map(|(_, due)| *due).min();
                let due_at = match (next_due_at, overflow_due_at) {
                    (Some(pending_due_at), Some(overflow_due_at)) => pending_due_at.min(overflow_due_at),
                    (Some(due_at), None) | (None, Some(due_at)) => due_at,
                    (None, None) => return,
                };
                {
                    tokio::time::sleep_until(due_at).await;
                }
            }, if next_due_at.is_some() || !overflowed_libraries.is_empty() => {
                let now = Instant::now();
                let due_keys: Vec<_> = pending
                    .iter()
                    .filter_map(|(key, event)| (event.due_at <= now).then_some(key.clone()))
                    .collect();
                let mut due_events: Vec<FsEvent> = due_keys
                    .into_iter()
                    .filter_map(|key| pending.remove(&key).map(|p| p.event))
                    .collect();
                // Always emit Deleted before Created/Modified so a rename removes
                // the old catalog row before scanning the new destination.
                due_events.sort_by_key(|event| flush_priority(&event.kind));
                for event in due_events {
                    if debounced_tx.send(event).await.is_err() {
                        // Receiver dropped — exit loop
                        return;
                    }
                }
                let overflow_due: Vec<_> = overflowed_libraries
                    .iter()
                    .filter_map(|(library_id, (_, due_at))| (*due_at <= now).then_some(*library_id))
                    .collect();
                for library_id in overflow_due {
                    overflowed_libraries.remove(&library_id);
                    if debounced_tx.send(full_refresh_event(library_id)).await.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

fn flush_priority(kind: &FsEventKind) -> u8 {
    match kind {
        FsEventKind::Deleted => 0,
        FsEventKind::Renamed { .. } => 1,
        FsEventKind::Created | FsEventKind::Modified => 2,
        _ => 3,
    }
}

fn full_refresh_event(library_id: Option<Uuid>) -> FsEvent {
    FsEvent {
        library_id,
        path: PathBuf::from("/"),
        kind: FsEventKind::ManualRefresh,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_events_do_not_schedule_scans() {
        assert!(map_event_kind(&EventKind::Access(notify::event::AccessKind::Any)).is_none());
    }

    #[tokio::test]
    async fn debounce_flushes_pending_event_when_input_closes() {
        let (raw_tx, raw_rx) = mpsc::channel(2);
        let (debounced_tx, mut debounced_rx) = mpsc::channel(2);
        let library_id = Uuid::new_v4();
        raw_tx
            .send(FsEvent {
                library_id: Some(library_id),
                path: PathBuf::from("/media/movie.mkv"),
                kind: FsEventKind::Created,
            })
            .await
            .unwrap();
        drop(raw_tx);

        run_debounce_loop(raw_rx, debounced_tx, Duration::from_secs(60), 2).await;
        let event = debounced_rx.recv().await.unwrap();
        assert_eq!(event.library_id, Some(library_id));
        assert_eq!(event.path, PathBuf::from("/media/movie.mkv"));
        assert!(debounced_rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn debounce_waits_for_the_latest_event_for_a_path() {
        let (raw_tx, raw_rx) = mpsc::channel(4);
        let (debounced_tx, mut debounced_rx) = mpsc::channel(4);
        let task = tokio::spawn(run_debounce_loop(
            raw_rx,
            debounced_tx,
            Duration::from_millis(80),
            4,
        ));
        let path = PathBuf::from("/media/movie.mkv");

        raw_tx
            .send(FsEvent {
                library_id: None,
                path: path.clone(),
                kind: FsEventKind::Created,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        raw_tx
            .send(FsEvent {
                library_id: None,
                path: path.clone(),
                kind: FsEventKind::Modified,
            })
            .await
            .unwrap();

        assert!(
            tokio::time::timeout(Duration::from_millis(50), debounced_rx.recv())
                .await
                .is_err()
        );
        let event = tokio::time::timeout(Duration::from_millis(100), debounced_rx.recv())
            .await
            .expect("the quiet period should eventually elapse")
            .expect("the debounced event should be delivered");
        assert_eq!(event.path, path);
        assert!(matches!(event.kind, FsEventKind::Modified));

        drop(raw_tx);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn debounce_overflow_coalesces_a_library_to_one_full_refresh() {
        let (raw_tx, raw_rx) = mpsc::channel(8);
        let (debounced_tx, mut debounced_rx) = mpsc::channel(4);
        let task = tokio::spawn(run_debounce_loop(
            raw_rx,
            debounced_tx,
            Duration::from_millis(20),
            1,
        ));
        let library_id = Uuid::new_v4();
        for path in ["/media/one.mkv", "/media/two.mkv", "/media/three.mkv"] {
            raw_tx
                .send(FsEvent {
                    library_id: Some(library_id),
                    path: PathBuf::from(path),
                    kind: FsEventKind::Deleted,
                })
                .await
                .unwrap();
        }

        let event = tokio::time::timeout(Duration::from_millis(100), debounced_rx.recv())
            .await
            .expect("overflow should schedule one refresh")
            .expect("refresh event should be delivered");
        assert_eq!(event.library_id, Some(library_id));
        assert_eq!(event.path, PathBuf::from("/"));
        assert!(matches!(event.kind, FsEventKind::ManualRefresh));
        assert!(
            tokio::time::timeout(Duration::from_millis(30), debounced_rx.recv())
                .await
                .is_err()
        );

        drop(raw_tx);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn raw_queue_overflow_schedules_one_full_refresh() {
        let (tx, mut rx) = mpsc::channel(1);
        let library_id = Uuid::new_v4();
        let overflowed = Arc::new(Mutex::new(HashSet::new()));
        tx.try_send(FsEvent {
            library_id: Some(library_id),
            path: PathBuf::from("/media/queued.mkv"),
            kind: FsEventKind::Created,
        })
        .unwrap();
        enqueue_event_with_overflow_refresh(
            &tx,
            &overflowed,
            &tokio::runtime::Handle::current(),
            library_id,
            FsEvent {
                library_id: Some(library_id),
                path: PathBuf::from("/media/dropped.mkv"),
                kind: FsEventKind::Deleted,
            },
        );
        assert!(overflowed.lock().unwrap().contains(&library_id));

        let _ = rx.recv().await;
        let refresh = tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .expect("overflow fallback should be queued")
            .expect("refresh event should arrive");
        assert_eq!(refresh.library_id, Some(library_id));
        assert!(matches!(refresh.kind, FsEventKind::ManualRefresh));
        tokio::task::yield_now().await;
        assert!(!overflowed.lock().unwrap().contains(&library_id));
    }

    #[tokio::test]
    async fn failed_poll_preserves_previous_snapshot() {
        let missing =
            std::env::temp_dir().join(format!("linlang-watcher-missing-{}", Uuid::new_v4()));
        let previous_path = PathBuf::from("/media/previous.mkv");
        let fingerprint = FileFingerprint {
            device: 1,
            inode: 2,
            modified_seconds: 3,
            modified_nanoseconds: 4,
            size: 5,
        };
        let mut known = HashMap::from([(previous_path.clone(), fingerprint)]);

        assert!(poll_directory(&missing, &mut known).await.is_err());
        assert_eq!(known.get(&previous_path), Some(&fingerprint));
    }

    #[tokio::test]
    async fn initial_poll_builds_a_baseline_without_item_events() {
        let root =
            std::env::temp_dir().join(format!("linlang-watcher-baseline-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        tokio::fs::write(root.join("existing.mkv"), b"media")
            .await
            .unwrap();
        let mut known = HashMap::new();

        establish_poll_baseline(&root, &mut known).await.unwrap();

        assert_eq!(known.len(), 1);
        assert!(poll_directory(&root, &mut known).await.unwrap().is_empty());
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[test]
    fn large_poll_bursts_collapse_to_one_full_refresh() {
        let root = Path::new("/media/library");
        let mut changes = (0..MAX_POLL_CHANGE_EVENTS)
            .map(|index| {
                (
                    root.join(format!("movie-{index}.mkv")),
                    FsEventKind::Created,
                )
            })
            .collect::<Vec<_>>();
        let mut overflowed = false;

        record_poll_change(
            &mut changes,
            &mut overflowed,
            root,
            root.join("one-more.mkv"),
            FsEventKind::Created,
        );

        assert!(overflowed);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].0, root);
        assert!(matches!(changes[0].1, FsEventKind::ManualRefresh));
    }

    #[test]
    fn polling_fingerprint_detects_same_second_rewrites() {
        let original = FileFingerprint {
            device: 1,
            inode: 2,
            modified_seconds: 3,
            modified_nanoseconds: 4,
            size: 5,
        };
        assert_ne!(
            original,
            FileFingerprint {
                modified_nanoseconds: 6,
                ..original
            }
        );
        assert_ne!(
            original,
            FileFingerprint {
                size: 7,
                ..original
            }
        );
    }

    #[tokio::test]
    async fn poll_does_not_follow_directory_symlinks_outside_library_root() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!("linlang-watcher-symlink-{}", Uuid::new_v4()));
        let root = base.join("library");
        let external = base.join("external");
        tokio::fs::create_dir_all(&root).await.unwrap();
        tokio::fs::create_dir_all(&external).await.unwrap();
        tokio::fs::write(external.join("outside.mkv"), b"media")
            .await
            .unwrap();
        symlink(&external, root.join("linked-directory")).unwrap();

        let mut known = HashMap::new();
        let changes = poll_directory(&root, &mut known).await.unwrap();

        assert!(
            changes
                .iter()
                .any(|(path, _)| path == &root.join("linked-directory"))
        );
        assert!(
            changes
                .iter()
                .all(|(path, _)| path != &root.join("linked-directory/outside.mkv"))
        );

        tokio::fs::remove_dir_all(base).await.unwrap();
    }

    #[tokio::test]
    async fn missing_library_path_uses_polling_until_it_appears() {
        let (event_tx, _event_rx) = mpsc::channel(2);
        let mut manager = FsWatcherManager::new(
            WatcherConfig {
                poll_interval_secs: 60,
                ..WatcherConfig::default()
            },
            event_tx,
        );
        let library_id = Uuid::new_v4();
        let missing = std::env::temp_dir().join(format!("linlang-watcher-late-{library_id}"));

        manager.watch_library(library_id, &[missing]);

        assert_eq!(
            manager.polling_tasks.get(&library_id).map(Vec::len),
            Some(1)
        );
        manager.unwatch_library(library_id);
    }

    #[tokio::test]
    async fn polling_fallback_can_be_disabled_via_zero_interval() {
        let (event_tx, _event_rx) = mpsc::channel(2);
        let mut manager = FsWatcherManager::new(
            WatcherConfig {
                poll_interval_secs: 0,
                ..WatcherConfig::default()
            },
            event_tx,
        );
        let library_id = Uuid::new_v4();
        let missing = std::env::temp_dir().join(format!("linlang-watcher-nopoll-{library_id}"));

        manager.watch_library(library_id, &[missing]);

        assert!(manager.polling_tasks.get(&library_id).is_none());
    }

    #[tokio::test]
    async fn empty_mount_root_preserves_previous_poll_snapshot() {
        let root = std::env::temp_dir().join(format!("linlang-watcher-empty-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let fingerprint = FileFingerprint {
            device: 1,
            inode: 2,
            modified_seconds: 3,
            modified_nanoseconds: 4,
            size: 5,
        };
        let mut known: HashMap<PathBuf, FileFingerprint> = (0..POLL_EMPTY_PROTECT_MIN_ITEMS)
            .map(|i| (root.join(format!("movie-{i}.mkv")), fingerprint))
            .collect();

        let err = poll_directory(&root, &mut known).await.unwrap_err();
        assert!(err.to_string().contains("unexpectedly became empty"));
        assert_eq!(known.len(), POLL_EMPTY_PROTECT_MIN_ITEMS);

        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn debounce_flushes_at_max_wait_under_continuous_burst() {
        let (raw_tx, raw_rx) = mpsc::channel(32);
        let (debounced_tx, mut debounced_rx) = mpsc::channel(8);
        let library_id = Uuid::new_v4();
        let dir = PathBuf::from("/media/TV/ShowA/Season 01");

        let task = tokio::spawn(run_debounce_loop_with_max_wait(
            raw_rx,
            debounced_tx,
            Duration::from_millis(60),
            Duration::from_millis(140),
            32,
        ));

        let sender_task = tokio::spawn({
            let dir = dir.clone();
            async move {
                for _ in 0..8 {
                    let _ = raw_tx
                        .send(FsEvent {
                            library_id: Some(library_id),
                            path: dir.clone(),
                            kind: FsEventKind::Created,
                        })
                        .await;
                    tokio::time::sleep(Duration::from_millis(35)).await;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });

        let first = tokio::time::timeout(Duration::from_millis(220), debounced_rx.recv())
            .await
            .expect("debounce must flush at max_wait even under continuous events")
            .unwrap();
        assert_eq!(first.path, dir);

        sender_task.abort();
        task.abort();
    }

    #[tokio::test]
    async fn debounce_flushes_deletes_before_creates_on_rename_burst() {
        // Run multiple iterations to overcome HashMap random iteration order.
        for _ in 0..8 {
            let (raw_tx, raw_rx) = mpsc::channel(8);
            let (debounced_tx, mut debounced_rx) = mpsc::channel(8);
            let library_id = Uuid::new_v4();

            raw_tx
                .send(FsEvent {
                    library_id: Some(library_id),
                    path: PathBuf::from("/media/Movies/NewDir"),
                    kind: FsEventKind::Created,
                })
                .await
                .unwrap();
            raw_tx
                .send(FsEvent {
                    library_id: Some(library_id),
                    path: PathBuf::from("/media/Movies/OldDir/movie.mkv"),
                    kind: FsEventKind::Deleted,
                })
                .await
                .unwrap();
            drop(raw_tx);

            run_debounce_loop_with_max_wait(
                raw_rx,
                debounced_tx,
                Duration::from_millis(20),
                Duration::from_millis(100),
                16,
            )
            .await;

            let first = debounced_rx.recv().await.unwrap();
            let second = debounced_rx.recv().await.unwrap();
            assert!(
                matches!(first.kind, FsEventKind::Deleted),
                "expected Deleted before Created on rename burst, got {:?} then {:?}",
                first.kind,
                second.kind
            );
            assert!(matches!(second.kind, FsEventKind::Created));
        }
    }

    #[tokio::test]
    async fn debounce_preserves_renamed_source_when_modified_follows() {
        let (raw_tx, raw_rx) = mpsc::channel(8);
        let (debounced_tx, mut debounced_rx) = mpsc::channel(8);
        let library_id = Uuid::new_v4();

        raw_tx
            .send(FsEvent {
                library_id: Some(library_id),
                path: PathBuf::from("/media/Movies/New.mkv"),
                kind: FsEventKind::Renamed {
                    from: PathBuf::from("/media/Movies/Old.mkv"),
                },
            })
            .await
            .unwrap();
        raw_tx
            .send(FsEvent {
                library_id: Some(library_id),
                path: PathBuf::from("/media/Movies/New.mkv"),
                kind: FsEventKind::Modified,
            })
            .await
            .unwrap();
        drop(raw_tx);

        run_debounce_loop_with_max_wait(
            raw_rx,
            debounced_tx,
            Duration::from_millis(20),
            Duration::from_millis(100),
            16,
        )
        .await;

        let flushed = debounced_rx.recv().await.unwrap();
        assert_eq!(flushed.path, PathBuf::from("/media/Movies/New.mkv"));
        assert!(matches!(
            flushed.kind,
            FsEventKind::Renamed { from } if from == PathBuf::from("/media/Movies/Old.mkv")
        ));
    }

    #[tokio::test]
    async fn debounce_preserves_manual_refresh_when_modified_follows() {
        let (raw_tx, raw_rx) = mpsc::channel(8);
        let (debounced_tx, mut debounced_rx) = mpsc::channel(8);
        let library_id = Uuid::new_v4();

        raw_tx
            .send(FsEvent {
                library_id: Some(library_id),
                path: PathBuf::from("/media/Movies"),
                kind: FsEventKind::ManualRefresh,
            })
            .await
            .unwrap();
        raw_tx
            .send(FsEvent {
                library_id: Some(library_id),
                path: PathBuf::from("/media/Movies"),
                kind: FsEventKind::Modified,
            })
            .await
            .unwrap();
        drop(raw_tx);

        run_debounce_loop_with_max_wait(
            raw_rx,
            debounced_tx,
            Duration::from_millis(20),
            Duration::from_millis(100),
            16,
        )
        .await;

        let flushed = debounced_rx.recv().await.unwrap();
        assert_eq!(flushed.path, PathBuf::from("/media/Movies"));
        assert!(
            matches!(flushed.kind, FsEventKind::ManualRefresh),
            "ManualRefresh must not be downgraded to {:?} by a follow-up Modified event",
            flushed.kind
        );
    }
}
