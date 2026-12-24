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

const MAX_POLL_CHANGE_EVENTS: usize = 4096;
/// Guard against a detached or partially degraded FUSE/CD2 mount that appears
/// empty or drops a large fraction of entries without returning an I/O error.
/// Only partial losses use the size threshold. A completely empty snapshot
/// is suspect even when the previous snapshot held a single file.
const POLL_EMPTY_PROTECT_MIN_ITEMS: usize = 50;
const POLL_MASS_DELETE_MAX_RATIO_PERCENT: usize = 20;

/// Configuration for the filesystem watcher.
#[derive(Debug, Clone)]
pub struct WatcherConfig {
    /// Polling interval for network filesystems (seconds)
    pub poll_interval_secs: u64,
}

impl Default for WatcherConfig {
    fn default() -> Self {
        Self {
            poll_interval_secs: 300,
        }
    }
}

/// Keep native rename cookies private to the watcher and its debounce queue.
/// Other producers (CloudDrive2, API, scheduled tasks) already send FsEvents.
#[derive(Debug)]
pub struct WatcherEvent {
    event: FsEvent,
    tracker: Option<usize>,
}

impl From<FsEvent> for WatcherEvent {
    fn from(event: FsEvent) -> Self {
        Self {
            event,
            tracker: None,
        }
    }
}

/// Manages filesystem watchers for all registered library paths.
pub struct FsWatcherManager {
    config: WatcherConfig,
    /// Sender for scan trigger events (consumed by the scanner)
    event_tx: mpsc::Sender<WatcherEvent>,
    /// Active native watchers: library_id → watcher
    watchers: HashMap<i64, RecommendedWatcher>,
    /// Polling fallbacks must be aborted when a library is removed or reconfigured.
    polling_tasks: HashMap<i64, Vec<tokio::task::JoinHandle<()>>>,
    /// A full refresh marker is queued once per library if the bounded raw
    /// event channel overflows. This preserves correctness without retaining
    /// a task or an event for every changed path.
    overflowed_libraries: Arc<Mutex<HashSet<i64>>>,
}

