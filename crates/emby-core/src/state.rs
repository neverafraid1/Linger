use crate::{cache::RedisCache, config::AppConfig};
use dashmap::DashMap;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Notify, RwLock, Semaphore, mpsc, watch};
use uuid::Uuid;

// Media-read payloads are intentionally short lived (currently at most one
// minute).  Keep their invalidation indexes longer than any payload so a
// library scan cannot leave a still-live value behind merely because a newer,
// shorter-lived key reset the set expiry.
const MEDIA_READ_INDEX_TTL: Duration = Duration::from_secs(300);
const LOCAL_SHARED_SESSION_TTL: Duration = Duration::from_secs(5);
const LOCAL_SESSION_CACHE_LIMIT: usize = 16_384;
const LOCAL_DEVICE_DISABLED_CACHE_LIMIT: usize = 16_384;
const LOCAL_PUBLIC_RESOURCE_ID_CACHE_LIMIT: usize = 262_144;

/// Identifies which backing table owns an externally addressable Emby resource
/// ID allocated from the shared `public_media_id_seq` sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaResourceKind {
    MediaVersion,
    Library,
    Playlist,
    Collection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MediaResourceRef {
    pub kind: MediaResourceKind,
    pub id: Uuid,
}

/// 运行时可修改的配置（通过 API 写入数据库，热更新无需重启）
#[derive(Debug, Clone, Default)]
pub struct RuntimeConfig {
    pub tmdb_api_key: Option<String>,
    pub tvdb_api_key: Option<String>,
    pub fanart_api_key: Option<String>,
    pub opensubtitles_api_key: Option<String>,
    pub opensubtitles_username: Option<String>,
    pub opensubtitles_password: Option<String>,
    pub server_name: Option<String>,
    pub preferred_metadata_language: Option<String>,
    pub metadata_country_code: Option<String>,
    /// HTTP 代理地址，如 "http://127.0.0.1:7890"
    pub http_proxy: Option<String>,
    /// 管理端动态指定的 FFmpeg 可执行文件。留空时使用启动配置。
    pub ffmpeg_path: Option<PathBuf>,
    /// 管理端动态指定的 FFprobe 可执行文件。留空时使用启动配置。
    pub ffprobe_path: Option<PathBuf>,
    /// 管理端动态指定的 FFdetect 可执行文件。Linger 暂未调用 ffdetect，
    /// 但保留它以完整保存 Emby 的 FFmpeg 配置对象。
    pub ffdetect_path: Option<PathBuf>,
    /// Runtime FFmpeg child-process environment overrides configured through
    /// `/Encoding/FfmpegOptions` on Linux.
    pub ffmpeg_linux_variables: FfmpegLinuxVariables,
}

/// Linux environment settings used by Emby for its FFmpeg family of processes.
///
/// The `Original*` fields in the Emby API are diagnostic values from the
/// server's inherited environment, so only user-configurable values are
/// persisted here.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct FfmpegLinuxVariables {
    #[serde(default)]
    pub use_custom_ld_library_path: bool,
    #[serde(default)]
    pub custom_ld_library_path: String,
    #[serde(default)]
    pub use_custom_lib_va_drivers_path: bool,
    #[serde(default)]
    pub custom_lib_va_drivers_path: String,
    #[serde(default)]
    pub use_custom_lib_va_driver_name: bool,
    #[serde(default)]
    pub custom_lib_va_driver_name: String,
    #[serde(default)]
    pub use_custom_ocl_icd_vendors: bool,
    #[serde(default)]
    pub custom_ocl_icd_vendors: String,
}

impl FfmpegLinuxVariables {
    /// Returns only active, non-empty overrides. Empty values keep the
    /// inherited process environment instead of manufacturing a blank value.
    pub fn active_environment(&self) -> Vec<(String, String)> {
        [
            (
                self.use_custom_ld_library_path,
                "LD_LIBRARY_PATH",
                &self.custom_ld_library_path,
            ),
            (
                self.use_custom_lib_va_drivers_path,
                "LIBVA_DRIVERS_PATH",
                &self.custom_lib_va_drivers_path,
            ),
            (
                self.use_custom_lib_va_driver_name,
                "LIBVA_DRIVER_NAME",
                &self.custom_lib_va_driver_name,
            ),
            (
                self.use_custom_ocl_icd_vendors,
                "OCL_ICD_VENDORS",
                &self.custom_ocl_icd_vendors,
            ),
        ]
        .into_iter()
        .filter(|(enabled, _, value)| *enabled && !value.trim().is_empty())
        .map(|(_, name, value)| (name.to_string(), value.clone()))
        .collect()
    }
}

