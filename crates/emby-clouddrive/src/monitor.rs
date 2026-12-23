//! Real-time CloudDrive2 `PushMessage` file-system change monitor.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::{
    client::CloudDriveClient,
    models::ChangeMonitorStatusDto,
    path::PathResolver,
    proto::{FileSystemChange, FileSystemChangeType},
    service::RuntimeSnapshot,
};

pub const DEFAULT_INITIAL_BACKOFF: Duration = Duration::from_secs(5);
pub const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(60);
pub const DEFAULT_STABLE_CONNECTION_DURATION: Duration = Duration::from_secs(30);
const MAX_RECENT_ENTRIES: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloudFsChangeKind {
    Create,
    Delete,
    Rename,
}

impl CloudFsChangeKind {
    fn from_proto(value: FileSystemChangeType) -> Self {
        match value {
            FileSystemChangeType::Create => Self::Create,
            FileSystemChangeType::Delete => Self::Delete,
            FileSystemChangeType::Rename => Self::Rename,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Create => "Create",
            Self::Delete => "Delete",
            Self::Rename => "Rename",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudFsChange {
    pub kind: CloudFsChangeKind,
    pub is_directory: bool,
    pub server_paths: Vec<String>,
    pub new_server_paths: Vec<String>,
    /// Per-mount `(old_server_path, new_server_path)` pairs for `Rename` events
    /// where a single mount covers both source and destination.
    pub rename_pairs: Vec<(String, String)>,
}

#[derive(Default)]
struct MonitorState {
    enabled: bool,
    running: bool,
    connected: bool,
    changes_received: i64,
    paths_reported: i64,
    last_change_utc: Option<String>,
    last_error: Option<String>,
    recent: VecDeque<String>,
}

impl MonitorState {
    fn record(&mut self, entry: String) {
        let stamped = format!("{}  {entry}", Utc::now().format("%H:%M:%S"));
        self.recent.push_back(stamped);
        while self.recent.len() > MAX_RECENT_ENTRIES {
            self.recent.pop_front();
        }
    }
}

pub struct FileSystemChangeMonitor {
    state: Mutex<MonitorState>,
    initial_backoff: Duration,
    max_backoff: Duration,
    stable_connection_duration: Duration,
}

impl Default for FileSystemChangeMonitor {
    fn default() -> Self {
        Self::new(DEFAULT_INITIAL_BACKOFF, DEFAULT_MAX_BACKOFF)
    }
}

impl FileSystemChangeMonitor {
    pub fn new(initial_backoff: Duration, max_backoff: Duration) -> Self {
        Self {
            state: Mutex::new(MonitorState::default()),
            initial_backoff,
            max_backoff,
            stable_connection_duration: DEFAULT_STABLE_CONNECTION_DURATION,
        }
    }

    pub fn status(&self) -> ChangeMonitorStatusDto {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        ChangeMonitorStatusDto {
            enabled: guard.enabled,
            running: guard.running,
            connected: guard.connected,
            changes_received: guard.changes_received,
            paths_reported: guard.paths_reported,
            last_change_utc: guard.last_change_utc.clone(),
            last_error: guard.last_error.clone(),
            recent: guard.recent.iter().cloned().collect(),
        }
    }

    fn set_idle(&self, enabled: bool) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.enabled = enabled;
        guard.running = false;
        guard.connected = false;
        // Clear any stale error from a previously configured/enabled endpoint.
        guard.last_error = None;
    }

    fn set_connecting(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.enabled = true;
        guard.running = true;
        guard.connected = false;
    }

    fn set_connected(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.enabled = true;
        guard.running = true;
        guard.connected = true;
        guard.last_error = None;
    }

    fn set_disconnected(&self, error: Option<String>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.connected = false;
        if let Some(err) = error {
            guard.last_error = Some(err);
        }
    }

    #[expect(
        clippy::cognitive_complexity,
        reason = "subproject-3: separate cloud drive reconnect and event handling"
    )]
    pub(crate) async fn run(
        self: Arc<Self>,
        mut snapshot_rx: watch::Receiver<Arc<RuntimeSnapshot>>,
        tx: mpsc::Sender<CloudFsChange>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        let mut backoff = self.initial_backoff;

        loop {
            if *shutdown_rx.borrow() {
                break;
            }

            let snapshot = Arc::clone(&*snapshot_rx.borrow_and_update());
            let cfg = &snapshot.config;
            if !cfg.enable_library_refresh || !cfg.is_configured() {
                self.set_idle(cfg.enable_library_refresh);
                backoff = self.initial_backoff;
                tokio::select! {
                    _ = wait_shutdown(&mut shutdown_rx) => break,
                    changed = snapshot_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                }
                continue;
            }

            self.set_connecting();

            let client = match &snapshot.client {
                Ok(client) => Arc::clone(client),
                Err(error) => {
                    self.set_disconnected(Some(error.clone()));
                    match wait_backoff_or_signal(backoff, &mut snapshot_rx, &mut shutdown_rx).await
                    {
                        BackoffWake::Shutdown => break,
                        BackoffWake::Reconfigured => backoff = self.initial_backoff,
                        BackoffWake::Elapsed => backoff = (backoff * 2).min(self.max_backoff),
                    }
                    continue;
                }
            };

            // Refresh mount table cache on each fresh connect attempt so mount
            // changes made on CloudDrive2 are picked up cleanly.
            client.invalidate_mount_cache().await;

            let stream_result = tokio::select! {
                _ = wait_shutdown(&mut shutdown_rx) => break,
                changed = snapshot_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    backoff = self.initial_backoff;
                    continue;
                }
                res = client.open_push_stream() => res,
            };

            let (mut stream, used_token) = match stream_result {
                Ok((stream, used_token)) => {
                    // Only mark connected AFTER HTTP/gRPC-Web headers succeeded.
                    // Defer resetting backoff until a real push message arrives or
                    // the stream stays alive long enough to rule out immediate trailer errors.
                    self.set_connected();
                    info!(url = %cfg.redacted_url(), "Connected to CloudDrive2 file-system change stream");
                    (stream, used_token)
                }
                Err(error) => {
                    let message = error.to_string();
                    warn!(%message, backoff_secs = backoff.as_secs(), "CloudDrive2 push stream connect failed");
                    self.set_disconnected(Some(message));
                    match wait_backoff_or_signal(backoff, &mut snapshot_rx, &mut shutdown_rx).await
                    {
                        BackoffWake::Shutdown => break,
                        BackoffWake::Reconfigured => backoff = self.initial_backoff,
                        BackoffWake::Elapsed => backoff = (backoff * 2).min(self.max_backoff),
                    }
                    continue;
                }
            };

            let connected_at = Instant::now();
            let mut received_any_message = false;
            let mut reconfigured = false;
            let mut shutdown_requested = false;

            loop {
                tokio::select! {
                    _ = wait_shutdown(&mut shutdown_rx) => {
                        shutdown_requested = true;
                        break;
                    }
                    changed = snapshot_rx.changed() => {
                        if changed.is_err() {
                            shutdown_requested = true;
                        } else {
                            reconfigured = true;
                        }
                        break;
                    }
                    msg = stream.next_message() => {
                        match msg {
                            Ok(Some(push_msg)) => {
                                if !received_any_message {
                                    received_any_message = true;
                                    backoff = self.initial_backoff;
                                }
                                if push_msg.is_file_system_change()
                                    && let Some(change) = push_msg.file_system_change
                                {
                                    self.handle_change(&client, change, &tx).await;
                                }
                            }
                            Ok(None) => {
                                debug!("CloudDrive2 push stream closed by server; will reconnect");
                                self.set_disconnected(None);
                                break;
                            }
                            Err(error) => {
                                if error.is_auth_failure() {
                                    client.invalidate_jwt_if_matches(&used_token).await;
                                }
                                let message = error.to_string();
                                warn!(%message, "CloudDrive2 push stream error; will reconnect");
                                self.set_disconnected(Some(message));
                                break;
                            }
                        }
                    }
                }
            }

            if shutdown_requested {
                break;
            }
            if reconfigured {
                self.set_disconnected(None);
                backoff = self.initial_backoff;
                continue;
            }

            if received_any_message || connected_at.elapsed() >= self.stable_connection_duration {
                backoff = self.initial_backoff;
            }

            match wait_backoff_or_signal(backoff, &mut snapshot_rx, &mut shutdown_rx).await {
                BackoffWake::Shutdown => break,
                BackoffWake::Reconfigured => backoff = self.initial_backoff,
                BackoffWake::Elapsed => backoff = (backoff * 2).min(self.max_backoff),
            }
        }

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.running = false;
        guard.connected = false;
    }

    async fn handle_change(
        &self,
        client: &CloudDriveClient,
        change: FileSystemChange,
        tx: &mpsc::Sender<CloudFsChange>,
    ) {
        let kind = CloudFsChangeKind::from_proto(change.change_type);
        let mounts = match client.get_mount_points_cached().await {
            Ok(mounts) => mounts,
            Err(error) => {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.last_error = Some(format!("mount lookup failed: {error}"));
                return;
            }
        };

        let (server_paths, new_server_paths, rename_pairs) =
            match (kind, change.new_path.as_deref().filter(|p| !p.is_empty())) {
                (CloudFsChangeKind::Rename, Some(new_path)) => {
                    let mapping = PathResolver::cloud_rename_to_server_mapping(
                        &change.path,
                        new_path,
                        &mounts,
                        client.overrides(),
                    );
                    (mapping.old_paths, mapping.new_paths, mapping.pairs)
                }
                (_, maybe_new) => {
                    let old_paths = PathResolver::cloud_path_to_server_paths(
                        &change.path,
                        &mounts,
                        client.overrides(),
                    );
                    let new_paths = maybe_new
                        .map(|p| {
                            PathResolver::cloud_path_to_server_paths(p, &mounts, client.overrides())
                        })
                        .unwrap_or_default();
                    (old_paths, new_paths, Vec::new())
                }
            };

        let reported = (server_paths.len() + new_server_paths.len()) as i64;
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.changes_received += 1;
            guard.paths_reported += reported;
            guard.last_change_utc = Some(Utc::now().to_rfc3339());
            let summary = match (&kind, change.new_path.as_deref()) {
                (CloudFsChangeKind::Rename, Some(new_path)) => {
                    format!("Rename {} -> {}", change.path, new_path)
                }
                _ => format!("{} {}", kind.label(), change.path),
            };
            guard.record(summary);
        }

        if server_paths.is_empty() && new_server_paths.is_empty() {
            return;
        }

        let event = CloudFsChange {
            kind,
            is_directory: change.is_directory,
            server_paths,
            new_server_paths,
            rename_pairs,
        };
        if tx.send(event).await.is_err() {
            debug!("CloudDrive2 FS change consumer channel closed");
        }
    }
}

