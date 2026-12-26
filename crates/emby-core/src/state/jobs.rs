use super::*;

/// Marks a library whose catalogue is being populated by a synchronous
/// migration. Dropping the HTTP response drops this guard as well, so normal
/// scans are never suppressed permanently after a client disconnect.
pub struct LibraryImportGuard {
    library_id: i64,
    active: Arc<DashMap<i64, ()>>,
}

impl Drop for LibraryImportGuard {
    fn drop(&mut self) {
        self.active.remove(&self.library_id);
    }
}

/// Keeps the boolean cancellation adapter alive for existing media workers.
pub struct TaskCancellationGuard {
    _registration: Option<JobCancelGuard>,
    forwarder: tokio::task::JoinHandle<()>,
}

impl Drop for TaskCancellationGuard {
    fn drop(&mut self) {
        self.forwarder.abort();
    }
}

/// The queue and the supervisor transfer exclusive ownership of a persisted run.
/// Keep cancellation registered until after its terminal write and webhook.
pub struct ClaimedTask {
    pub cancel_rx: watch::Receiver<Option<CancelReason>>,
    _registration: JobCancelGuard,
    _active: ActiveJobGuard,
}

impl AppState {
    pub fn begin_library_import(&self, library_id: i64) -> LibraryImportGuard {
        self.active_library_imports.insert(library_id, ());
        LibraryImportGuard {
            library_id,
            active: Arc::clone(&self.active_library_imports),
        }
    }

    pub fn is_library_import_active(&self, library_id: i64) -> bool {
        self.active_library_imports.contains_key(&library_id)
    }

    /// Record a `(library_id, path)` right before Linlang deletes it on disk so
    /// echoed `Deleted` events from CloudDrive2 or local FS watchers are ignored
    /// only for the library whose catalog row is being removed.
    pub fn mark_recently_deleted_path(&self, library_id: i64, path: &std::path::Path) {
        record_recently_deleted_path_at(
            &self.recently_deleted_paths,
            library_id,
            path,
            Instant::now(),
            RECENTLY_DELETED_PATH_TTL,
        );
    }

    /// Clear a previously recorded delete suppression (used when deletion fails
    /// or when a new file is created at the same path within the TTL window).
    pub fn unmark_recently_deleted_path(&self, library_id: i64, path: &std::path::Path) {
        let key = canonical_delete_suppression_key(path);
        if !key.is_empty() {
            self.recently_deleted_paths.remove(&(library_id, key));
        }
    }

    /// Returns `true` if `(library_id, path)` was deleted by Linlang within the
    /// suppression TTL window.
    pub fn was_recently_deleted_by_app(&self, library_id: i64, path: &std::path::Path) -> bool {
        check_recently_deleted_path_at(
            &self.recently_deleted_paths,
            library_id,
            path,
            Instant::now(),
            RECENTLY_DELETED_PATH_TTL,
        )
    }