pub fn non_empty_config_value(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Trait for transcode management operations (avoids circular dependency with emby-media).
pub trait TranscodeManagerOps: Send + Sync {
    fn cancel(&self, session_id: &str) -> bool;
    fn cancel_by_device(&self, device_id: &str);
    fn list_active_json(&self) -> Vec<serde_json::Value>;
}
/// 活跃会话信息（内存缓存）
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SessionCache {
    pub session_id: String,
    pub user_id: Uuid,
    pub device_id: String,
    pub is_admin: bool,
    pub client_name: Option<String>,
    pub device_name: Option<String>,
}

/// Latest position reported by a playback client. Progress reports are
/// lossy-by-design: only the newest position for a session needs persistence.
#[derive(Debug, Clone)]
pub struct PlaybackProgressUpdate {
    pub session_id: String,
    pub user_id: Uuid,
    pub item_id: Uuid,
    pub position_ticks: i64,
    pub run_time_ticks: Option<i64>,
    pub played_to_completion: Option<bool>,
    pub reported_at: chrono::DateTime<chrono::Utc>,
}

/// 文件系统事件（用于触发扫描）
#[derive(Debug, Clone)]
pub struct FsEvent {
    pub library_id: Option<Uuid>,
    pub path: std::path::PathBuf,
    pub kind: FsEventKind,
}

#[derive(Debug, Clone)]
pub enum FsEventKind {
    Created,
    Modified,
    Deleted,
    Renamed {
        from: std::path::PathBuf,
    },
    ManualRefresh,
    /// Run cross-episode intro/outro marker detection for enabled TV libraries.
    DetectIntroMarkers,
    /// Execute a persisted ScheduledTaskService task. This bypasses filesystem
    /// debounce so manual task runs keep their own completion state.
    RunScheduledTask {
        key: String,
    },
}

/// WebSocket 消息，用于向客户端推送事件
#[derive(Debug, Clone, serde::Serialize)]
pub struct WsMessage {
    #[serde(rename = "MessageType")]
    pub message_type: String,
    #[serde(rename = "Data")]
    pub data: serde_json::Value,
    #[serde(rename = "MessageId")]
    pub message_id: String,
}

/// Marks a library whose catalogue is being populated by a synchronous
/// migration. Dropping the HTTP response drops this guard as well, so normal
/// scans are never suppressed permanently after a client disconnect.
pub struct LibraryImportGuard {
    library_id: Uuid,
    active: Arc<DashMap<Uuid, ()>>,
}

impl Drop for LibraryImportGuard {
    fn drop(&mut self) {
        self.active.remove(&self.library_id);
    }
}

/// Removes an in-process task cancellation channel once the running task exits.
pub struct TaskCancellationGuard {
    key: String,
    tx: watch::Sender<bool>,
    registry: Arc<DashMap<String, watch::Sender<bool>>>,
}

impl Drop for TaskCancellationGuard {
    fn drop(&mut self) {
        self.registry
            .remove_if(&self.key, |_, current| current.same_channel(&self.tx));
    }
}

/// 全局应用状态，通过 Axum State 提取器注入所有路由 Handler
#[derive(Clone)]
pub struct AppState {
    /// PostgreSQL 连接池
    pub db: PgPool,

    /// 应用配置（只读，Arc 共享）
    pub config: Arc<AppConfig>,

    /// 可选的跨实例共享缓存。Redis 异常时所有路径自动回退数据库。
    pub redis: Option<RedisCache>,

    /// 活跃会话缓存: token -> SessionCache
    pub sessions: Arc<DashMap<String, SessionCache>>,

    /// Redis-backed deployments still keep a very short local session layer.
    /// This prevents one Redis round trip per HLS segment while bounding
    /// cross-instance revocation propagation to a few seconds.
    session_local_expiry: Arc<DashMap<String, std::time::Instant>>,

    /// 设备禁用状态缓存: device_id -> is_disabled
    pub device_disabled: Arc<DashMap<String, bool>>,

    /// 用户可见媒体库缓存: user_id -> library ids
    pub visible_library_ids: Arc<DashMap<Uuid, Vec<Uuid>>>,

    /// UserPolicy changes far less often than media browse requests. Keeping
    /// its JSON available avoids separately loading the same user for library
    /// visibility, rating, tag and download-policy checks in one request.
    pub user_policies: Arc<DashMap<Uuid, serde_json::Value>>,

    /// Public media IDs are allocated from a monotonic sequence and never
    /// remap to another resource. Cache positive resolutions (with their
    /// owning resource kind) so item detail, image, and HLS segment requests
    /// dispatch directly without repeating multi-table lookups.
    pub public_resource_ids: Arc<DashMap<i64, MediaResourceRef>>,

    /// Reverse kind cache for internal resource UUIDs (populated alongside
    /// `public_resource_ids` and on bare-UUID lookups).
    pub media_resource_kinds: Arc<DashMap<Uuid, MediaResourceKind>>,

    /// A migration invokes its own index-only scan and then writes source
    /// metadata. Normal enrichment must not race those writes.
    active_library_imports: Arc<DashMap<Uuid, ()>>,

    /// 文件 I/O 并发信号量（扫描时限流）
    pub io_semaphore: Arc<Semaphore>,

    /// 媒体探测并发信号量
    pub probe_semaphore: Arc<Semaphore>,

    /// 进程级后台重任务共享并发预算（保护前台浏览、直放与按需起播延迟）。
    /// 锁序严格位于 `io_semaphore` 之后、`probe_semaphore` 之前。
    pub background_budget: Arc<Semaphore>,

    /// Metadata providers are constructed for scans as well as on-demand API
    /// requests.  Keep their request capacity here rather than on each client
    /// instance so concurrent refreshes cannot bypass upstream QoS limits.
    pub tmdb_semaphore: Arc<Semaphore>,
    pub tvdb_semaphore: Arc<Semaphore>,
    pub fanart_semaphore: Arc<Semaphore>,
    /// Only one whole-library marker analysis may run at a time. Individual
    /// FFmpeg work is additionally bounded by `io_semaphore`.
    pub intro_detection_semaphore: Arc<Semaphore>,
    /// Serializes scheduled and post-scan preview extraction so two library
    /// sweeps cannot compete for the same BIF/chapter cache files.
    pub video_preview_semaphore: Arc<Semaphore>,
    /// TVDB clients are intentionally short lived on manual API paths. Share
    /// their JWT so those requests do not perform a login for every item.
    pub tvdb_token: Arc<RwLock<Option<(String, String)>>>,

    /// 文件系统事件发送端（有界通道，背压保护）
    pub fs_event_tx: mpsc::Sender<FsEvent>,

    /// Wakes the library filesystem watcher reconciler immediately whenever
    /// libraries or their realtime/auto-refresh options change.
    pub library_watchers_notify: Arc<Notify>,

    /// Wakes the scheduled-task runner immediately when triggers change or a
    /// scheduled task finishes and computes a new `next_run_at`.
    pub scheduled_tasks_notify: Arc<Notify>,

    /// In-process cancellation signals for running scheduled tasks (task key ->
    /// watch channel) so cancellation does not require polling PostgreSQL.
    task_cancellations: Arc<DashMap<String, watch::Sender<bool>>>,

    /// 活跃会话上报通道：auth 中间件每次命中缓存时尝试发送 session id，
    /// 后台任务批量更新 last_activity_date，避免每次请求都写数据库。
    /// It is deliberately bounded: a dropped duplicate activity report is
    /// harmless, while an unbounded queue can grow with every media segment.
    pub activity_tx: mpsc::Sender<String>,

    /// 播放进度上报通道。进度是高频、可合并的状态，后台只持久化每个
    /// 会话最新的位置，避免每个客户端心跳直接写 PostgreSQL。
    pub playback_progress_tx: mpsc::Sender<PlaybackProgressUpdate>,

    /// WebSocket 连接管理：session_id -> broadcast sender
    /// 用于向特定会话推送消息
    pub ws_connections: Arc<DashMap<String, tokio::sync::broadcast::Sender<String>>>,

    /// 全局 WebSocket 广播通道（向所有连接的客户端广播）
    pub ws_broadcast_tx: Arc<tokio::sync::broadcast::Sender<String>>,

    /// Session telemetry is operational data. Only administrators need the
    /// live server-wide stream; sending it to every playback client becomes
    /// quadratic as concurrent viewers increase.
    pub ws_admin_broadcast_tx: Arc<tokio::sync::broadcast::Sender<String>>,

    /// 运行时可修改配置（通过 API 写入，热更新无需重启）
    pub runtime_config: Arc<RwLock<RuntimeConfig>>,
}

impl AppState {
    pub fn new(
        db: PgPool,
        config: AppConfig,
        fs_event_tx: mpsc::Sender<FsEvent>,
        redis: Option<RedisCache>,
    ) -> (
        Self,
        mpsc::Receiver<String>,
        mpsc::Receiver<PlaybackProgressUpdate>,
    ) {
        let config = Arc::new(config);
        let (activity_tx, activity_rx) = mpsc::channel(8192);
        let (playback_progress_tx, playback_progress_rx) = mpsc::channel(4096);
        let (ws_broadcast_tx, _) = tokio::sync::broadcast::channel(256);
        let (ws_admin_broadcast_tx, _) = tokio::sync::broadcast::channel(256);
        let state = Self {
            db,
            io_semaphore: Arc::new(Semaphore::new(config.io_semaphore_limit.max(1))),
            probe_semaphore: Arc::new(Semaphore::new(config.probe_semaphore_limit.max(1))),
            background_budget: Arc::new(Semaphore::new(config.background_work_budget.max(1))),
            // These retain the established provider-specific caps while making
            // them process-wide across scans, manual refreshes, and searches.
            tmdb_semaphore: Arc::new(Semaphore::new(5)),
            tvdb_semaphore: Arc::new(Semaphore::new(3)),
            fanart_semaphore: Arc::new(Semaphore::new(3)),
            intro_detection_semaphore: Arc::new(Semaphore::new(1)),
            video_preview_semaphore: Arc::new(Semaphore::new(1)),
            tvdb_token: Arc::new(RwLock::new(None)),
            config,
            redis,
            sessions: Arc::new(DashMap::new()),
            session_local_expiry: Arc::new(DashMap::new()),
            device_disabled: Arc::new(DashMap::new()),
            visible_library_ids: Arc::new(DashMap::new()),
            user_policies: Arc::new(DashMap::new()),
            public_resource_ids: Arc::new(DashMap::new()),
            media_resource_kinds: Arc::new(DashMap::new()),
            active_library_imports: Arc::new(DashMap::new()),
            fs_event_tx,
            library_watchers_notify: Arc::new(Notify::new()),
            scheduled_tasks_notify: Arc::new(Notify::new()),
            task_cancellations: Arc::new(DashMap::new()),
            activity_tx,
            playback_progress_tx,
            ws_connections: Arc::new(DashMap::new()),
            ws_broadcast_tx: Arc::new(ws_broadcast_tx),
            ws_admin_broadcast_tx: Arc::new(ws_admin_broadcast_tx),
            runtime_config: Arc::new(RwLock::new(RuntimeConfig::default())),
        };
        (state, activity_rx, playback_progress_rx)
    }

    pub fn begin_library_import(&self, library_id: Uuid) -> LibraryImportGuard {
        self.active_library_imports.insert(library_id, ());
        LibraryImportGuard {
            library_id,
            active: Arc::clone(&self.active_library_imports),
        }
    }

    pub fn is_library_import_active(&self, library_id: Uuid) -> bool {
        self.active_library_imports.contains_key(&library_id)
    }

    pub fn notify_library_watchers(&self) {
        self.library_watchers_notify.notify_one();
    }

    pub fn notify_scheduled_tasks(&self) {
        self.scheduled_tasks_notify.notify_one();
    }

    /// Registers an in-process cancellation watch channel for a running task.
    /// Callers should perform a single database check after registering to cover
    /// a cancel request that raced ahead of task startup.
    pub fn register_task_cancellation(
        &self,
        key: impl Into<String>,
    ) -> (watch::Receiver<bool>, TaskCancellationGuard) {
        let key = key.into();
        let (tx, rx) = watch::channel(false);
        self.task_cancellations.insert(key.clone(), tx.clone());
        (
            rx,
            TaskCancellationGuard {
                key,
                tx,
                registry: Arc::clone(&self.task_cancellations),
            },
        )
    }

    pub fn cancel_running_task(&self, key: &str) -> bool {
        if let Some(entry) = self.task_cancellations.get(key) {
            let _ = entry.value().send(true);
            return true;
        }
        false
    }

    /// Cache a validated session locally and, when configured, in Redis for
    /// other app instances. Sessions remain authoritative in PostgreSQL.
    pub async fn cache_session(&self, token: String, session: SessionCache) {
        self.cache_session_locally(token.clone(), session.clone());
        if let Some(redis) = &self.redis {
            let key = session_cache_key(&token);
            let user_index = user_session_index_key(session.user_id);
            let device_index = device_session_index_key(&session.device_id);
            redis
                .set_json_indexed(
                    &key,
                    &session,
                    Duration::from_secs(600),
                    &[
                        (&user_index, Duration::from_secs(600)),
                        (&device_index, Duration::from_secs(600)),
                    ],
                )
                .await;
        }
    }

    fn cache_session_locally(&self, token: String, session: SessionCache) {
        if !self.sessions.contains_key(&token) && self.sessions.len() >= LOCAL_SESSION_CACHE_LIMIT {
            prune_local_session_cache(&self.sessions, &self.session_local_expiry);
        }
        self.sessions.insert(token.clone(), session);
        self.session_local_expiry
            .insert(token, std::time::Instant::now() + LOCAL_SHARED_SESSION_TTL);
    }

    pub async fn cached_session(&self, token: &str) -> Option<SessionCache> {
        if let Some(redis) = &self.redis {
            if self
                .session_local_expiry
                .get(token)
                .is_some_and(|expiry| *expiry > std::time::Instant::now())
                && let Some(session) = self.sessions.get(token)
            {
                return Some(session.clone());
            }
            match redis
                .get_json::<SessionCache>(&session_cache_key(token))
                .await
            {
                Ok(Some(session)) => {
                    // A shared-cache hit should enter the same short-lived
                    // process-local layer as a freshly validated session.
                    // HLS clients request many adjacent segments; without the
                    // expiry marker every segment would make another Redis
                    // round trip even though the session was just read.
                    self.cache_session_locally(token.to_string(), session.clone());
                    return Some(session);
                }
                Ok(None) => {
                    // Redis is the shared authority when configured. A miss
                    // must invalidate a stale local copy after logout or a
                    // cross-instance policy change.
                    self.sessions.remove(token);
                    self.session_local_expiry.remove(token);
                    return None;
                }
                // When a shared cache is configured, a Redis failure means
                // this process cannot know whether another instance revoked
                // the session. Force the caller to validate PostgreSQL rather
                // than accepting an indefinitely stale local entry.
                Err(()) => {
                    self.session_local_expiry.remove(token);
                    return None;
                }
            }
        }
        self.sessions.get(token).map(|session| session.clone())
    }

    pub async fn remove_cached_session(&self, token: &str) {
        let session = self.sessions.remove(token).map(|(_, session)| session);
        self.session_local_expiry.remove(token);
        if let Some(redis) = &self.redis {
            let key = session_cache_key(token);
            redis.delete(&key).await;
            if let Some(session) = session {
                redis
                    .remove_from_set(&user_session_index_key(session.user_id), &key)
                    .await;
                redis
                    .remove_from_set(&device_session_index_key(&session.device_id), &key)
                    .await;
            }
        }
    }

    pub async fn remove_cached_device_sessions(&self, device_id: &str) {
        let tokens: Vec<_> = self
            .sessions
            .iter()
            .filter(|entry| entry.value().device_id == device_id)
            .map(|entry| entry.key().clone())
            .collect();
        for token in tokens {
            self.remove_cached_session(&token).await;
        }
        if let Some(redis) = &self.redis {
            let index_key = device_session_index_key(device_id);
            redis.delete_indexed_members(&index_key, &[]).await;
        }
    }

    pub async fn remove_cached_user_sessions(&self, user_id: Uuid) {
        let tokens: Vec<_> = self
            .sessions
            .iter()
            .filter(|entry| entry.value().user_id == user_id)
            .map(|entry| entry.key().clone())
            .collect();
        for token in tokens {
            self.remove_cached_session(&token).await;
        }

        if let Some(redis) = &self.redis {
            let index_key = user_session_index_key(user_id);
            redis.delete_indexed_members(&index_key, &[]).await;
        }
    }

    pub async fn cached_visible_library_ids(&self, user_id: Uuid) -> Option<Vec<Uuid>> {
        if let Some(redis) = &self.redis {
            match redis
                .get_json::<Vec<Uuid>>(&format!("visible-libraries:{user_id}"))
                .await
            {
                Ok(Some(library_ids)) => {
                    self.visible_library_ids
                        .insert(user_id, library_ids.clone());
                    return Some(library_ids);
                }
                Ok(None) => {
                    self.visible_library_ids.remove(&user_id);
                    return None;
                }
                Err(()) => return None,
            }
        }
        self.visible_library_ids
            .get(&user_id)
            .map(|library_ids| library_ids.clone())
    }

    pub async fn cache_visible_library_ids(&self, user_id: Uuid, library_ids: Vec<Uuid>) {
        self.visible_library_ids
            .insert(user_id, library_ids.clone());
        if let Some(redis) = &self.redis {
            let key = format!("visible-libraries:{user_id}");
            redis
                .set_json_indexed(
                    &key,
                    &library_ids,
                    Duration::from_secs(300),
                    &[("visible-library-keys", Duration::from_secs(300))],
                )
                .await;
        }
    }

    /// Gets a current UserPolicy snapshot. When Redis is configured it is the
    /// cross-instance authority, matching the existing session and library
    /// visibility caches; a miss drops any stale in-process entry.
    pub async fn cached_user_policy(&self, user_id: Uuid) -> Option<serde_json::Value> {
        if let Some(redis) = &self.redis {
            let key = format!("user-policy:{user_id}");
            match redis.get_json::<serde_json::Value>(&key).await {
                Ok(Some(policy)) => {
                    self.user_policies.insert(user_id, policy.clone());
                    return Some(policy);
                }
                Ok(None) => {
                    self.user_policies.remove(&user_id);
                    return None;
                }
                Err(()) => return None,
            }
        }
        self.user_policies
            .get(&user_id)
            .map(|policy| policy.clone())
    }

    pub async fn cache_user_policy(&self, user_id: Uuid, policy: serde_json::Value) {
        self.user_policies.insert(user_id, policy.clone());
        if let Some(redis) = &self.redis {
            redis
                .set_json(
                    &format!("user-policy:{user_id}"),
                    &policy,
                    Duration::from_secs(300),
                )
                .await;
        }
    }

    pub async fn invalidate_all_visible_library_ids(&self) {
        self.visible_library_ids.clear();
        if let Some(redis) = &self.redis {
            redis
                .delete_indexed_members("visible-library-keys", &[])
                .await;
        }
        self.invalidate_media_read_cache().await;
    }

    pub async fn cached_media_read_json(&self, key: &str) -> Option<serde_json::Value> {
        let redis = self.redis.as_ref()?;
        redis.get_json(key).await.ok().flatten()
    }

    /// Read a cache entry whose contents depend on one user's authorization
    /// or playback state. The user namespace is applied here so callers
    /// cannot accidentally share a logical key across accounts.
    pub async fn cached_user_media_read_json(
        &self,
        user_id: Uuid,
        key: &str,
    ) -> Option<serde_json::Value> {
        self.cached_media_read_json(&user_media_read_cache_key(user_id, key))
            .await
    }

    /// Store a response that is independent of an individual user's playback
    /// state and authorization.  It still participates in the global media
    /// invalidation set used after library and metadata changes.
    pub async fn cache_media_read_json(&self, key: &str, value: &serde_json::Value, ttl: Duration) {
        let Some(redis) = &self.redis else { return };
        redis
            .set_json_indexed(
                key,
                value,
                ttl,
                &[("media-read-keys", MEDIA_READ_INDEX_TTL)],
            )
            .await;
    }

    /// Store a media response whose contents are scoped to one user (for
    /// example library visibility or favourites).  The per-user index lets
    /// policy and play-state updates invalidate only that user's entries.
    pub async fn cache_user_media_read_json(
        &self,
        user_id: Uuid,
        key: &str,
        value: &serde_json::Value,
        ttl: Duration,
    ) {
        let Some(redis) = &self.redis else { return };
        let key = user_media_read_cache_key(user_id, key);
        let user_index = format!("user-media-read-keys:{user_id}");
        redis
            .set_json_indexed(
                &key,
                value,
                ttl,
                &[
                    ("media-read-keys", MEDIA_READ_INDEX_TTL),
                    (&user_index, MEDIA_READ_INDEX_TTL),
                ],
            )
            .await;
    }

    pub async fn invalidate_media_read_cache(&self) {
        let Some(redis) = &self.redis else { return };
        redis.delete_indexed_members("media-read-keys", &[]).await;
    }

    pub async fn invalidate_user_media_read_cache(&self, user_id: Uuid) {
        let Some(redis) = &self.redis else { return };
        let index_key = format!("user-media-read-keys:{user_id}");
        redis
            .delete_indexed_members(&index_key, &["media-read-keys"])
            .await;
    }

    pub async fn invalidate_user_authorization_cache(&self, user_id: Uuid) {
        self.remove_cached_user_sessions(user_id).await;
        self.visible_library_ids.remove(&user_id);
        self.user_policies.remove(&user_id);
        self.invalidate_user_media_read_cache(user_id).await;
        if let Some(redis) = &self.redis {
            redis.delete(&format!("visible-libraries:{user_id}")).await;
            redis.delete(&format!("user-policy:{user_id}")).await;
        }
    }

    pub fn cache_public_resource(&self, public_id: i64, resource: MediaResourceRef) {
        if !self.public_resource_ids.contains_key(&public_id)
            && self.public_resource_ids.len() >= LOCAL_PUBLIC_RESOURCE_ID_CACHE_LIMIT
        {
            self.public_resource_ids.clear();
        }
        self.public_resource_ids.insert(public_id, resource);
        self.cache_media_resource_kind(resource.id, resource.kind);
    }

    pub fn cache_media_resource_kind(&self, id: Uuid, kind: MediaResourceKind) {
        if !self.media_resource_kinds.contains_key(&id)
            && self.media_resource_kinds.len() >= LOCAL_PUBLIC_RESOURCE_ID_CACHE_LIMIT
        {
            self.media_resource_kinds.clear();
        }
        self.media_resource_kinds.insert(id, kind);
    }

    pub async fn cached_device_disabled(&self, device_id: &str) -> Option<bool> {
        if let Some(redis) = &self.redis {
            match redis
                .get_json::<bool>(&format!("device-disabled:{device_id}"))
                .await
            {
                Ok(Some(disabled)) => {
                    self.insert_device_disabled_locally(device_id.to_string(), disabled);
                    return Some(disabled);
                }
                Ok(None) => {
                    self.device_disabled.remove(device_id);
                    return None;
                }
                Err(()) => return None,
            }
        }
        self.device_disabled.get(device_id).map(|value| *value)
    }

    pub async fn cache_device_disabled(&self, device_id: String, disabled: bool) {
        self.insert_device_disabled_locally(device_id.clone(), disabled);
        if let Some(redis) = &self.redis {
            redis
                .set_json(
                    &format!("device-disabled:{device_id}"),
                    &disabled,
                    Duration::from_secs(300),
                )
                .await;
        }
    }

    fn insert_device_disabled_locally(&self, device_id: String, disabled: bool) {
        if !self.device_disabled.contains_key(&device_id)
            && self.device_disabled.len() >= LOCAL_DEVICE_DISABLED_CACHE_LIMIT
        {
            self.device_disabled.clear();
        }
        self.device_disabled.insert(device_id, disabled);
    }

    pub async fn remove_cached_device_disabled(&self, device_id: &str) {
        self.device_disabled.remove(device_id);
        if let Some(redis) = &self.redis {
            redis.delete(&format!("device-disabled:{device_id}")).await;
        }
    }

    /// 向所有 WebSocket 客户端广播消息
    pub fn broadcast_ws(&self, msg: WsMessage) {
        if let Ok(json) = serde_json::to_string(&msg) {
            let _ = self.ws_broadcast_tx.send(json);
        }
    }

    /// Broadcast operational session state only to administrator WebSockets.
    pub fn broadcast_admin_ws(&self, msg: WsMessage) {
        if let Ok(json) = serde_json::to_string(&msg) {
            let _ = self.ws_admin_broadcast_tx.send(json);
        }
    }

    pub async fn ffmpeg_path(&self) -> PathBuf {
        self.runtime_config
            .read()
            .await
            .ffmpeg_path
            .clone()
            .unwrap_or_else(|| self.config.ffmpeg_path.clone())
    }

    pub async fn ffprobe_path(&self) -> PathBuf {
        self.runtime_config
            .read()
            .await
            .ffprobe_path
            .clone()
            .unwrap_or_else(|| self.config.ffprobe_path.clone())
    }

    pub async fn ffdetect_path(&self) -> Option<PathBuf> {
        self.runtime_config.read().await.ffdetect_path.clone()
    }

    pub async fn ffmpeg_environment(&self) -> Vec<(String, String)> {
        self.runtime_config
            .read()
            .await
            .ffmpeg_linux_variables
            .active_environment()
    }
}

fn prune_local_session_cache(
    sessions: &DashMap<String, SessionCache>,
    expiry: &DashMap<String, std::time::Instant>,
) {
    let now = std::time::Instant::now();
    let expired = expiry
        .iter()
        .filter(|entry| *entry.value() <= now)
        .map(|entry| entry.key().clone())
        .collect::<Vec<_>>();
    for expired_token in expired {
        sessions.remove(&expired_token);
        expiry.remove(&expired_token);
    }
    // Redis or PostgreSQL remains authoritative. This hard ceiling is
    // preferable to retaining every historical device token forever on a
    // long-running, public installation.
    if sessions.len() >= LOCAL_SESSION_CACHE_LIMIT {
        sessions.clear();
        expiry.clear();
    }
}

fn session_cache_key(token: &str) -> String {
    format!("session:{}", hex::encode(Sha256::digest(token.as_bytes())))
}

fn user_session_index_key(user_id: Uuid) -> String {
    format!("user-sessions:{user_id}")
}

fn device_session_index_key(device_id: &str) -> String {
    format!(
        "device-sessions:{}",
        hex::encode(Sha256::digest(device_id.as_bytes()))
    )
}

fn user_media_read_cache_key(user_id: Uuid, key: &str) -> String {
    format!("user-media:{user_id}:{key}")
}

#[cfg(test)]
mod tests {
    use super::{
        FfmpegLinuxVariables, LOCAL_SESSION_CACHE_LIMIT, SessionCache, prune_local_session_cache,
        session_cache_key, user_media_read_cache_key,
    };
    use uuid::Uuid;

    #[test]
    fn ffmpeg_environment_keeps_only_enabled_nonempty_variables() {
        let variables = FfmpegLinuxVariables {
            use_custom_ld_library_path: true,
            custom_ld_library_path: "/opt/linger/lib".into(),
            use_custom_lib_va_drivers_path: true,
            custom_lib_va_drivers_path: " ".into(),
            use_custom_lib_va_driver_name: true,
            custom_lib_va_driver_name: "i965".into(),
            ..Default::default()
        };

        assert_eq!(
            variables.active_environment(),
            vec![
                ("LD_LIBRARY_PATH".into(), "/opt/linger/lib".into()),
                ("LIBVA_DRIVER_NAME".into(), "i965".into()),
            ]
        );
    }

    #[test]
    fn session_cache_key_does_not_expose_the_access_token() {
        let token = "sensitive-session-token";
        let key = session_cache_key(token);
        assert!(key.starts_with("session:"));
        assert!(!key.contains(token));
    }

    #[test]
    fn user_media_cache_keys_are_isolated_by_user() {
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);

        assert_ne!(
            user_media_read_cache_key(first, "latest"),
            user_media_read_cache_key(second, "latest")
        );
    }

    #[test]
    fn local_session_cache_prunes_expired_entries_at_its_limit() {
        let sessions = dashmap::DashMap::new();
        let expiry = dashmap::DashMap::new();
        let expired_at = std::time::Instant::now() - std::time::Duration::from_secs(1);
        for index in 0..LOCAL_SESSION_CACHE_LIMIT {
            let token = format!("expired-{index}");
            sessions.insert(
                token.clone(),
                SessionCache {
                    session_id: token.clone(),
                    user_id: Uuid::nil(),
                    device_id: "device".into(),
                    is_admin: false,
                    client_name: None,
                    device_name: None,
                },
            );
            expiry.insert(token, expired_at);
        }
        prune_local_session_cache(&sessions, &expiry);
        sessions.insert(
            "fresh".into(),
            SessionCache {
                session_id: "fresh".into(),
                user_id: Uuid::nil(),
                device_id: "device".into(),
                is_admin: false,
                client_name: None,
                device_name: None,
            },
        );

        assert_eq!(sessions.len(), 1);
        assert!(sessions.contains_key("fresh"));
    }

    #[test]
    fn task_cancellation_guard_signals_and_cleans_up_channel() {
        let registry = std::sync::Arc::new(dashmap::DashMap::new());
        let (tx, rx) = tokio::sync::watch::channel(false);
        registry.insert("markers".to_string(), tx.clone());
        let guard = super::TaskCancellationGuard {
            key: "markers".to_string(),
            tx,
            registry: std::sync::Arc::clone(&registry),
        };

        assert!(!*rx.borrow());
        let _ = registry.get("markers").unwrap().send(true);
        assert!(*rx.borrow());

        drop(guard);
        assert!(!registry.contains_key("markers"));
    }
}
