//! Typed CloudDrive2 gRPC-Web client with shared connection pool, dynamic JWT
//! refresh across unary & streaming calls, and short-TTL mount-point caching.

use std::future::Future;
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, RwLock};

use crate::{
    config::CloudDriveConfig,
    grpc_web::{GrpcStatus, GrpcWebChannel, GrpcWebError, GrpcWebStream},
    models::{
        CloudAccountDto, CloudAccountsDto, CloudDriveInfoDto, NotifyFolderResultDto,
        PathMappingDto, PathMappingsDto, ResolveResultDto,
    },
    path::{
        PathFormat, PathResolver, PrefixOverride, apply_prefix_overrides, join_canonical,
        parse_prefix_overrides,
    },
    proto::{
        CancelFilePrefetchRequest, CloudDriveFile, CloudDrivePushMessage, CloudDriveSystemInfo,
        EmptyReply, EmptyRequest, FileRequest, FindFileByPathRequest, GetMountPointsResult,
        GetTokenRequest, JwtToken, ListSubFileRequest, MountPoint, PrefetchFileRangesReply,
        PrefetchFileRangesRequest, SubFilesReply,
    },
};

pub const CLOUDDRIVE_SERVICE: &str = "clouddrive.CloudDriveFileSrv";
pub const DEFAULT_MOUNT_CACHE_TTL: Duration = Duration::from_secs(60);
pub const MOUNT_FAILURE_BACKOFF: Duration = Duration::from_secs(5);
pub const JWT_CACHE_TTL: Duration = Duration::from_secs(30 * 60);

struct CachedJwt {
    token: String,
    expires_at: Instant,
}

enum CachedMounts {
    Ready {
        mounts: Vec<MountPoint>,
        fetched_at: Instant,
    },
    Failed {
        message: String,
        failed_at: Instant,
    },
}

pub struct CloudDriveClient {
    config: CloudDriveConfig,
    overrides: Vec<PrefixOverride>,
    channel: GrpcWebChannel,
    jwt_cache: Mutex<Option<CachedJwt>>,
    mount_cache: RwLock<Option<CachedMounts>>,
    mount_refresh_lock: Mutex<()>,
    mount_cache_ttl: Duration,
}

impl CloudDriveClient {
    pub fn new(config: CloudDriveConfig) -> Result<Self, GrpcWebError> {
        let config = config.sanitized();
        let url = config.normalized_url().map_err(GrpcWebError::InvalidUrl)?;
        let overrides = parse_prefix_overrides(&config.path_prefix_overrides);
        let channel = GrpcWebChannel::new(url)?;
        Ok(Self {
            config,
            overrides,
            channel,
            jwt_cache: Mutex::new(None),
            mount_cache: RwLock::new(None),
            mount_refresh_lock: Mutex::new(()),
            mount_cache_ttl: DEFAULT_MOUNT_CACHE_TTL,
        })
    }

    pub fn config(&self) -> &CloudDriveConfig {
        &self.config
    }

    pub fn overrides(&self) -> &[PrefixOverride] {
        &self.overrides
    }

    pub async fn invalidate_mount_cache(&self) {
        *self.mount_cache.write().await = None;
    }

    /// Conditionally clear the cached password-minted JWT when a streaming or
    /// unary RPC reports `Unauthenticated` for `rejected_token`.
    pub async fn invalidate_jwt_if_matches(&self, rejected_token: &str) {
        if !self.config.api_token.is_empty() || rejected_token.is_empty() {
            return;
        }
        let mut guard = self.jwt_cache.lock().await;
        if guard
            .as_ref()
            .is_some_and(|cached| cached.token == rejected_token)
        {
            *guard = None;
        }
    }