async fn wait_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    if *shutdown_rx.borrow() {
        return;
    }
    while shutdown_rx.changed().await.is_ok() {
        if *shutdown_rx.borrow() {
            return;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackoffWake {
    Shutdown,
    Reconfigured,
    Elapsed,
}

/// Sleeps for `delay` unless snapshot changes or shutdown fires. Distinguishes
/// live reconfiguration from timer expiry because `watch::Receiver::changed`
/// marks the snapshot seen before returning.
async fn wait_backoff_or_signal(
    delay: Duration,
    snapshot_rx: &mut watch::Receiver<Arc<RuntimeSnapshot>>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> BackoffWake {
    tokio::select! {
        _ = wait_shutdown(shutdown_rx) => BackoffWake::Shutdown,
        changed = snapshot_rx.changed() => {
            if changed.is_err() {
                BackoffWake::Shutdown
            } else {
                BackoffWake::Reconfigured
            }
        }
        _ = tokio::time::sleep(delay) => BackoffWake::Elapsed,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::{
        config::CloudDriveConfig,
        prefetch::PlaybackPrefetchService,
        proto::{FileSystemChangeType, MountPoint},
        test_mock::{MockServer, MockState},
    };

    fn test_snapshot(cfg: CloudDriveConfig, client: Arc<CloudDriveClient>) -> Arc<RuntimeSnapshot> {
        Arc::new(RuntimeSnapshot {
            config: cfg,
            client: Ok(client),
            prefetch: Arc::new(PlaybackPrefetchService::new()),
        })
    }

    #[tokio::test]
    async fn monitor_does_not_claim_connected_on_auth_failure_and_backs_off() {
        let state = MockState::new();
        state.push_fail_auth_count.store(100, Ordering::SeqCst);
        let server = MockServer::start(state.clone()).await;

        let cfg = CloudDriveConfig {
            cloud_drive_url: server.url.clone(),
            api_token: "valid-api-token".into(),
            enable_library_refresh: true,
            ..Default::default()
        };
        let client = Arc::new(CloudDriveClient::new(cfg.clone()).unwrap());
        let monitor = Arc::new(FileSystemChangeMonitor::new(
            Duration::from_millis(60),
            Duration::from_millis(240),
        ));

        let (_snap_tx, snap_rx) = watch::channel(test_snapshot(cfg, client));
        let (shut_tx, shut_rx) = watch::channel(false);
        let (tx, _rx) = mpsc::channel(16);

        let handle = tokio::spawn({
            let monitor = Arc::clone(&monitor);
            async move {
                monitor.run(snap_rx, tx, shut_rx).await;
            }
        });

        tokio::time::sleep(Duration::from_millis(140)).await;
        let status = monitor.status();
        assert!(
            !status.connected,
            "must not report connected on auth failure"
        );
        assert!(status.last_error.is_some());
        let calls = state.push_stream_calls.load(Ordering::SeqCst);
        assert!(
            calls <= 2,
            "exponential backoff should prevent rapid retries, saw {calls} attempts"
        );

        let _ = shut_tx.send(true);
        let _ = handle.await;
    }

    #[tokio::test]
    async fn monitor_emits_typed_changes_using_cached_mounts() {
        let state = MockState::new();
        *state.mounts.lock().unwrap() = vec![MountPoint {
            mount_path: "/CloudNAS".into(),
            source_dir: "/".into(),
            local_mount: true,
            read_only: false,
            is_mounted: true,
        }];
        let server = MockServer::start(state.clone()).await;

        let cfg = CloudDriveConfig {
            cloud_drive_url: server.url.clone(),
            api_token: "valid-api-token".into(),
            enable_library_refresh: true,
            path_prefix_overrides: "/CloudNAS=>/media".into(),
            ..Default::default()
        };
        let client = Arc::new(CloudDriveClient::new(cfg.clone()).unwrap());
        let monitor = Arc::new(FileSystemChangeMonitor::new(
            Duration::from_millis(20),
            Duration::from_millis(100),
        ));

        let (_snap_tx, snap_rx) = watch::channel(test_snapshot(cfg, client));
        let (shut_tx, shut_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::channel(16);

        let handle = tokio::spawn({
            let monitor = Arc::clone(&monitor);
            async move {
                monitor.run(snap_rx, tx, shut_rx).await;
            }
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !monitor.status().connected {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for monitor connect: {:?}",
                monitor.status()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        {
            let push_tx = state.push_tx.lock().unwrap().clone().unwrap();
            push_tx
                .send(MockState::encode_fs_change_frame(
                    FileSystemChangeType::Create,
                    false,
                    "/115/Movies/a.mkv",
                    None,
                ))
                .unwrap();
            push_tx
                .send(MockState::encode_fs_change_frame(
                    FileSystemChangeType::Delete,
                    false,
                    "/115/Movies/b.mkv",
                    None,
                ))
                .unwrap();
            push_tx
                .send(MockState::encode_fs_change_frame(
                    FileSystemChangeType::Rename,
                    true,
                    "/115/Movies/OldDir",
                    Some("/115/Movies/NewDir"),
                ))
                .unwrap();
        }

        let e1 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(e1.kind, CloudFsChangeKind::Create);
        assert!(!e1.is_directory);
        assert_eq!(e1.server_paths, vec!["/media/115/Movies/a.mkv"]);

        let e2 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(e2.kind, CloudFsChangeKind::Delete);
        assert_eq!(e2.server_paths, vec!["/media/115/Movies/b.mkv"]);

        let e3 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(e3.kind, CloudFsChangeKind::Rename);
        assert!(e3.is_directory);
        assert_eq!(e3.server_paths, vec!["/media/115/Movies/OldDir"]);
        assert_eq!(e3.new_server_paths, vec!["/media/115/Movies/NewDir"]);

        assert_eq!(
            state.get_mount_points_calls.load(Ordering::SeqCst),
            1,
            "mount table must be cached across multiple push events"
        );
        let status = monitor.status();
        assert_eq!(status.changes_received, 3);
        assert_eq!(status.paths_reported, 4);

        let _ = shut_tx.send(true);
        let _ = handle.await;
    }

    #[tokio::test]
    async fn monitor_invalidates_jwt_and_backs_off_when_trailer_returns_unauthenticated() {
        let state = MockState::new();
        state.valid_tokens.lock().unwrap().clear();
        *state.minted_tokens.lock().unwrap() = vec!["jwt-1".into(), "jwt-2".into()];
        state
            .push_fail_auth_via_trailer_count
            .store(1, Ordering::SeqCst);
        let server = MockServer::start(state.clone()).await;

        let cfg = CloudDriveConfig {
            cloud_drive_url: server.url.clone(),
            username: "alice".into(),
            password: "secret".into(),
            enable_library_refresh: true,
            ..Default::default()
        };
        let client = Arc::new(CloudDriveClient::new(cfg.clone()).unwrap());
        let monitor = Arc::new(FileSystemChangeMonitor::new(
            Duration::from_millis(30),
            Duration::from_millis(120),
        ));

        let (_snap_tx, snap_rx) = watch::channel(test_snapshot(cfg, client));
        let (shut_tx, shut_rx) = watch::channel(false);
        let (tx, _rx) = mpsc::channel(16);

        let handle = tokio::spawn({
            let monitor = Arc::clone(&monitor);
            async move {
                monitor.run(snap_rx, tx, shut_rx).await;
            }
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while state.get_token_calls.load(Ordering::SeqCst) < 2 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "monitor must invalidate cached JWT on trailer Unauthenticated and re-mint (get_token_calls={}, push_calls={}, status={:?})",
                state.get_token_calls.load(Ordering::SeqCst),
                state.push_stream_calls.load(Ordering::SeqCst),
                monitor.status(),
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let _ = shut_tx.send(true);
        let _ = handle.await;
    }

    #[tokio::test]
    async fn monitor_keeps_exponential_backoff_on_repeated_immediate_trailer_errors() {
        let state = MockState::new();
        state
            .push_fail_auth_via_trailer_count
            .store(100, Ordering::SeqCst);
        let server = MockServer::start(state.clone()).await;

        let cfg = CloudDriveConfig {
            cloud_drive_url: server.url.clone(),
            api_token: "valid-api-token".into(),
            enable_library_refresh: true,
            ..Default::default()
        };
        let client = Arc::new(CloudDriveClient::new(cfg.clone()).unwrap());
        let monitor = Arc::new(FileSystemChangeMonitor::new(
            Duration::from_millis(60),
            Duration::from_millis(240),
        ));

        let (_snap_tx, snap_rx) = watch::channel(test_snapshot(cfg, client));
        let (shut_tx, shut_rx) = watch::channel(false);
        let (tx, _rx) = mpsc::channel(16);

        let handle = tokio::spawn({
            let monitor = Arc::clone(&monitor);
            async move {
                monitor.run(snap_rx, tx, shut_rx).await;
            }
        });

        tokio::time::sleep(Duration::from_millis(140)).await;
        let calls = state.push_stream_calls.load(Ordering::SeqCst);
        assert!(
            calls <= 2,
            "immediate trailer failure must NOT reset backoff to 60ms, saw {calls} attempts"
        );

        let _ = shut_tx.send(true);
        let _ = handle.await;
    }

    #[tokio::test]
    async fn monitor_resets_backoff_on_live_reload_and_clears_error_when_url_cleared() {
        let state = MockState::new();
        state.push_fail_auth_count.store(100, Ordering::SeqCst);
        let server = MockServer::start(state.clone()).await;

        let bad_cfg = CloudDriveConfig {
            cloud_drive_url: server.url.clone(),
            api_token: "valid-api-token".into(),
            enable_library_refresh: true,
            ..Default::default()
        };
        let bad_client = Arc::new(CloudDriveClient::new(bad_cfg.clone()).unwrap());
        let monitor = Arc::new(FileSystemChangeMonitor::new(
            Duration::from_millis(80),
            Duration::from_millis(2_000),
        ));

        let (snap_tx, snap_rx) = watch::channel(test_snapshot(bad_cfg.clone(), bad_client));
        let (shut_tx, shut_rx) = watch::channel(false);
        let (tx, _rx) = mpsc::channel(16);

        let handle = tokio::spawn({
            let monitor = Arc::clone(&monitor);
            async move {
                monitor.run(snap_rx, tx, shut_rx).await;
            }
        });

        // Wait for 2 failures so backoff escalates beyond initial_backoff (80ms -> 160ms -> 320ms).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while state.push_stream_calls.load(Ordering::SeqCst) < 2 {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(monitor.status().last_error.is_some());

        // 1. Live-reload with a new config while monitor is sleeping in backoff:
        //    backoff must reset to initial_backoff (80ms), so 2 attempts on the
        //    new failing server happen quickly (< 260ms) instead of sleeping 320ms+.
        let state2 = MockState::new();
        state2.push_fail_auth_count.store(100, Ordering::SeqCst);
        let server2 = MockServer::start(state2.clone()).await;
        let cfg2 = CloudDriveConfig {
            cloud_drive_url: server2.url.clone(),
            api_token: "valid-api-token".into(),
            enable_library_refresh: true,
            ..Default::default()
        };
        let client2 = Arc::new(CloudDriveClient::new(cfg2.clone()).unwrap());
        let _ = snap_tx.send(test_snapshot(cfg2, client2));

        let reload_start = tokio::time::Instant::now();
        while state2.push_stream_calls.load(Ordering::SeqCst) < 2 {
            assert!(
                reload_start.elapsed() < Duration::from_millis(280),
                "backoff did not reset after live reload during backoff sleep (calls={})",
                state2.push_stream_calls.load(Ordering::SeqCst)
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // 2. Clearing CloudDriveUrl while EnableLibraryRefresh stays true must
        //    clear stale last_error in /CloudDrive/Status.
        let cleared_cfg = CloudDriveConfig {
            cloud_drive_url: String::new(),
            enable_library_refresh: true,
            ..Default::default()
        };
        let _ = snap_tx.send(Arc::new(RuntimeSnapshot {
            config: cleared_cfg,
            client: Err("CloudDrive2 URL is not configured.".into()),
            prefetch: Arc::new(PlaybackPrefetchService::new()),
        }));
        let clear_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while monitor.status().running {
            assert!(tokio::time::Instant::now() < clear_deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            monitor.status().last_error,
            None,
            "clearing CloudDriveUrl must clear stale last_error even when EnableLibraryRefresh=true"
        );

        let _ = shut_tx.send(true);
        let _ = handle.await;
    }
}