impl FsWatcherManager {
    pub fn new(config: WatcherConfig, event_tx: mpsc::Sender<WatcherEvent>) -> Self {
        Self {
            config,
            event_tx,
            watchers: HashMap::new(),
            polling_tasks: HashMap::new(),
            overflowed_libraries: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Register a library path for watching, offloading recursive OS watch
    /// registration (which walks every subdirectory synchronously under Linux
    /// inotify) onto Tokio's blocking thread pool. Falls back to polling if
    /// native watching fails (e.g., NFS mount).
    pub async fn watch_library_async(&mut self, library_id: i64, paths: Vec<PathBuf>) {
        self.stop_library_watchers(library_id);
        let tx = self.event_tx.clone();
        let overflowed_libraries = Arc::clone(&self.overflowed_libraries);
        let runtime = tokio::runtime::Handle::current();
        let watch_paths = paths.clone();

        let registration = tokio::task::spawn_blocking(move || {
            let roots = watch_paths.clone();
            let mut watcher = match notify::recommended_watcher(
                move |res: notify::Result<NotifyEvent>| match res {
                    Ok(event) => {
                        for event in map_notify_event(library_id, &roots, event) {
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
                // runtime-guard: allow-blocking(spawn_blocking-watcher-registration)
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
    pub fn unwatch_library(&mut self, library_id: i64) {
        self.stop_library_watchers(library_id);
        info!("Stopped watching library {library_id}");
    }

    fn stop_library_watchers(&mut self, library_id: i64) {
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
        library_id: Option<i64>,
        path: PathBuf,
    ) -> Result<(), mpsc::error::SendError<WatcherEvent>> {
        let event = FsEvent {
            library_id,
            path,
            kind: FsEventKind::ManualRefresh,
        };
        self.event_tx.send(event.into()).await
    }

    /// Start polling mode for a library (all paths).
    fn start_polling(&mut self, library_id: i64, paths: &[PathBuf]) {
        for path in paths {
            self.start_polling_path(library_id, path);
        }
    }

    /// Start polling mode for a single path.
    fn start_polling_path(&mut self, library_id: i64, path: &Path) {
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
                                event.into(),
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
    tx: &mpsc::Sender<WatcherEvent>,
    overflowed_libraries: &Arc<Mutex<HashSet<i64>>>,
    runtime: &tokio::runtime::Handle,
    library_id: i64,
    event: WatcherEvent,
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
                if tx
                    .send(full_refresh_event(Some(library_id)).into())
                    .await
                    .is_err()
                {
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

async fn poll_io<T>(operation: impl Future<Output = std::io::Result<T>>) -> std::io::Result<T> {
    crate::scanner::traversal_io(Duration::from_secs(10), operation).await
}

async fn poll_file_metadata(path: &Path, symlink: bool) -> std::io::Result<std::fs::Metadata> {
    if !symlink {
        return poll_io(tokio::fs::metadata(path)).await;
    }
    // Track a directory link itself without traversing its target. A timeout
    // invalidates the snapshot even if statting the link itself would work.
    match poll_io(tokio::fs::metadata(path)).await {
        Ok(meta) if !meta.is_dir() => Ok(meta),
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => Err(error),
        _ => poll_io(tokio::fs::symlink_metadata(path)).await,
    }
}

async fn poll_snapshot(dir: &Path) -> AppResult<HashMap<PathBuf, FileFingerprint>> {
    use std::os::unix::fs::MetadataExt;

    let mut current: HashMap<PathBuf, FileFingerprint> = HashMap::new();
    let mut visited_directories: HashSet<(u64, u64)> = HashSet::new();

    // Build the new snapshot completely before comparing it with the previous
    // one. A transient mount/read error must not look like mass deletion.
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let directory_metadata = match poll_io(tokio::fs::metadata(&d)).await {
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
        let mut rd = match poll_io(tokio::fs::read_dir(&d)).await {
            Ok(rd) => rd,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && d != dir => {
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        loop {
            let Some(entry) = poll_io(rd.next_entry()).await? else {
                break;
            };
            let path = entry.path();
            let file_type = match poll_io(entry.file_type()).await {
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
            let meta = match poll_file_metadata(&path, file_type.is_symlink()).await {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            current.insert(path, FileFingerprint::from_metadata(&meta));
        }
    }

    Ok(current)
}

async fn poll_directory_with_changes(
    dir: &Path,
    known: &mut HashMap<PathBuf, FileFingerprint>,
    emit_changes: bool,
) -> AppResult<Vec<(PathBuf, FsEventKind)>> {
    let mut changes = Vec::new();
    let current = poll_snapshot(dir).await?;
    if !known.is_empty() && current.is_empty() {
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
    if emit_changes {
        let missing_count = known
            .keys()
            .filter(|path| !current.contains_key(*path))
            .count();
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

/// One native watcher covers all roots of a single library. A backend reporting
/// both endpoints across a boundary contributes only the locally owned half.
fn map_notify_event(library_id: i64, roots: &[PathBuf], event: NotifyEvent) -> Vec<WatcherEvent> {
    // Kernel queue overflow may have neither a path nor a useful event kind.
    // Use the same per-library debounce key as a raw channel overflow.
    if event.need_rescan() {
        return vec![full_refresh_event(Some(library_id)).into()];
    }
    let local = |path: &Path| roots.iter().any(|root| path.starts_with(root));
    let wrap = |path: PathBuf, kind, tracker| WatcherEvent {
        event: FsEvent {
            library_id: Some(library_id),
            path,
            kind,
        },
        tracker,
    };
    let (kind, tracker) = match event.kind {
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) if event.paths.len() == 2 => {
            let from = &event.paths[0];
            let to = &event.paths[1];
            let (path, kind) = match (local(from), local(to)) {
                (true, true) => (to, FsEventKind::Renamed { from: from.clone() }),
                (true, false) => (from, FsEventKind::Deleted),
                (false, true) => (to, FsEventKind::Created),
                (false, false) => return Vec::new(),
            };
            return vec![wrap(path.clone(), kind, None)];
        }
        EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
            (FsEventKind::Deleted, event.tracker())
        }
        EventKind::Modify(ModifyKind::Name(RenameMode::To)) => {
            (FsEventKind::Created, event.tracker())
        }
        other => match map_event_kind(&other) {
            Some(kind) => (kind, None),
            None => return Vec::new(),
        },
    };
    event
        .paths
        .into_iter()
        .map(|path| wrap(path, kind.clone(), tracker))
        .collect()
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

struct PendingFsEvent {
    event: FsEvent,
    // In A -> B -> C the catalog source is A, but the native Both echo
    // for the last leg still names B.
    via: Option<PathBuf>,
    tracker: Option<usize>,
    first_seen: Instant,
    due_at: Instant,
}

/// A half-rename is a normal pending create/delete with a cookie. Its lifetime
/// and memory budget are exactly those of the path it represents.
struct DebounceState {
    pending: HashMap<(Option<i64>, PathBuf), PendingFsEvent>,
    overflowed: HashMap<Option<i64>, (Instant, Instant)>,
    quiet: Duration,
    max_wait: Duration,
    limit: usize,
}

impl DebounceState {
    fn new(quiet: Duration, max_wait: Duration, limit: usize) -> Self {
        let quiet = quiet.max(Duration::from_millis(1));
        Self {
            pending: HashMap::new(),
            overflowed: HashMap::new(),
            quiet,
            max_wait: max_wait.max(quiet),
            limit: limit.max(1),
        }
    }

    fn paired_rename(&self, incoming: &WatcherEvent, now: Instant) -> Option<FsEvent> {
        let tracker = incoming.tracker?;
        let event = &incoming.event;
        let library_id = event.library_id;
        self.pending.iter().find_map(|((_, path), other)| {
            if other.event.library_id != library_id
                || other.tracker != Some(tracker)
                || other.due_at <= now
            {
                return None;
            }
            let (from, to) = match (&other.event.kind, &event.kind) {
                (FsEventKind::Deleted, FsEventKind::Created) => (path, &event.path),
                (FsEventKind::Created | FsEventKind::Renamed { .. }, FsEventKind::Deleted) => {
                    (&event.path, path)
                }
                _ => return None,
            };
            Some(FsEvent {
                library_id,
                path: to.clone(),
                kind: FsEventKind::Renamed { from: from.clone() },
            })
        })
    }

    fn is_rename_echo(&self, event: &FsEvent) -> bool {
        // A missing source reported as Modified is also treated as a deletion
        // by the scanner. Never dispatch either echo ahead of the migration.
        matches!(event.kind, FsEventKind::Deleted | FsEventKind::Modified)
            && self.pending.values().any(|pending| {
                pending.event.library_id == event.library_id
                    && matches!(
                        &pending.event.kind,
                        FsEventKind::Renamed { from }
                            if from == &event.path || pending.via.as_ref() == Some(&event.path)
                    )
            })
    }

    fn push(&mut self, incoming: WatcherEvent, now: Instant) {
        let library_id = incoming.event.library_id;
        if let Some((first_seen, due)) = self.overflowed.get_mut(&library_id) {
            *due = (now + self.quiet).min(*first_seen + self.max_wait);
            return;
        }
        if self.is_rename_echo(&incoming.event) {
            return;
        }
        let mut change = self
            .paired_rename(&incoming, now)
            .map_or(incoming, WatcherEvent::from);
        let via = if let FsEventKind::Renamed { from } = &mut change.event.kind {
            let reported = from.clone();
            self.consume_source(library_id, from);
            (*from != reported).then_some(reported)
        } else {
            None
        };

        let key = (library_id, change.event.path.clone());
        let incoming = PendingFsEvent {
            event: change.event,
            via,
            tracker: change.tracker,
            first_seen: now,
            due_at: now + self.quiet,
        };
        if let Some(previous) = self.pending.get_mut(&key) {
            if let Some(path) = previous.merge(incoming, self.max_wait) {
                // Use the normal bounded queue for the displaced source.
                let deleted = FsEvent {
                    library_id,
                    path,
                    kind: FsEventKind::Deleted,
                };
                self.push(deleted.into(), now);
            }
            return;
        }
        // A burst may exceed the raw queue size even when it drains promptly.
        // Collapse the affected library to one bounded full refresh.
        if self.pending.len() >= self.limit {
            self.pending.retain(|(id, _), _| *id != library_id);
            self.overflowed.insert(library_id, (now, now + self.quiet));
            return;
        }
        self.pending.insert(key, incoming);
    }

    fn consume_source(&mut self, library_id: Option<i64>, from: &mut PathBuf) {
        let key = (library_id, from.clone());
        let Some(source) = self.pending.remove(&key) else {
            return;
        };
        match source.event.kind {
            FsEventKind::ManualRefresh => {
                self.pending.insert(key, source);
            }
            // Multiple moves in one quiet period still refer to the first row.
            FsEventKind::Renamed { from: original } => *from = original,
            FsEventKind::Deleted => *from = source.event.path,
            _ => {}
        }
    }

    fn next_due(&self) -> Option<Instant> {
        self.pending
            .values()
            .map(|p| p.due_at)
            .chain(self.overflowed.values().map(|(_, due)| *due))
            .min()
    }

    fn drain_due(&mut self, now: Option<Instant>) -> Vec<FsEvent> {
        let mut events: Vec<_> = self
            .pending
            .extract_if(|_, p| now.is_none_or(|t| p.due_at <= t))
            .map(|(_, p)| p.event)
            .collect();
        events.extend(
            self.overflowed
                .extract_if(|_, (_, due)| now.is_none_or(|t| *due <= t))
                .map(|(id, _)| full_refresh_event(id)),
        );
        events.sort_by_key(|event| flush_priority(&event.kind));
        events
    }
}

impl PendingFsEvent {
    fn merge(&mut self, mut incoming: Self, max_wait: Duration) -> Option<PathBuf> {
        self.due_at = incoming.due_at.min(self.first_seen + max_wait);
        let mut displaced = None;
        // Keep the strongest event and its cookie through writes to the same
        // destination. Inotify may deliver Both before or after its two halves.
        match (&self.event.kind, &incoming.event.kind) {
            (
                FsEventKind::ManualRefresh,
                FsEventKind::Created | FsEventKind::Modified | FsEventKind::Deleted,
            )
            | (FsEventKind::Renamed { .. }, FsEventKind::Modified) => return None,
            (FsEventKind::Renamed { .. }, FsEventKind::Created) => {
                // A second move may report To before From.
                self.tracker = incoming.tracker.or(self.tracker);
                return None;
            }
            (FsEventKind::Renamed { from }, FsEventKind::Renamed { from: next }) => {
                if from == next || self.via.as_ref() == Some(next) {
                    return None;
                }
                // A -> B, C -> B leaves C at B and removes A.
                displaced = Some(from.clone());
            }
            (FsEventKind::Renamed { from }, FsEventKind::Deleted) => {
                // A -> B followed by From(B) still refers to the catalog at A.
                // Keep B as the pending key for matching the next move.
                incoming.event.path = from.clone();
            }
            (_, FsEventKind::Modified) if self.tracker.is_some() => return None,
            (FsEventKind::Deleted, FsEventKind::Deleted)
            | (FsEventKind::Created, FsEventKind::Created)
                if self.tracker.is_some() && incoming.tracker.is_none() =>
            {
                return None;
            }
            _ => {}
        }
        self.event = incoming.event;
        self.via = incoming.via;
        self.tracker = incoming.tracker;
        displaced
    }
}

/// Merge native events and already translated events in one bounded debounce
/// window so a scheduled task still bypasses the queue and both inputs share
/// the same per-library path ordering.
pub async fn run_debounce_loop(
    raw_rx: mpsc::Receiver<FsEvent>,
    watcher_rx: mpsc::Receiver<WatcherEvent>,
    debounced_tx: mpsc::Sender<FsEvent>,
    debounce_duration: Duration,
    max_pending_events: usize,
) {
    run_debounce_loop_with_max_wait(
        raw_rx,
        watcher_rx,
        debounced_tx,
        debounce_duration,
        debounce_duration.saturating_mul(4),
        max_pending_events,
    )
    .await;
}

pub async fn run_debounce_loop_with_max_wait(
    mut raw_rx: mpsc::Receiver<FsEvent>,
    mut watcher_rx: mpsc::Receiver<WatcherEvent>,
    debounced_tx: mpsc::Sender<FsEvent>,
    debounce_duration: Duration,
    max_wait: Duration,
    max_pending_events: usize,
) {
    let mut state = DebounceState::new(debounce_duration, max_wait, max_pending_events);
    let mut raw_open = true;
    let mut watcher_open = true;
    while raw_open || watcher_open {
        let due = state.next_due();
        tokio::select! {
            event = raw_rx.recv(), if raw_open => match event {
                Some(event) if matches!(event.kind, FsEventKind::RunScheduledTask { .. }) => {
                    if debounced_tx.send(event).await.is_err() {
                        return;
                    }
                }
                Some(event) => state.push(event.into(), Instant::now()),
                None => raw_open = false,
            },
            event = watcher_rx.recv(), if watcher_open => match event {
                Some(event) => state.push(event, Instant::now()),
                None => watcher_open = false,
            },
            _ = async {
                if let Some(deadline) = due {
                    tokio::time::sleep_until(deadline).await;
                }
            }, if due.is_some() => {
                if !flush_events(&debounced_tx, state.drain_due(Some(Instant::now()))).await {
                    return;
                }
            }
        }
    }
    flush_events(&debounced_tx, state.drain_due(None)).await;
}

async fn flush_events(tx: &mpsc::Sender<FsEvent>, events: Vec<FsEvent>) -> bool {
    for event in events {
        if tx.send(event).await.is_err() {
            return false;
        }
    }
    true
}

fn flush_priority(kind: &FsEventKind) -> u8 {
    match kind {
        FsEventKind::Deleted => 0,
        FsEventKind::Renamed { .. } => 1,
        FsEventKind::Created | FsEventKind::Modified => 2,
        _ => 3,
    }
}

fn full_refresh_event(library_id: Option<i64>) -> FsEvent {
    FsEvent {
        library_id,
        path: PathBuf::from("/"),
        kind: FsEventKind::ManualRefresh,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn access_events_do_not_schedule_scans() {
        assert!(map_event_kind(&EventKind::Access(notify::event::AccessKind::Any)).is_none());
    }

    const OLD: &str = "/media/one/old.mkv";
    const NEW: &str = "/media/two/new.mkv";
    const QUIET: Duration = Duration::from_secs(1);

    fn native_move(mode: RenameMode, paths: &[&str], tracker: usize) -> NotifyEvent {
        let event =
            NotifyEvent::new(EventKind::Modify(ModifyKind::Name(mode))).set_tracker(tracker);
        paths
            .iter()
            .fold(event, |event, path| event.add_path(PathBuf::from(*path)))
    }

    fn native_burst(events: impl IntoIterator<Item = NotifyEvent>) -> Vec<FsEvent> {
        let now = Instant::now();
        let mut state = DebounceState::new(QUIET, QUIET * 4, 16);
        let roots = [PathBuf::from("/media/one"), PathBuf::from("/media/two")];
        for event in events {
            for change in map_notify_event(10, &roots, event) {
                state.push(change, now);
            }
        }
        assert!(state.drain_due(Some(now)).is_empty());
        state.drain_due(Some(now + QUIET))
    }

    #[test]
    fn native_rescan_flags_coalesce_even_without_paths() {
        let overflow = NotifyEvent::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
        let events = native_burst([overflow.clone(), overflow.add_path(PathBuf::from(OLD))]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].library_id, Some(10));
        assert!(matches!(events[0].kind, FsEventKind::ManualRefresh));
    }

    fn assert_one_rename(events: &[FsEvent]) {
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].library_id, Some(10));
        assert_eq!(events[0].path, Path::new(NEW));
        assert!(matches!(
            &events[0].kind,
            FsEventKind::Renamed { from } if from == Path::new(OLD)
        ));
    }

    #[test]
    fn native_both_suppresses_duplicate_from_and_to_in_either_order() {
        let from = native_move(RenameMode::From, &[OLD], 7);
        let to = native_move(RenameMode::To, &[NEW], 7);
        let both = native_move(RenameMode::Both, &[OLD, NEW], 7);
        assert_one_rename(&native_burst([both.clone()]));
        assert_one_rename(&native_burst([from.clone(), to.clone(), both.clone()]));
        assert_one_rename(&native_burst([both.clone(), from.clone(), to.clone()]));
        assert_one_rename(&native_burst([from, both, to]));
    }

    #[test]
    fn native_second_rename_onto_same_destination_retires_first_source() {
        let other = "/media/one/other.mkv";
        let first = native_move(RenameMode::Both, &[OLD, NEW], 7);
        let second = native_move(RenameMode::Both, &[other, NEW], 8);
        let from = native_move(RenameMode::From, &[other], 8);
        let to = native_move(RenameMode::To, &[NEW], 8);
        for events in [
            native_burst([first.clone(), second]),
            native_burst([first.clone(), from.clone(), to.clone()]),
            native_burst([first, to, from]),
        ] {
            assert_eq!(events.len(), 2, "{events:?}");
            assert_eq!(events[0].path, Path::new(OLD));
            assert!(matches!(events[0].kind, FsEventKind::Deleted));
            assert_eq!(events[1].path, Path::new(NEW));
            assert!(matches!(
                &events[1].kind,
                FsEventKind::Renamed { from } if from == Path::new(other)
            ));
        }
    }

    #[test]
    fn native_both_consumes_untracked_source_and_destination_echoes() {
        let removed = NotifyEvent::new(EventKind::Remove(notify::event::RemoveKind::Any))
            .add_path(PathBuf::from(OLD));
        let created = NotifyEvent::new(EventKind::Create(notify::event::CreateKind::Any))
            .add_path(PathBuf::from(NEW));
        let both = native_move(RenameMode::Both, &[OLD, NEW], 5);
        assert_one_rename(&native_burst([
            removed.clone(),
            created.clone(),
            both.clone(),
        ]));
        assert_one_rename(&native_burst([both, created, removed]));
    }

    #[test]
    fn native_matching_tracker_pairs_halves_in_either_order() {
        let from = native_move(RenameMode::From, &[OLD], 19);
        let to = native_move(RenameMode::To, &[NEW], 19);
        assert_one_rename(&native_burst([from.clone(), to.clone()]));
        assert_one_rename(&native_burst([to, from]));
    }

    #[test]
    fn native_unpaired_halves_expire_as_delete_and_create() {
        let events = native_burst([
            native_move(RenameMode::From, &[OLD], 1),
            native_move(RenameMode::To, &[NEW], 2),
        ]);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].path, Path::new(OLD));
        assert!(matches!(events[0].kind, FsEventKind::Deleted));
        assert_eq!(events[1].path, Path::new(NEW));
        assert!(matches!(events[1].kind, FsEventKind::Created));
    }

    #[test]
    fn native_moves_across_libraries_split_even_with_the_same_cookie() {
        let now = Instant::now();
        let both = native_move(RenameMode::Both, &[OLD, NEW], 42);
        for (source, target) in [
            (both.clone(), both),
            (
                native_move(RenameMode::From, &[OLD], 42),
                native_move(RenameMode::To, &[NEW], 42),
            ),
        ] {
            let mut state = DebounceState::new(QUIET, QUIET * 4, 16);
            for change in map_notify_event(10, &[PathBuf::from("/media/one")], source)
                .into_iter()
                .chain(map_notify_event(20, &[PathBuf::from("/media/two")], target))
            {
                state.push(change, now);
            }
            let events = state.drain_due(Some(now + QUIET));
            assert_eq!(events.len(), 2);
            assert_eq!(events[0].library_id, Some(10));
            assert_eq!(events[0].path, Path::new(OLD));
            assert!(matches!(events[0].kind, FsEventKind::Deleted));
            assert_eq!(events[1].library_id, Some(20));
            assert_eq!(events[1].path, Path::new(NEW));
            assert!(matches!(events[1].kind, FsEventKind::Created));
        }
    }

    #[test]
    fn native_rename_chain_keeps_original_catalog_path() {
        let middle = "/media/one/middle.mkv";
        assert_one_rename(&native_burst([
            native_move(RenameMode::Both, &[OLD, middle], 7),
            native_move(RenameMode::From, &[middle], 8),
            native_move(RenameMode::To, &[NEW], 8),
            native_move(RenameMode::Both, &[middle, NEW], 8),
        ]));
    }

    fn closed_watcher_rx() -> mpsc::Receiver<WatcherEvent> {
        let (_tx, rx) = mpsc::channel(1);
        rx
    }

    #[tokio::test]
    async fn debounce_flushes_pending_event_when_input_closes() {
        let (raw_tx, raw_rx) = mpsc::channel(2);
        let (debounced_tx, mut debounced_rx) = mpsc::channel(2);
        let library_id = 10_i64;
        raw_tx
            .send(FsEvent {
                library_id: Some(library_id),
                path: PathBuf::from("/media/movie.mkv"),
                kind: FsEventKind::Created,
            })
            .await
            .unwrap();
        drop(raw_tx);

        run_debounce_loop(
            raw_rx,
            closed_watcher_rx(),
            debounced_tx,
            Duration::from_secs(60),
            2,
        )
        .await;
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
            closed_watcher_rx(),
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
            closed_watcher_rx(),
            debounced_tx,
            Duration::from_millis(20),
            1,
        ));
        let library_id = 10_i64;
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
        let library_id = 10_i64;
        let overflowed = Arc::new(Mutex::new(HashSet::new()));
        tx.try_send(
            FsEvent {
                library_id: Some(library_id),
                path: PathBuf::from("/media/queued.mkv"),
                kind: FsEventKind::Created,
            }
            .into(),
        )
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
            }
            .into(),
        );
        assert!(overflowed.lock().unwrap().contains(&library_id));

        let _ = rx.recv().await;
        let refresh = tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .expect("overflow fallback should be queued")
            .expect("refresh event should arrive");
        assert_eq!(refresh.event.library_id, Some(library_id));
        assert!(matches!(refresh.event.kind, FsEventKind::ManualRefresh));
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
            },
            event_tx,
        );
        let library_id = 10_i64;
        let missing = std::env::temp_dir().join(format!("linlang-watcher-late-{library_id}"));

        manager.watch_library_async(library_id, vec![missing]).await;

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
            },
            event_tx,
        );
        let library_id = 10_i64;
        let missing = std::env::temp_dir().join(format!("linlang-watcher-nopoll-{library_id}"));

        manager.watch_library_async(library_id, vec![missing]).await;

        assert!(!manager.polling_tasks.contains_key(&library_id));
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
        for size in [1, POLL_EMPTY_PROTECT_MIN_ITEMS] {
            let mut known: HashMap<PathBuf, FileFingerprint> = (0..size)
                .map(|i| (root.join(format!("movie-{i}.mkv")), fingerprint))
                .collect();
            let previous = known.clone();
            let err = poll_directory(&root, &mut known).await.unwrap_err();
            assert!(err.to_string().contains("unexpectedly became empty"));
            assert_eq!(known, previous);
        }

        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn debounce_flushes_at_max_wait_under_continuous_burst() {
        let (raw_tx, raw_rx) = mpsc::channel(32);
        let (debounced_tx, mut debounced_rx) = mpsc::channel(8);
        let library_id = 10_i64;
        let dir = PathBuf::from("/media/TV/ShowA/Season 01");

        let task = tokio::spawn(run_debounce_loop_with_max_wait(
            raw_rx,
            closed_watcher_rx(),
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
            let library_id = 10_i64;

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
                closed_watcher_rx(),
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
        let library_id = 10_i64;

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
            closed_watcher_rx(),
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
            FsEventKind::Renamed { from } if from == *"/media/Movies/Old.mkv"
        ));
    }

    #[tokio::test]
    async fn debounce_preserves_manual_refresh_when_modified_follows() {
        let (raw_tx, raw_rx) = mpsc::channel(8);
        let (debounced_tx, mut debounced_rx) = mpsc::channel(8);
        let library_id = 10_i64;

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
            closed_watcher_rx(),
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