    async fn resolve_bearer_token(
        &self,
        rejected_token: Option<&str>,
    ) -> Result<String, GrpcWebError> {
        if !self.config.api_token.is_empty() {
            return Ok(self.config.api_token.clone());
        }

        let mut guard = self.jwt_cache.lock().await;
        if let Some(cached) = guard.as_ref()
            && Instant::now() < cached.expires_at
            && rejected_token.is_none_or(|rejected| rejected != cached.token)
        {
            return Ok(cached.token.clone());
        }

        if self.config.username.is_empty() {
            return Err(GrpcWebError::Grpc {
                status: GrpcStatus::Unauthenticated,
                message: "No CloudDrive API token or username configured.".into(),
            });
        }

        let reply: JwtToken = self
            .channel
            .unary(
                CLOUDDRIVE_SERVICE,
                "GetToken",
                &GetTokenRequest {
                    user_name: self.config.username.clone(),
                    password: self.config.password.clone(),
                },
                None,
            )
            .await?;

        if !reply.success || reply.token.is_empty() {
            *guard = None;
            return Err(GrpcWebError::Grpc {
                status: GrpcStatus::Unauthenticated,
                message: if reply.error_message.is_empty() {
                    "Login failed.".into()
                } else {
                    reply.error_message
                },
            });
        }

        let token = reply.token;
        *guard = Some(CachedJwt {
            token: token.clone(),
            expires_at: Instant::now() + JWT_CACHE_TTL,
        });
        Ok(token)
    }

    async fn with_auth_retry<F, Fut, T>(&self, mut call: F) -> Result<T, GrpcWebError>
    where
        F: FnMut(String) -> Fut,
        Fut: Future<Output = Result<T, GrpcWebError>>,
    {
        let token = self.resolve_bearer_token(None).await?;
        match call(token.clone()).await {
            Ok(value) => Ok(value),
            Err(err)
                if matches!(
                    err,
                    GrpcWebError::Grpc {
                        status: GrpcStatus::Unauthenticated,
                        ..
                    }
                ) && self.config.api_token.is_empty() =>
            {
                let refreshed = self.resolve_bearer_token(Some(&token)).await?;
                call(refreshed).await
            }
            Err(err) => Err(err),
        }
    }

    /// Public call — verifies reachability without credentials.
    pub async fn get_system_info(&self) -> Result<CloudDriveSystemInfo, GrpcWebError> {
        self.channel
            .unary(CLOUDDRIVE_SERVICE, "GetSystemInfo", &EmptyRequest, None)
            .await
    }

    pub async fn get_mount_points_cached(&self) -> Result<Vec<MountPoint>, GrpcWebError> {
        if let Some(result) = self.read_mount_cache_state().await {
            return result;
        }
        // Single-flight coalescing so concurrent cache misses only trigger one RPC.
        let _refresh_guard = self.mount_refresh_lock.lock().await;
        if let Some(result) = self.read_mount_cache_state().await {
            return result;
        }
        self.fetch_mount_points_inner().await
    }

    async fn read_mount_cache_state(&self) -> Option<Result<Vec<MountPoint>, GrpcWebError>> {
        let guard = self.mount_cache.read().await;
        match guard.as_ref()? {
            CachedMounts::Ready { mounts, fetched_at }
                if fetched_at.elapsed() < self.mount_cache_ttl =>
            {
                Some(Ok(mounts.clone()))
            }
            CachedMounts::Failed { message, failed_at }
                if failed_at.elapsed() < MOUNT_FAILURE_BACKOFF =>
            {
                Some(Err(GrpcWebError::Grpc {
                    status: GrpcStatus::Unavailable,
                    message: message.clone(),
                }))
            }
            _ => None,
        }
    }

    pub async fn get_mount_points_fresh(&self) -> Result<Vec<MountPoint>, GrpcWebError> {
        let _refresh_guard = self.mount_refresh_lock.lock().await;
        self.fetch_mount_points_inner().await
    }

