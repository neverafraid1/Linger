//! Top-level [`CloudDriveService`] facade coordinating atomic live config
//! snapshots, client caching, the file-system change monitor, and playback prefetch.

use std::sync::{Arc, Mutex as StdMutex};

use serde::Serialize;
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};

use crate::{
    client::CloudDriveClient,
    config::CloudDriveConfig,
    models::{
        ChangeMonitorStatusDto, CloudAccountsDto, CloudDriveInfoDto, DirectPlaybackResultDto,
        NotifyFolderResultDto, PathMappingDto, PathMappingsDto, PrefetchStatusDto,
        ResolveResultDto,
    },
    monitor::{CloudFsChange, FileSystemChangeMonitor},
    path::apply_prefix_overrides,
    prefetch::{PlaybackInstanceKey, PlaybackPrefetchService},
};

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct TestConnectionResult {
    pub ok: bool,
    pub connected: bool,
    pub authenticated: bool,
    pub system_ready: bool,
    pub account_name: String,
    pub mount_count: usize,
    pub mappings: Vec<PathMappingDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Atomic runtime bundle published through a single `watch` channel so config,
/// HTTP client, and prefetch state never skew across live reloads.
pub(crate) struct RuntimeSnapshot {
    pub(crate) config: CloudDriveConfig,
    pub(crate) client: Result<Arc<CloudDriveClient>, String>,
    pub(crate) prefetch: Arc<PlaybackPrefetchService>,
}

pub struct CloudDriveService {
    snapshot_tx: watch::Sender<Arc<RuntimeSnapshot>>,
    reconfigure_lock: StdMutex<()>,
    config_update_lock: AsyncMutex<()>,
    monitor: Arc<FileSystemChangeMonitor>,
}

fn build_client(config: &CloudDriveConfig) -> Result<Arc<CloudDriveClient>, String> {
    if !config.is_configured() {
        return Err("CloudDrive2 URL is not configured.".into());
    }
    CloudDriveClient::new(config.clone())
        .map(Arc::new)
        .map_err(|error| error.to_string())
}

impl CloudDriveService {
    pub fn new(config: CloudDriveConfig) -> Arc<Self> {
        let sanitized = config.sanitized();
        let initial_client = build_client(&sanitized);
        let initial_snapshot = Arc::new(RuntimeSnapshot {
            config: sanitized,
            client: initial_client,
            prefetch: Arc::new(PlaybackPrefetchService::new()),
        });
        let (snapshot_tx, _snapshot_rx) = watch::channel(initial_snapshot);
        Arc::new(Self {
            snapshot_tx,
            reconfigure_lock: StdMutex::new(()),
            config_update_lock: AsyncMutex::new(()),
            monitor: Arc::new(FileSystemChangeMonitor::default()),
        })
    }

    fn snapshot(&self) -> Arc<RuntimeSnapshot> {
        Arc::clone(&*self.snapshot_tx.borrow())
    }

    /// Serializes read-merge-persist-reconfigure updates from HTTP handlers.
    pub fn config_update_lock(&self) -> &AsyncMutex<()> {
        &self.config_update_lock
    }

    pub fn config(&self) -> CloudDriveConfig {
        self.snapshot().config.clone()
    }

    pub fn reconfigure(&self, config: CloudDriveConfig) {
        let sanitized = config.sanitized();
        let next_client = build_client(&sanitized);

        let retired = {
            let _guard = self
                .reconfigure_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let old = self.snapshot();
            let same_endpoint = sanitized.is_configured()
                && old.config.is_configured()
                && old.config.connection_identity() == sanitized.connection_identity();

            let (next_prefetch, retired) = if same_endpoint {
                (Arc::clone(&old.prefetch), None)
            } else {
                let old_clouds = old.prefetch.drain_all_cloud_paths();
                let cleanup = match (&old.client, old_clouds.is_empty()) {
                    (Ok(old_client), false) => Some((
                        Arc::clone(&old.prefetch),
                        Arc::clone(old_client),
                        old_clouds,
                    )),
                    _ => None,
                };
                (Arc::new(PlaybackPrefetchService::new()), cleanup)
            };

            let next_snapshot = Arc::new(RuntimeSnapshot {
                config: sanitized,
                client: next_client,
                prefetch: next_prefetch,
            });
            self.snapshot_tx.send_replace(next_snapshot);
            retired
        };

        // Release any active cloud readers from the previous CloudDrive2 instance
        // using the OLD client so they are never sent to the newly configured server.
        if let Some((old_prefetch, old_client, old_clouds)) = retired
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(async move {
                old_prefetch.complete_stopped(&old_client, old_clouds).await;
            });
        }
    }

    pub fn client(&self) -> Result<Arc<CloudDriveClient>, String> {
        self.snapshot().client.clone()
    }

    pub fn start_monitor(
        self: &Arc<Self>,
        tx: mpsc::Sender<CloudFsChange>,
        shutdown_rx: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let monitor = Arc::clone(&self.monitor);
        let snapshot_rx = self.snapshot_tx.subscribe();
        tokio::spawn(async move {
            monitor.run(snapshot_rx, tx, shutdown_rx).await;
        })
    }

    pub fn monitor_status(&self) -> ChangeMonitorStatusDto {
        self.monitor.status()
    }

    pub fn prefetch_status(&self) -> PrefetchStatusDto {
        let snap = self.snapshot();
        snap.prefetch.status(&snap.config)
    }

    pub async fn get_info(&self, plugin_version: &str, server_kind: &str) -> CloudDriveInfoDto {
        let snap = self.snapshot();
        match &snap.client {
            Ok(client) => client.get_info(plugin_version, server_kind).await,
            Err(error) => CloudDriveInfoDto {
                plugin_version: plugin_version.to_string(),
                server_kind: server_kind.to_string(),
                cloud_drive_url: snap.config.redacted_url(),
                connected: false,
                authenticated: false,
                cloud_drive_version: String::new(),
                account_name: String::new(),
                error: Some(error.clone()),
            },
        }
    }

    pub async fn get_path_mappings(&self) -> PathMappingsDto {
        let snap = self.snapshot();
        match &snap.client {
            Ok(client) => client.get_path_mappings().await,
            Err(error) => PathMappingsDto {
                mappings: Vec::new(),
                error: Some(error.clone()),
            },
        }
    }

    pub async fn get_cloud_accounts(&self) -> CloudAccountsDto {
        let snap = self.snapshot();
        match &snap.client {
            Ok(client) => client.get_cloud_accounts().await,
            Err(error) => CloudAccountsDto {
                clouds: Vec::new(),
                error: Some(error.clone()),
            },
        }
    }

    pub async fn resolve_path(&self, server_path: &str) -> ResolveResultDto {
        if server_path.trim().is_empty() {
            return ResolveResultDto {
                found: false,
                cloud_path: None,
                size: 0,
                error: Some("Path is required.".into()),
            };
        }
        let snap = self.snapshot();
        match &snap.client {
            Ok(client) => client.resolve_path(server_path).await,
            Err(error) => ResolveResultDto {
                found: false,
                cloud_path: None,
                size: 0,
                error: Some(error.clone()),
            },
        }
    }

    pub async fn notify_folder_changed(&self, path: &str) -> NotifyFolderResultDto {
        if path.trim().is_empty() {
            return NotifyFolderResultDto {
                refreshed: false,
                cloud_path: None,
                error: Some("Path is required.".into()),
            };
        }
        let snap = self.snapshot();
        match &snap.client {
            Ok(client) => client.notify_folder_changed(path).await,
            Err(error) => NotifyFolderResultDto {
                refreshed: false,
                cloud_path: None,
                error: Some(error.clone()),
            },
        }
    }

    pub async fn mark_direct(
        &self,
        auth_session_id: &str,
        server_path: &str,
        direct: bool,
    ) -> DirectPlaybackResultDto {
        let snap = self.snapshot();
        let client = snap.client.as_deref().ok();
        snap.prefetch
            .mark_direct(client, auth_session_id, server_path, direct)
            .await
    }

    /// Synchronously register a playback start on the current snapshot and spawn
    /// the network prefetch RPC without blocking the HTTP handler.
    pub fn spawn_playback_start(
        &self,
        auth_session_id: String,
        play_session_id: Option<String>,
        server_path: String,
    ) {
        let snap = self.snapshot();
        if !snap.config.enable_playback_prefetch || !snap.config.is_configured() {
            return;
        }
        let Ok(client) = snap.client.as_ref().map(Arc::clone) else {
            return;
        };
        let key = PlaybackInstanceKey::new(auth_session_id, play_session_id.as_deref());
        let Some(token) = snap.prefetch.begin_start(&snap.config, key, &server_path) else {
            return;
        };
        tokio::spawn(async move {
            snap.prefetch
                .complete_start(&client, &snap.config, token)
                .await;
        });
    }

    /// Synchronously touch/register a playback progress heartbeat and spawn only
    /// when a resolve or >= 90% next-file prefetch is required.
    pub fn spawn_playback_progress(
        &self,
        auth_session_id: String,
        play_session_id: Option<String>,
        server_path: String,
        position_ticks: i64,
        run_time_ticks: Option<i64>,
    ) {
        let snap = self.snapshot();
        if !snap.config.enable_playback_prefetch || !snap.config.is_configured() {
            return;
        }
        let Ok(client) = snap.client.as_ref().map(Arc::clone) else {
            return;
        };
        let key = PlaybackInstanceKey::new(auth_session_id, play_session_id.as_deref());
        let Some(action) = snap.prefetch.begin_progress(
            &snap.config,
            key,
            &server_path,
            position_ticks,
            run_time_ticks,
        ) else {
            return;
        };
        tokio::spawn(async move {
            snap.prefetch
                .complete_progress(&client, &snap.config, action)
                .await;
        });
    }

    /// Synchronously detach the stopped playback instance and spawn cloud reader
    /// cancellation/closure only for paths whose active refcount dropped to 0.
    pub fn spawn_playback_stopped(
        &self,
        auth_session_id: String,
        play_session_id: Option<String>,
        server_path: Option<String>,
    ) {
        let snap = self.snapshot();
        let key = PlaybackInstanceKey::new(auth_session_id, play_session_id.as_deref());
        let released = snap.prefetch.begin_stopped(&key, server_path.as_deref());
        if released.is_empty() {
            return;
        }
        let Ok(client) = snap.client.as_ref().map(Arc::clone) else {
            return;
        };
        tokio::spawn(async move {
            snap.prefetch.complete_stopped(&client, released).await;
        });
    }

    pub async fn on_playback_start(
        &self,
        auth_session_id: String,
        play_session_id: Option<String>,
        server_path: String,
    ) {
        let snap = self.snapshot();
        if !snap.config.enable_playback_prefetch || !snap.config.is_configured() {
            return;
        }
        let Ok(client) = snap.client.as_ref().map(Arc::clone) else {
            return;
        };
        let key = PlaybackInstanceKey::new(auth_session_id, play_session_id.as_deref());
        snap.prefetch
            .on_playback_start(&client, &snap.config, key, &server_path)
            .await;
    }

    pub async fn on_playback_progress(
        &self,
        auth_session_id: String,
        play_session_id: Option<String>,
        server_path: String,
        position_ticks: i64,
        run_time_ticks: Option<i64>,
    ) {
        let snap = self.snapshot();
        if !snap.config.enable_playback_prefetch || !snap.config.is_configured() {
            return;
        }
        let Ok(client) = snap.client.as_ref().map(Arc::clone) else {
            return;
        };
        let key = PlaybackInstanceKey::new(auth_session_id, play_session_id.as_deref());
        snap.prefetch
            .on_playback_progress(
                &client,
                &snap.config,
                key,
                &server_path,
                position_ticks,
                run_time_ticks,
            )
            .await;
    }

    pub async fn on_playback_stopped(
        &self,
        auth_session_id: String,
        play_session_id: Option<String>,
        server_path: Option<String>,
    ) {
        let snap = self.snapshot();
        let client = snap.client.as_deref().ok();
        let key = PlaybackInstanceKey::new(auth_session_id, play_session_id.as_deref());
        snap.prefetch
            .on_playback_stopped(client, &key, server_path.as_deref())
            .await;
    }

    pub async fn sweep_stale_prefetch_sessions(&self) {
        let snap = self.snapshot();
        let client = snap.client.as_deref().ok();
        snap.prefetch.sweep_stale_sessions(client).await;
    }

    pub async fn test_connection(config: CloudDriveConfig) -> TestConnectionResult {
        let sanitized = config.sanitized();
        let client = match CloudDriveClient::new(sanitized) {
            Ok(client) => client,
            Err(error) => {
                return TestConnectionResult {
                    error: Some(error.to_string()),
                    ..Default::default()
                };
            }
        };

        let mut result = TestConnectionResult::default();
        match client.get_system_info().await {
            Ok(sys) => {
                result.connected = true;
                result.system_ready = sys.system_ready;
                result.account_name = sys.user_name;
            }
            Err(error) => {
                result.error = Some(error.to_string());
                return result;
            }
        }

        match client.get_mount_points_fresh().await {
            Ok(mounts) => {
                result.authenticated = true;
                result.ok = true;
                result.mount_count = mounts.len();
                result.mappings = mounts
                    .into_iter()
                    .filter(|m| !m.mount_path.is_empty() && !m.source_dir.is_empty())
                    .map(|m| PathMappingDto {
                        server_prefix: apply_prefix_overrides(&m.mount_path, client.overrides()),
                        cloud_path: m.source_dir,
                        is_mounted: m.is_mounted,
                        local_mount: m.local_mount,
                        read_only: m.read_only,
                    })
                    .collect();
            }
            Err(error) => {
                result.error = Some(error.to_string());
            }
        }

        result
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{
        proto::MountPoint,
        test_mock::{MockCloudFile, MockServer, MockState},
    };

    #[tokio::test]
    async fn service_hot_reconfigure_connects_and_disables_monitor_and_tests_connection() {
        let state = MockState::new();
        *state.mounts.lock().unwrap() = vec![MountPoint {
            mount_path: "/CloudNAS".into(),
            source_dir: "/".into(),
            local_mount: true,
            read_only: false,
            is_mounted: true,
        }];
        let server = MockServer::start(state.clone()).await;

        let service = CloudDriveService::new(CloudDriveConfig::default());
        let (tx, _rx) = mpsc::channel(16);
        let (shut_tx, shut_rx) = watch::channel(false);
        let handle = service.start_monitor(tx, shut_rx);

        let info = service.get_info("0.1.0", "Emby").await;
        assert!(!info.connected);
        assert!(info.error.is_some());

        let live_cfg = CloudDriveConfig {
            cloud_drive_url: server.url.clone(),
            api_token: "valid-api-token".into(),
            enable_library_refresh: true,
            enable_playback_prefetch: true,
            ..Default::default()
        };
        service.reconfigure(live_cfg.clone());

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !service.monitor_status().connected {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let mut disabled = live_cfg.clone();
        disabled.enable_library_refresh = false;
        service.reconfigure(disabled);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while service.monitor_status().connected || service.monitor_status().running {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let tested = CloudDriveService::test_connection(live_cfg).await;
        assert!(tested.ok);
        assert!(tested.connected);
        assert!(tested.authenticated);
        assert_eq!(tested.mount_count, 1);

        let _ = shut_tx.send(true);
        let _ = handle.await;
    }

    #[tokio::test]
    async fn reconfigure_switching_cd2_endpoint_closes_old_readers_on_old_server_only() {
        let state_a = MockState::new();
        *state_a.mounts.lock().unwrap() = vec![MountPoint {
            mount_path: "/CloudNAS".into(),
            source_dir: "/".into(),
            local_mount: true,
            read_only: false,
            is_mounted: true,
        }];
        state_a.files.lock().unwrap().push(MockCloudFile {
            name: "A.mkv".into(),
            full_path: "/115/Movies/A.mkv".into(),
            size: 50 * 1024 * 1024,
            is_dir: false,
            cloud_api: None,
        });
        let server_a = MockServer::start(state_a.clone()).await;

        let state_b = MockState::new();
        *state_b.mounts.lock().unwrap() = vec![MountPoint {
            mount_path: "/CloudNAS".into(),
            source_dir: "/".into(),
            local_mount: true,
            read_only: false,
            is_mounted: true,
        }];
        let server_b = MockServer::start(state_b.clone()).await;

        let service = CloudDriveService::new(CloudDriveConfig {
            cloud_drive_url: server_a.url.clone(),
            api_token: "valid-api-token".into(),
            enable_playback_prefetch: true,
            ..Default::default()
        });

        service
            .on_playback_start(
                "sess-1".into(),
                Some("play-1".into()),
                "/CloudNAS/115/Movies/A.mkv".into(),
            )
            .await;
        assert_eq!(state_a.prefetches.lock().unwrap().len(), 1);

        // Switch service from Server A to Server B!
        service.reconfigure(CloudDriveConfig {
            cloud_drive_url: server_b.url.clone(),
            api_token: "valid-api-token".into(),
            enable_playback_prefetch: true,
            ..Default::default()
        });

        // Old reader MUST be closed on Server A (async cleanup spawned during reconfigure)
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while state_a.closed_readers.lock().unwrap().is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "expected old Server A reader to be closed on endpoint switch"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            state_a.closed_readers.lock().unwrap().as_slice(),
            &["/115/Movies/A.mkv".to_string()]
        );

        // Stopping the old session after switch MUST NOT send Server A's path to Server B!
        service
            .on_playback_stopped(
                "sess-1".into(),
                Some("play-1".into()),
                Some("/CloudNAS/115/Movies/A.mkv".into()),
            )
            .await;
        assert!(
            state_b.cancelled_prefetches.lock().unwrap().is_empty()
                && state_b.closed_readers.lock().unwrap().is_empty(),
            "Server B must never receive cancel/close for old Server A paths"
        );
    }

    #[test]
    fn reconfigure_updates_config_even_without_active_monitor_subscriber() {
        let service = CloudDriveService::new(CloudDriveConfig::default());
        assert!(!service.config().is_configured());

        service.reconfigure(CloudDriveConfig {
            cloud_drive_url: "http://127.0.0.1:19798".into(),
            api_token: "tok-123".into(),
            prefetch_head_megabytes: 32,
            ..Default::default()
        });

        let updated = service.config();
        assert_eq!(updated.cloud_drive_url, "http://127.0.0.1:19798");
        assert_eq!(updated.api_token, "tok-123");
        assert_eq!(updated.prefetch_head_megabytes, 32);
    }
}