    /// Per-library mutex coordinating library scans with realtime TV orphan pruning.
    pub fn library_scan_lock(&self, library_id: i64) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(
            &*self
                .library_scan_locks
                .entry(library_id)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    pub fn mark_tv_orphan_prune_needed(&self, library_id: i64) {
        self.pending_tv_orphan_prunes.insert(library_id, ());
    }

    pub fn take_tv_orphan_prune_needed(&self, library_id: i64) -> bool {
        self.pending_tv_orphan_prunes.remove(&library_id).is_some()
    }

    pub fn notify_library_watchers(&self) {
        self.library_watchers_notify.notify_one();
    }

    pub fn notify_scheduled_tasks(&self) {
        self.scheduled_tasks_notify.notify_one();
    }

    pub fn notify_scrape_queue(&self) {
        self.scrape_queue_notify.notify_one();
    }

    /// Apply runtime [`EnhancementConfig`] concurrency limits live to all
    /// process-wide dynamic background gates.
    pub fn sync_enhancement_gates(&self, enhancements: &EnhancementConfig) {
        let sanitized = enhancements.clone().sanitized();
        self.background_probe_gate
            .set_limit(sanitized.media_info_concurrency);
        self.metadata_scrape_gate
            .set_limit(sanitized.metadata_scrape_concurrency);
        self.analysis_gate
            .set_limit(sanitized.marker_detection_concurrency);
    }

    pub fn register_job_cancellation(
        &self,
        key: impl Into<String>,
    ) -> (watch::Receiver<Option<CancelReason>>, JobCancelGuard) {
        self.job_cancellations.register(key)
    }

    pub fn cancel_job(&self, key: &str, reason: CancelReason) -> bool {
        self.job_cancellations.cancel(key, reason)
    }

    pub fn cancel_all_jobs(&self, reason: CancelReason) -> usize {
        self.job_cancellations.cancel_all(reason)
    }

    pub fn subscribe_job_shutdown(&self) -> watch::Receiver<bool> {
        self.job_cancellations.subscribe_shutdown()
    }

    pub fn track_active_job(&self) -> ActiveJobGuard {
        self.active_jobs.track()
    }

    pub async fn wait_for_active_jobs(&self, timeout: Duration) -> bool {
        self.active_jobs.wait_for_drain(timeout).await
    }

    pub fn track_claimed_task(&self, key: &str) {
        let active = self.track_active_job();
        let (cancel_rx, registration) = self.register_job_cancellation(format!("task:{key}"));
        self.claimed_tasks.insert(
            key.to_owned(),
            ClaimedTask {
                cancel_rx,
                _registration: registration,
                _active: active,
            },
        );
    }

    pub fn claimed_task_keys(&self) -> Vec<String> {
        self.claimed_tasks
            .iter()
            .map(|entry| entry.key().clone())
            .collect()
    }

    /// Only one of dispatch, enqueue failure, or shutdown can settle this claim.
    pub fn take_claimed_task(&self, key: &str) -> Option<ClaimedTask> {
        self.claimed_tasks.remove(key).map(|(_, claim)| claim)
    }

    /// Subscribe to the supervisor's registration without replacing it. A worker
    /// running independently owns its registration instead. Check the database
    /// once after registering to cover cancellation before task startup.
    pub fn register_task_cancellation(
        &self,
        key: impl Into<String>,
    ) -> (watch::Receiver<bool>, TaskCancellationGuard) {
        let key = key.into();
        let key = format!("task:{key}");
        let (mut reason, registration) = match self.job_cancellations.subscribe(&key) {
            Some(rx) => (rx, None),
            None => {
                let (rx, guard) = self.register_job_cancellation(key);
                (rx, Some(guard))
            }
        };
        let (tx, rx) = watch::channel(reason.borrow().is_some());
        let forwarder = tokio::spawn(async move {
            if reason.wait_for(Option::is_some).await.is_ok() {
                tx.send_replace(true);
            }
        });
        (
            rx,
            TaskCancellationGuard {
                _registration: registration,
                forwarder,
            },
        )
    }

    pub fn cancel_running_task(&self, key: &str) -> bool {
        self.cancel_job(&format!("task:{key}"), CancelReason::UserRequested)
    }
}

fn canonical_delete_suppression_key(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut out = String::with_capacity(raw.len());
    let mut prev_slash = false;
    for ch in raw.chars() {
        if ch == '/' {
            if prev_slash {
                continue;
            }
            prev_slash = true;
        } else {
            prev_slash = false;
        }
        out.push(ch);
    }
    while out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    out
}

pub(super) fn record_recently_deleted_path_at(
    map: &DashMap<(i64, String), Instant>,
    library_id: i64,
    path: &std::path::Path,
    now: Instant,
    ttl: Duration,
) {
    let key = canonical_delete_suppression_key(path);
    if key.is_empty() {
        return;
    }
    if map.len() >= RECENTLY_DELETED_PATH_LIMIT {
        map.retain(|_, recorded_at| now.saturating_duration_since(*recorded_at) <= ttl);
        if map.len() >= RECENTLY_DELETED_PATH_LIMIT {
            map.clear();
        }
    }
    map.insert((library_id, key), now);
}

pub(super) fn check_recently_deleted_path_at(
    map: &DashMap<(i64, String), Instant>,
    library_id: i64,
    path: &std::path::Path,
    now: Instant,
    ttl: Duration,
) -> bool {
    let key = canonical_delete_suppression_key(path);
    if key.is_empty() {
        return false;
    }
    let full_key = (library_id, key);
    let Some(entry) = map.get(&full_key) else {
        return false;
    };
    let recorded_at = *entry.value();
    drop(entry);
    if now.saturating_duration_since(recorded_at) <= ttl {
        true
    } else {
        map.remove_if(&full_key, |_, ts| *ts == recorded_at);
        false
    }
}