    async fn fetch_mount_points_inner(&self) -> Result<Vec<MountPoint>, GrpcWebError> {
        let res: Result<GetMountPointsResult, GrpcWebError> = self
            .with_auth_retry(|token| async move {
                self.channel
                    .unary(
                        CLOUDDRIVE_SERVICE,
                        "GetMountPoints",
                        &EmptyRequest,
                        Some(&token),
                    )
                    .await
            })
            .await;
        match res {
            Ok(result) => {
                *self.mount_cache.write().await = Some(CachedMounts::Ready {
                    mounts: result.mount_points.clone(),
                    fetched_at: Instant::now(),
                });
                Ok(result.mount_points)
            }
            Err(error) => {
                *self.mount_cache.write().await = Some(CachedMounts::Failed {
                    message: error.to_string(),
                    failed_at: Instant::now(),
                });
                Err(error)
            }
        }
    }

    pub async fn find_file_by_path(&self, path: &str) -> Result<CloudDriveFile, GrpcWebError> {
        let req = FindFileByPathRequest {
            parent_path: String::new(),
            path: path.to_string(),
        };
        self.with_auth_retry(|token| {
            let req = req.clone();
            async move {
                self.channel
                    .unary(CLOUDDRIVE_SERVICE, "FindFileByPath", &req, Some(&token))
                    .await
            }
        })
        .await
    }

    pub async fn get_sub_files(
        &self,
        path: &str,
        force_refresh: bool,
    ) -> Result<Vec<SubFilesReply>, GrpcWebError> {
        let req = ListSubFileRequest {
            path: path.to_string(),
            force_refresh,
        };
        self.with_auth_retry(|token| {
            let req = req.clone();
            async move {
                self.channel
                    .server_stream_collect(CLOUDDRIVE_SERVICE, "GetSubFiles", &req, Some(&token))
                    .await
            }
        })
        .await
    }

    /// Incrementally stream `GetSubFiles`, invoking `on_file` for each child
    /// without buffering the entire directory listing in memory.
    pub async fn stream_sub_files<F>(
        &self,
        path: &str,
        force_refresh: bool,
        mut on_file: F,
    ) -> Result<(), GrpcWebError>
    where
        F: FnMut(CloudDriveFile) -> Result<(), GrpcWebError>,
    {
        let req = ListSubFileRequest {
            path: path.to_string(),
            force_refresh,
        };
        let token = self.resolve_bearer_token(None).await?;
        match self.stream_sub_files_once(&req, &token, &mut on_file).await {
            Ok(()) => Ok(()),
            Err(err)
                if matches!(
                    err,
                    GrpcWebError::Grpc {
                        status: GrpcStatus::Unauthenticated,
                        ..
                    }
                ) && self.config.api_token.is_empty() =>
            {
                let refreshed = self.resolve_bearer_token(Some(&token)).await?;
                self.stream_sub_files_once(&req, &refreshed, &mut on_file)
                    .await
            }
            Err(err) => Err(err),
        }
    }

    async fn stream_sub_files_once<F>(
        &self,
        req: &ListSubFileRequest,
        token: &str,
        on_file: &mut F,
    ) -> Result<(), GrpcWebError>
    where
        F: FnMut(CloudDriveFile) -> Result<(), GrpcWebError>,
    {
        self.channel
            .server_stream_for_each(
                CLOUDDRIVE_SERVICE,
                "GetSubFiles",
                req,
                Some(token),
                crate::grpc_web::MAX_FINITE_STREAM_BYTES,
                |reply: SubFilesReply| {
                    for file in reply.sub_files {
                        on_file(file)?;
                    }
                    Ok(())
                },
            )
            .await
    }

    pub async fn open_push_stream(
        &self,
    ) -> Result<(GrpcWebStream<CloudDrivePushMessage>, String), GrpcWebError> {
        self.with_auth_retry(|token| async move {
            let stream = self
                .channel
                .open_stream(
                    CLOUDDRIVE_SERVICE,
                    "PushMessage",
                    &EmptyRequest,
                    Some(&token),
                )
                .await?;
            Ok((stream, token))
        })
        .await
    }

    pub async fn prefetch_file_ranges(
        &self,
        request: &PrefetchFileRangesRequest,
    ) -> Result<PrefetchFileRangesReply, GrpcWebError> {
        self.with_auth_retry(|token| {
            let req = request.clone();
            async move {
                self.channel
                    .unary(CLOUDDRIVE_SERVICE, "PrefetchFileRanges", &req, Some(&token))
                    .await
            }
        })
        .await
    }

