//! Mount anomaly protection and scan-time safety guards.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) const MOUNT_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const MOUNT_PROBE_FAILURE_BACKOFF: Duration = Duration::from_secs(30);
pub(crate) const REALTIME_DELETE_BURST_WINDOW: Duration = Duration::from_secs(10 * 60);
pub(crate) const REALTIME_DELETE_CIRCUIT_COOLDOWN: Duration = Duration::from_secs(10 * 60);
const MAX_RECENT_DELETES: usize = 65_536;

pub(crate) struct MountProtectionState {
    pub(crate) probe_backoff: MountProbeBackoff,
    pub(crate) delete_breaker: RealtimeDeleteCircuitBreaker,
}

impl MountProtectionState {
    pub(crate) fn new() -> Self {
        Self {
            probe_backoff: MountProbeBackoff::new(),
            delete_breaker: RealtimeDeleteCircuitBreaker::new(),
        }
    }
}

pub(crate) struct MountProbeBackoff {
    backoff: Duration,
    unhealthy_until: HashMap<PathBuf, Instant>,
}

impl MountProbeBackoff {
    pub(crate) fn new() -> Self {
        Self::with_backoff(MOUNT_PROBE_FAILURE_BACKOFF)
    }

    pub(crate) fn with_backoff(backoff: Duration) -> Self {
        Self {
            backoff,
            unhealthy_until: HashMap::new(),
        }
    }

    pub(crate) fn is_backed_off(&mut self, root: &Path, now: Instant) -> bool {
        match self.unhealthy_until.get(root) {
            Some(&until) if now < until => true,
            Some(_) => {
                self.reset_root(root);
                false
            }
            None => false,
        }
    }

    pub(crate) fn is_path_backed_off(&mut self, path: &Path, now: Instant) -> bool {
        self.unhealthy_until.retain(|_, until| now < *until);
        self.unhealthy_until
            .keys()
            .any(|root| path.starts_with(root))
    }

    pub(crate) fn record_failure(&mut self, root: &Path, now: Instant) {
        self.unhealthy_until
            .insert(root.to_path_buf(), now + self.backoff);
    }

    pub(crate) fn reset_root(&mut self, root: &Path) {
        self.unhealthy_until.remove(root);
    }
}

#[derive(Default)]
struct LibraryDeleteWindow {
    recent_deletes: VecDeque<Instant>,
    tripped_until: Option<Instant>,
}

impl LibraryDeleteWindow {
    fn prune(&mut self, now: Instant, window: Duration) {
        while self
            .recent_deletes
            .front()
            .is_some_and(|&deleted| now.saturating_duration_since(deleted) >= window)
        {
            self.recent_deletes.pop_front();
        }
        if self.tripped_until.is_some_and(|until| now >= until) {
            self.tripped_until = None;
        }
    }
}

pub(crate) struct RealtimeDeleteCircuitBreaker {
    window: Duration,
    cooldown: Duration,
    libraries: HashMap<i64, LibraryDeleteWindow>,
}

impl RealtimeDeleteCircuitBreaker {
    pub(crate) fn new() -> Self {
        Self::with_durations(
            REALTIME_DELETE_BURST_WINDOW,
            REALTIME_DELETE_CIRCUIT_COOLDOWN,
        )
    }

    pub(crate) fn with_durations(window: Duration, cooldown: Duration) -> Self {
        Self {
            window,
            cooldown,
            libraries: HashMap::new(),
        }
    }