    pub async fn cancel_file_prefetch(&self, path: &str) -> Result<(), GrpcWebError> {
        let req = CancelFilePrefetchRequest {
            path: path.to_string(),
        };
        let _: EmptyReply = self
            .with_auth_retry(|token| {
                let req = req.clone();
                async move {
                    self.channel
                        .unary(CLOUDDRIVE_SERVICE, "CancelFilePrefetch", &req, Some(&token))
                        .await
                }
            })
            .await?;
        Ok(())
    }

    pub async fn close_file_reader(&self, path: &str) -> Result<(), GrpcWebError> {
        let req = FileRequest {
            path: path.to_string(),
        };
        let _: EmptyReply = self
            .with_auth_retry(|token| {
                let req = req.clone();
                async move {
                    self.channel
                        .unary(CLOUDDRIVE_SERVICE, "CloseFileReader", &req, Some(&token))
                        .await
                }
            })
            .await?;
        Ok(())
    }

    pub async fn get_info(&self, plugin_version: &str, server_kind: &str) -> CloudDriveInfoDto {
        let mut info = CloudDriveInfoDto {
            plugin_version: plugin_version.to_string(),
            server_kind: server_kind.to_string(),
            cloud_drive_url: self.config.redacted_url(),
            ..Default::default()
        };

        match self.get_system_info().await {
            Ok(sys) => {
                info.connected = true;
                info.account_name = sys.user_name;
            }
            Err(err) => {
                info.error = Some(err.to_string());
                return info;
            }
        }

        match self.get_mount_points_fresh().await {
            Ok(mounts) => {
                info.authenticated = true;
                info.cloud_drive_version = format!("{} mount(s)", mounts.len());
            }
            Err(err) => {
                info.error = Some(err.to_string());
            }
        }

        info
    }

    pub async fn get_path_mappings(&self) -> PathMappingsDto {
        match self.get_mount_points_fresh().await {
            Ok(mounts) => {
                let mappings = mounts
                    .into_iter()
                    .filter(|m| !m.mount_path.is_empty() && !m.source_dir.is_empty())
                    .map(|m| PathMappingDto {
                        server_prefix: apply_prefix_overrides(&m.mount_path, &self.overrides),
                        cloud_path: m.source_dir,
                        is_mounted: m.is_mounted,
                        local_mount: m.local_mount,
                        read_only: m.read_only,
                    })
                    .collect();
                PathMappingsDto {
                    mappings,
                    error: None,
                }
            }
            Err(err) => PathMappingsDto {
                mappings: Vec::new(),
                error: Some(err.to_string()),
            },
        }
    }

    pub async fn get_cloud_accounts(&self) -> CloudAccountsDto {
        let mounts = match self.get_mount_points_fresh().await {
            Ok(mounts) => mounts,
            Err(err) => {
                return CloudAccountsDto {
                    clouds: Vec::new(),
                    error: Some(err.to_string()),
                };
            }
        };

        let mut clouds = Vec::new();
        for mount in mounts {
            if !mount.is_mounted || mount.mount_path.is_empty() || mount.source_dir.is_empty() {
                continue;
            }
            let server_prefix = apply_prefix_overrides(&mount.mount_path, &self.overrides);
            let source = PathFormat::canonical(&mount.source_dir);

            if source != "/" {
                match self.find_file_by_path(&source).await {
                    Ok(file) => {
                        if let Some(api) = file.cloud_api
                            && !api.user_name.is_empty()
                        {
                            clouds.push(CloudAccountDto {
                                server_path: server_prefix,
                                cloud_path: source,
                                api_name: api.name,
                                user_name: api.user_name,
                                nick_name: api.nick_name,
                            });
                        }
                    }
                    Err(err) => {
                        return CloudAccountsDto {
                            clouds,
                            error: Some(err.to_string()),
                        };
                    }
                }
                continue;
            }

            let replies = match self.get_sub_files(&source, false).await {
                Ok(replies) => replies,
                Err(err) => {
                    return CloudAccountsDto {
                        clouds,
                        error: Some(err.to_string()),
                    };
                }
            };
            for reply in replies {
                for child in reply.sub_files {
                    if !child.is_directory {
                        continue;
                    }
                    let Some(api) = child.cloud_api else {
                        continue;
                    };
                    if api.user_name.is_empty() {
                        continue;
                    }
                    let raw_child_mounted =
                        join_canonical(&mount.mount_path, &format!("/{}", child.name));
                    let child_server_path =
                        apply_prefix_overrides(&raw_child_mounted, &self.overrides);
                    let child_cloud_path = if child.full_path_name.is_empty() {
                        format!("/{}", child.name)
                    } else {
                        child.full_path_name
                    };
                    clouds.push(CloudAccountDto {
                        server_path: child_server_path,
                        cloud_path: child_cloud_path,
                        api_name: api.name,
                        user_name: api.user_name,
                        nick_name: api.nick_name,
                    });
                }
            }
        }

        CloudAccountsDto {
            clouds,
            error: None,
        }
    }

    pub async fn resolve_path(&self, server_path: &str) -> ResolveResultDto {
        let mounts = match self.get_mount_points_cached().await {
            Ok(mounts) => mounts,
            Err(err) => {
                return ResolveResultDto {
                    found: false,
                    cloud_path: None,
                    size: 0,
                    error: Some(err.to_string()),
                };
            }
        };

        let Some(cloud_path) =
            PathResolver::server_path_to_cloud_path(server_path, &mounts, &self.overrides)
        else {
            return ResolveResultDto {
                found: false,
                cloud_path: None,
                size: 0,
                error: Some("No CloudDrive mount covers this path.".into()),
            };
        };

        match self.find_file_by_path(&cloud_path).await {
            Ok(file) => ResolveResultDto {
                found: true,
                cloud_path: Some(cloud_path),
                size: file.size,
                error: None,
            },
            Err(err) => ResolveResultDto {
                found: false,
                cloud_path: None,
                size: 0,
                error: Some(err.to_string()),
            },
        }
    }

    pub async fn notify_folder_changed(&self, path: &str) -> NotifyFolderResultDto {
        let mounts = match self.get_mount_points_cached().await {
            Ok(mounts) => mounts,
            Err(err) => {
                return NotifyFolderResultDto {
                    refreshed: false,
                    cloud_path: None,
                    error: Some(err.to_string()),
                };
            }
        };

        // Shared longest-prefix resolution; if the caller passed a CloudDrive
        // virtual path directly, fall back to its canonical form.
        let cloud_path = PathResolver::server_path_to_cloud_path(path, &mounts, &self.overrides)
            .unwrap_or_else(|| PathFormat::canonical(path));

        // Drain GetSubFiles incrementally without buffering child objects in memory.
        match self.stream_sub_files(&cloud_path, true, |_| Ok(())).await {
            Ok(()) => NotifyFolderResultDto {
                refreshed: true,
                cloud_path: Some(cloud_path),
                error: None,
            },
            Err(err) => NotifyFolderResultDto {
                refreshed: false,
                cloud_path: None,
                error: Some(err.to_string()),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::test_mock::{MockCloudFile, MockServer, MockState};

    fn test_mount(mount_path: &str, source_dir: &str) -> MountPoint {
        MountPoint {
            mount_path: mount_path.into(),
            source_dir: source_dir.into(),
            local_mount: true,
            read_only: false,
            is_mounted: true,
        }
    }

    #[tokio::test]
    async fn api_token_auth_caches_mounts_and_invalidates_on_request() {
        let state = MockState::new();
        *state.mounts.lock().unwrap() = vec![test_mount("/CloudNAS", "/")];
        let server = MockServer::start(state.clone()).await;

        let client = CloudDriveClient::new(CloudDriveConfig {
            cloud_drive_url: server.url.clone(),
            api_token: "valid-api-token".into(),
            ..Default::default()
        })
        .unwrap();

        let m1 = client.get_mount_points_cached().await.unwrap();
        let m2 = client.get_mount_points_cached().await.unwrap();
        assert_eq!(m1.len(), 1);
        assert_eq!(m2.len(), 1);
        assert_eq!(state.get_mount_points_calls.load(Ordering::SeqCst), 1);

        client.invalidate_mount_cache().await;
        let _ = client.get_mount_points_cached().await.unwrap();
        assert_eq!(state.get_mount_points_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn password_jwt_auto_remints_on_unauthenticated_including_push_stream() {
        let state = MockState::new();
        state.valid_tokens.lock().unwrap().clear();
        *state.minted_tokens.lock().unwrap() = vec!["jwt-1".into(), "jwt-2".into()];
        *state.mounts.lock().unwrap() = vec![test_mount("/CloudNAS", "/")];
        let server = MockServer::start(state.clone()).await;

        let client = CloudDriveClient::new(CloudDriveConfig {
            cloud_drive_url: server.url.clone(),
            username: "alice".into(),
            password: "secret".into(),
            ..Default::default()
        })
        .unwrap();

        // First call mints jwt-1.
        let mounts = client.get_mount_points_cached().await.unwrap();
        assert_eq!(mounts.len(), 1);
        assert_eq!(state.get_token_calls.load(Ordering::SeqCst), 1);

        // Revoke jwt-1 on server side -> open_push_stream must re-mint jwt-2 and succeed!
        state.valid_tokens.lock().unwrap().clear();
        let _stream = client.open_push_stream().await.unwrap();
        assert_eq!(state.get_token_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn notify_folder_changed_uses_longest_matching_mount() {
        let state = MockState::new();
        *state.mounts.lock().unwrap() = vec![
            test_mount("/CloudNAS", "/"),
            test_mount("/CloudNAS/115", "/115open/Media"),
        ];
        let server = MockServer::start(state.clone()).await;

        let client = CloudDriveClient::new(CloudDriveConfig {
            cloud_drive_url: server.url.clone(),
            api_token: "valid-api-token".into(),
            path_prefix_overrides: "/CloudNAS=>/media".into(),
            ..Default::default()
        })
        .unwrap();

        let res = client.notify_folder_changed("/media/115/Movies").await;
        assert!(res.refreshed, "expected refresh success: {res:?}");
        assert_eq!(res.cloud_path.as_deref(), Some("/115open/Media/Movies"));
        assert_eq!(
            state.force_refreshed_folders.lock().unwrap().as_slice(),
            &["/115open/Media/Movies".to_string()]
        );
    }

    #[tokio::test]
    async fn get_info_and_get_cloud_accounts_handle_root_and_nested_mounts() {
        let state = MockState::new();
        *state.mounts.lock().unwrap() = vec![
            test_mount("/CloudNAS", "/"),
            test_mount("/mnt/ali", "/AliDrive/Movies"),
        ];
        state.files.lock().unwrap().push(MockCloudFile {
            name: "Movies".into(),
            full_path: "/AliDrive/Movies".into(),
            size: 0,
            is_dir: true,
            cloud_api: Some(("alidrive".into(), "u-ali".into(), "MyAli".into())),
        });
        state.subfiles.lock().unwrap().insert(
            "/".into(),
            vec![MockCloudFile {
                name: "115(10001)".into(),
                full_path: "/115(10001)".into(),
                size: 0,
                is_dir: true,
                cloud_api: Some(("115open".into(), "10001".into(), "My115".into())),
            }],
        );
        let server = MockServer::start(state.clone()).await;

        let client = CloudDriveClient::new(CloudDriveConfig {
            cloud_drive_url: server.url.clone(),
            api_token: "valid-api-token".into(),
            ..Default::default()
        })
        .unwrap();

        let info = client.get_info("0.1.0", "Emby").await;
        assert!(info.connected);
        assert!(info.authenticated);
        assert_eq!(info.account_name, "cd2-user");
        assert_eq!(info.cloud_drive_version, "2 mount(s)");
        assert!(info.error.is_none());

        let clouds = client.get_cloud_accounts().await;
        assert!(clouds.error.is_none());
        assert_eq!(clouds.clouds.len(), 2);
        assert_eq!(clouds.clouds[0].server_path, "/CloudNAS/115(10001)");
        assert_eq!(clouds.clouds[0].user_name, "10001");
        assert_eq!(clouds.clouds[1].server_path, "/mnt/ali");
        assert_eq!(clouds.clouds[1].user_name, "u-ali");
    }

    #[tokio::test]
    async fn resolve_path_returns_size_or_unmounted_error() {
        let state = MockState::new();
        *state.mounts.lock().unwrap() = vec![test_mount("/CloudNAS", "/")];
        state.files.lock().unwrap().push(MockCloudFile {
            name: "movie.mkv".into(),
            full_path: "/115/Movies/movie.mkv".into(),
            size: 4_200_000_000,
            is_dir: false,
            cloud_api: None,
        });
        let server = MockServer::start(state.clone()).await;

        let client = CloudDriveClient::new(CloudDriveConfig {
            cloud_drive_url: server.url.clone(),
            api_token: "valid-api-token".into(),
            ..Default::default()
        })
        .unwrap();

        let ok = client.resolve_path("/CloudNAS/115/Movies/movie.mkv").await;
        assert!(ok.found);
        assert_eq!(ok.cloud_path.as_deref(), Some("/115/Movies/movie.mkv"));
        assert_eq!(ok.size, 4_200_000_000);
        assert!(ok.error.is_none());

        let unmounted = client.resolve_path("/local/other/movie.mkv").await;
        assert!(!unmounted.found);
        assert!(unmounted.error.is_some());
    }

    #[tokio::test]
    async fn mount_cache_coalesces_concurrent_misses_and_backs_off_failures() {
        let state = MockState::new();
        *state.mounts.lock().unwrap() = vec![test_mount("/CloudNAS", "/")];
        state.get_mount_points_delay_ms.store(50, Ordering::SeqCst);
        let server = MockServer::start(state.clone()).await;

        let client = std::sync::Arc::new(
            CloudDriveClient::new(CloudDriveConfig {
                cloud_drive_url: server.url.clone(),
                api_token: "valid-api-token".into(),
                ..Default::default()
            })
            .unwrap(),
        );

        let (r1, r2, r3) = tokio::join!(
            client.get_mount_points_cached(),
            client.get_mount_points_cached(),
            client.get_mount_points_cached(),
        );
        assert_eq!(r1.unwrap().len(), 1);
        assert_eq!(r2.unwrap().len(), 1);
        assert_eq!(r3.unwrap().len(), 1);
        assert_eq!(
            state.get_mount_points_calls.load(Ordering::SeqCst),
            1,
            "concurrent mount cache misses must coalesce into a single RPC"
        );

        // Failure backoff: after invalidation + upstream failure, immediate cached retries
        // must not hammer GetMountPoints on every push event.
        client.invalidate_mount_cache().await;
        state.get_mount_points_delay_ms.store(0, Ordering::SeqCst);
        state
            .get_mount_points_fail_count
            .store(10, Ordering::SeqCst);
        assert!(client.get_mount_points_cached().await.is_err());
        assert!(client.get_mount_points_cached().await.is_err());
        assert_eq!(
            state.get_mount_points_calls.load(Ordering::SeqCst),
            2,
            "consecutive mount lookup failures must back off instead of retrying every call"
        );
    }

    #[tokio::test]
    async fn notify_folder_changed_fails_when_response_lacks_grpc_status_trailer() {
        let state = MockState::new();
        *state.mounts.lock().unwrap() = vec![test_mount("/CloudNAS", "/")];
        state
            .get_sub_files_empty_no_trailer
            .store(true, Ordering::SeqCst);
        let server = MockServer::start(state.clone()).await;

        let client = CloudDriveClient::new(CloudDriveConfig {
            cloud_drive_url: server.url.clone(),
            api_token: "valid-api-token".into(),
            ..Default::default()
        })
        .unwrap();

        let res = client.notify_folder_changed("/CloudNAS/115/Movies").await;
        assert!(
            !res.refreshed && res.error.is_some(),
            "empty HTTP 200 without grpc-status trailer must NOT be reported as Refreshed=true: {res:?}"
        );
    }

    #[tokio::test]
    async fn get_cloud_accounts_handles_root_override_and_backslash_source_dir() {
        let state = MockState::new();
        *state.mounts.lock().unwrap() = vec![test_mount("/CloudNAS", r"\")];
        state.subfiles.lock().unwrap().insert(
            "/".into(),
            vec![MockCloudFile {
                name: "115(10001)".into(),
                full_path: "/115(10001)".into(),
                size: 0,
                is_dir: true,
                cloud_api: Some(("115".into(), "u10001".into(), "My115".into())),
            }],
        );
        let server = MockServer::start(state).await;

        let client = CloudDriveClient::new(CloudDriveConfig {
            cloud_drive_url: server.url.clone(),
            api_token: "valid-api-token".into(),
            path_prefix_overrides: "/CloudNAS=>/".into(),
            ..Default::default()
        })
        .unwrap();

        let accounts = client.get_cloud_accounts().await;
        assert!(accounts.error.is_none(), "unexpected error: {accounts:?}");
        assert_eq!(accounts.clouds.len(), 1);
        assert_eq!(
            accounts.clouds[0].server_path, "/115(10001)",
            "root override must not produce corrupted UNC double-slash path"
        );
    }

    #[tokio::test]
    #[ignore = "live local CloudDrive2 read-only wire probe; set CLOUDDRIVE_LIVE_URL"]
    async fn live_clouddrive2_readonly_system_info_and_auth_probe() {
        let url = std::env::var("CLOUDDRIVE_LIVE_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:19798".into());
        let client = CloudDriveClient::new(CloudDriveConfig {
            cloud_drive_url: url,
            api_token: "invalid-probe-token".into(),
            ..Default::default()
        })
        .unwrap();

        let sys = client
            .get_system_info()
            .await
            .expect("GetSystemInfo must decode real CloudDrive2 protobuf response");
        assert!(
            sys.system_ready,
            "expected local CloudDrive2 SystemReady=true, got {sys:?}"
        );

        let err = client
            .get_mount_points_fresh()
            .await
            .expect_err("invalid probe token must fail authentication cleanly");
        assert!(
            err.is_auth_failure(),
            "expected gRPC auth failure from real CloudDrive2, got {err:?}"
        );

        if let Ok(token) = std::env::var("CLOUDDRIVE_LIVE_TOKEN")
            && !token.trim().is_empty()
        {
            let auth_client = CloudDriveClient::new(CloudDriveConfig {
                cloud_drive_url: std::env::var("CLOUDDRIVE_LIVE_URL")
                    .unwrap_or_else(|_| "http://127.0.0.1:19798".into()),
                api_token: token,
                ..Default::default()
            })
            .unwrap();
            let info = auth_client.get_info("0.1.0", "Emby").await;
            assert!(info.connected && info.authenticated, "info={info:?}");
            let mappings = auth_client.get_path_mappings().await;
            assert!(mappings.error.is_none(), "mappings={mappings:?}");
            let clouds = auth_client.get_cloud_accounts().await;
            assert!(clouds.error.is_none(), "clouds={clouds:?}");
            let _stream = auth_client
                .open_push_stream()
                .await
                .expect("PushMessage stream must open cleanly with valid token");
            println!(
                "LIVE CD2 OK: account={}, version={}, mappings={:?}, clouds={:?}",
                info.account_name,
                info.cloud_drive_version,
                mappings.mappings,
                clouds
                    .clouds
                    .iter()
                    .map(|c| (&c.api_name, &c.server_path, &c.cloud_path))
                    .collect::<Vec<_>>()
            );
        }
    }
}