    pub(crate) fn is_tripped(&mut self, library_id: i64, now: Instant) -> bool {
        let Some(history) = self.libraries.get_mut(&library_id) else {
            return false;
        };
        history.prune(now, self.window);
        history.tripped_until.is_some()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn check_next_delete(
        &mut self,
        library_id: i64,
        current_existing_count: usize,
        additional_missing: usize,
        min_items: usize,
        max_ratio_percent: u8,
        allow_mass_delete: bool,
        now: Instant,
    ) -> Result<(), String> {
        let history = self.libraries.entry(library_id).or_default();
        history.prune(now, self.window);
        if !allow_mass_delete && history.tripped_until.is_some() {
            return Err("Realtime delete circuit breaker is in cooldown".into());
        }

        // Never approve a new batch from a potentially truncated window.
        // Already approved descendants can still finish recording their deletes.
        if !allow_mass_delete && history.recent_deletes.len() == MAX_RECENT_DELETES {
            history.tripped_until = Some(now + self.cooldown);
            return Err("Realtime deletion history is at capacity".into());
        }

        self.evaluate_full_scan_reconcile(
            library_id,
            current_existing_count,
            current_existing_count.saturating_sub(additional_missing),
            additional_missing,
            min_items,
            max_ratio_percent,
            allow_mass_delete,
            now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn evaluate_full_scan_reconcile(
        &mut self,
        library_id: i64,
        current_existing_count: usize,
        discovered_count: usize,
        missing_count: usize,
        min_items: usize,
        max_ratio_percent: u8,
        allow_mass_delete: bool,
        now: Instant,
    ) -> Result<(), String> {
        let history = self.libraries.entry(library_id).or_default();
        history.prune(now, self.window);
        if !allow_mass_delete && missing_count > 0 && history.tripped_until.is_some() {
            return Err("Realtime delete circuit breaker is in cooldown".into());
        }

        // Restore both counts to their pre-burst baseline. Otherwise realtime
        // removals could drop the remaining catalog below the minimum size.
        let deleted_in_window = history.recent_deletes.len();
        let effective_existing = current_existing_count.saturating_add(deleted_in_window);
        let effective_missing = missing_count.saturating_add(deleted_in_window);
        let result = evaluate_reconcile_delete_protection(
            effective_existing,
            discovered_count,
            effective_missing,
            min_items,
            max_ratio_percent,
            allow_mass_delete,
        );
        if result.is_err() {
            history.tripped_until = Some(now + self.cooldown);
        }
        result
    }

    pub(crate) fn record_deleted(&mut self, library_id: i64, now: Instant) {
        let history = self.libraries.entry(library_id).or_default();
        history.prune(now, self.window);
        if history.recent_deletes.len() == MAX_RECENT_DELETES {
            history.recent_deletes.pop_front();
        }
        history.recent_deletes.push_back(now);
    }

    pub(crate) fn reset_library(&mut self, library_id: i64) {
        self.libraries.remove(&library_id);
    }
}

pub(crate) fn library_option_bool(options: &serde_json::Value, key: &str, default: bool) -> bool {
    options
        .get(key)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(default)
}

pub(crate) fn should_extract_media_info_during_scan(
    skip_enrichment: bool,
    options: &serde_json::Value,
) -> bool {
    !skip_enrichment
        && library_option_bool(options, "LinlangExtractMediaInfoDuringLibraryScan", false)
}

pub(crate) fn library_mount_sentinel_file(options: &serde_json::Value) -> Option<String> {
    options
        .get("LinlangMountSentinelFile")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

pub(crate) fn configured_library_root_paths(paths: &serde_json::Value) -> Vec<PathBuf> {
    let mut configured: Vec<PathBuf> = paths
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default();
    configured.sort_by(|left, right| {
        left.components()
            .count()
            .cmp(&right.components().count())
            .then_with(|| left.cmp(right))
    });
    let mut library_paths = Vec::with_capacity(configured.len());
    for path in configured {
        if !library_paths
            .iter()
            .any(|parent: &PathBuf| path.starts_with(parent))
        {
            library_paths.push(path);
        }
    }
    library_paths
}

pub(crate) fn validate_sentinel_file_name(name: &str) -> Result<&Path, String> {
    let path = Path::new(name);
    let mut components = path.components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(_)), None) => Ok(path),
        _ => Err(format!(
            "Invalid LinlangMountSentinelFile '{name}': must be a single file name without path separators"
        )),
    }
}

pub(crate) async fn run_mount_probe_with_timeout<T, F>(
    timeout: Duration,
    description: &str,
    fut: F,
) -> io::Result<T>
where
    F: Future<Output = io::Result<T>>,
{
    tokio::time::timeout(timeout, fut).await.map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{description} timed out after {timeout:?}"),
        )
    })?
}

pub(crate) async fn check_library_mount_health(
    library_paths: &[PathBuf],
    sentinel_file: Option<&str>,
) -> Result<(), String> {
    check_library_mount_health_with_timeout(library_paths, sentinel_file, MOUNT_PROBE_TIMEOUT).await
}

pub(crate) async fn check_library_mount_health_with_timeout(
    library_paths: &[PathBuf],
    sentinel_file: Option<&str>,
    timeout: Duration,
) -> Result<(), String> {
    let sentinel_name = sentinel_file.map(validate_sentinel_file_name).transpose()?;
    for root in library_paths {
        let metadata =
            run_mount_probe_with_timeout(timeout, "root metadata", tokio::fs::metadata(root))
                .await
                .map_err(|error| {
                    format!("Library root '{}' is inaccessible: {error}", root.display())
                })?;
        if !metadata.is_dir() {
            return Err(format!(
                "Library root '{}' is not a directory",
                root.display()
            ));
        }
        if let Some(sentinel) = sentinel_name {
            let sentinel_path = root.join(sentinel);
            run_mount_probe_with_timeout(
                timeout,
                "sentinel metadata",
                tokio::fs::metadata(&sentinel_path),
            )
            .await
            .map_err(|error| {
                format!(
                    "Mount sentinel '{}' missing under library root '{}': {error}",
                    sentinel.display(),
                    root.display()
                )
            })?;
        }
    }
    Ok(())
}

pub(crate) async fn root_directory_is_empty(root: &Path) -> io::Result<bool> {
    root_directory_is_empty_with_timeout(root, MOUNT_PROBE_TIMEOUT).await
}

pub(crate) async fn root_directory_is_empty_with_timeout(
    root: &Path,
    timeout: Duration,
) -> io::Result<bool> {
    run_mount_probe_with_timeout(timeout, "root directory read", async {
        let mut entries = tokio::fs::read_dir(root).await?;
        Ok(entries.next_entry().await?.is_none())
    })
    .await
}

pub(crate) async fn probe_path_exists(path: &Path) -> io::Result<bool> {
    probe_path_exists_with_timeout(MOUNT_PROBE_TIMEOUT, tokio::fs::try_exists(path)).await
}

pub(crate) async fn probe_path_exists_with_timeout<F>(timeout: Duration, fut: F) -> io::Result<bool>
where
    F: Future<Output = io::Result<bool>>,
{
    run_mount_probe_with_timeout(timeout, "path existence check", fut).await
}

pub(crate) async fn probe_metadata(path: &Path) -> io::Result<std::fs::Metadata> {
    run_mount_probe_with_timeout(MOUNT_PROBE_TIMEOUT, "metadata", tokio::fs::metadata(path)).await
}

pub(crate) async fn probe_symlink_metadata(path: &Path) -> io::Result<std::fs::Metadata> {
    probe_symlink_metadata_with_timeout(path, MOUNT_PROBE_TIMEOUT).await
}

pub(crate) async fn probe_symlink_metadata_with_timeout(
    path: &Path,
    timeout: Duration,
) -> io::Result<std::fs::Metadata> {
    run_mount_probe_with_timeout(
        timeout,
        "symlink metadata",
        tokio::fs::symlink_metadata(path),
    )
    .await
}

pub(crate) async fn count_library_physical_versions(
    pool: &emby_db::PgPool,
    library_id: i64,
) -> anyhow::Result<usize> {
    Ok(emby_db::repo::items::count_library_physical_versions(pool, library_id).await?)
}

/// Evaluates whether a full-library deletion pass should be blocked to guard
/// against detached FUSE/CD2/network mounts that appear as empty or truncated
/// directories without returning filesystem I/O errors.
pub(crate) fn evaluate_reconcile_delete_protection(
    existing_db_count: usize,
    discovered_count: usize,
    missing_count: usize,
    min_items: usize,
    max_ratio_percent: u8,
    allow_mass_delete: bool,
) -> Result<(), String> {
    if allow_mass_delete || missing_count == 0 || existing_db_count < min_items {
        return Ok(());
    }
    if discovered_count == 0 {
        return Err(format!(
            "scan discovered 0 files for a library with {existing_db_count} existing items (threshold >= {min_items}); likely detached mount"
        ));
    }
    let max_ratio = usize::from(max_ratio_percent.min(100));
    if max_ratio < 100
        && missing_count.saturating_mul(100) > existing_db_count.saturating_mul(max_ratio)
    {
        return Err(format!(
            "reconcile would delete {missing_count}/{existing_db_count} items (exceeds {max_ratio}% safety ceiling; set LinlangAllowMassDelete=true or adjust SCAN_DELETE_PROTECT_MAX_RATIO_PERCENT to override)"
        ));
    }
    Ok(())
}
