use crate::{
    cache::{RedisCache, RedisCacheError},
    concurrency::{DynamicGate, ProviderRateLimiter, RemoteStrmThrottle},
    config::{
        AppConfig, DEFAULT_IO_SEMAPHORE_LIMIT, DEFAULT_ITEM_DETAIL_CACHE_LIMIT,
        DEFAULT_SCAN_DELETE_PROTECT_MAX_RATIO_PERCENT, DEFAULT_SCAN_DELETE_PROTECT_MIN_ITEMS,
        MAX_ITEM_DETAIL_CACHE_LIMIT, MIN_ITEM_DETAIL_CACHE_LIMIT, auto_probe_concurrency,
        available_logical_cpus,
    },
    jobs::{
        ActiveJobGuard, ActiveJobTracker, CancelReason, JobCancelGuard, JobCancellationRegistry,
    },
};
use bytes::Bytes;
use dashmap::{DashMap, DashSet};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, RwLock, Semaphore, broadcast, mpsc, watch};
use uuid::Uuid;

mod media_cache;
mod settings;
use media_cache::*;
mod auth_cache;
pub use auth_cache::*;
mod access_cache;
mod jobs;
pub use jobs::*;
mod events;
pub use events::*;

// Media-read payloads are intentionally short lived (currently at most one
// minute).  Keep their invalidation indexes longer than any payload so a
// library scan cannot leave a still-live value behind merely because a newer,
// shorter-lived key reset the set expiry.
const MEDIA_READ_INDEX_KEY: &str = "media-read-keys";
const MEDIA_READ_INDEX_TTL: Duration = Duration::from_secs(300);
const LOCAL_SHARED_SESSION_TTL: Duration = Duration::from_secs(5);
const LOCAL_STANDALONE_SESSION_TTL: Duration = Duration::from_secs(600);
const LOCAL_SESSION_CACHE_LIMIT: usize = 16_384;
const LOCAL_USER_POLICY_TTL: Duration = Duration::from_secs(300);
const LOCAL_USER_POLICY_CACHE_LIMIT: usize = 4096;
const LOCAL_DEVICE_DISABLED_CACHE_LIMIT: usize = 16_384;
const LOCAL_MEDIA_RESOURCE_KIND_CACHE_LIMIT: usize = 262_144;
const RECENTLY_DELETED_PATH_TTL: Duration = Duration::from_secs(60);
const RECENTLY_DELETED_PATH_LIMIT: usize = 4096;
const LOG_BROADCAST_CAPACITY: usize = 512;

pub const TMDB_MIN_INTERVAL: Duration = Duration::from_millis(100);
pub const TVDB_MIN_INTERVAL: Duration = Duration::from_millis(200);
pub const FANART_MIN_INTERVAL: Duration = Duration::from_millis(200);
pub const BANGUMI_MIN_INTERVAL: Duration = Duration::from_millis(350);

/// Live per-session WebSocket registration. Keeping the only broadcast `Sender`
/// inside `AppState::ws_connections` (never cloned into the socket task) ensures
/// revoking a session, user, or device immediately closes the socket's receiver.
#[derive(Clone)]
pub struct WsSessionConnection {
    pub connection_id: u64,
    pub user_id: Uuid,
    pub device_id: String,
    token_hash: [u8; 32],
    pub tx: broadcast::Sender<String>,
}

/// Identifies which backing table owns an externally addressable Emby resource
/// ID allocated from the shared `emby_public_media_id_seq` sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaResourceKind {
    MediaVersion,
    Library,
    Playlist,
    Collection,
    Person,
    Genre,
}

pub const ENHANCEMENTS_SETTING_KEY: &str = "linlang_enhancements_v1";
pub const PLAYBACK_TRACK_PREFERENCES_SETTING_KEY: &str = "playback_track_preferences";

const MAX_TRACK_LANGUAGE_ORDER_LEN: usize = 16;

const KNOWN_TRACK_LANGUAGE_TOKENS: &[&str] = &[
    "original",
    "zh-mandarin",
    "zh-cantonese",
    "zh-hans-bilingual",
    "zh-hans",
    "zh-hant-bilingual",
    "zh-hant",
    "zho",
    "eng",
    "jpn",
    "kor",
    "fra",
    "deu",
    "spa",
    "rus",
    "ita",
    "por",
    "ara",
    "hin",
    "tha",
    "vie",
    "ind",
    "msa",
];

pub fn sanitize_track_language_token(raw: &str) -> Option<String> {
    let normalized = raw.trim().to_ascii_lowercase().replace('_', "-");
    if normalized.is_empty() {
        return None;
    }
    if KNOWN_TRACK_LANGUAGE_TOKENS.contains(&normalized.as_str()) {
        return Some(normalized);
    }
    let is_iso_code =
        (2..=3).contains(&normalized.len()) && normalized.bytes().all(|b| b.is_ascii_lowercase());
    is_iso_code.then_some(normalized)
}

pub fn sanitize_track_language_tokens<I, S>(tokens: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = Vec::new();
    for raw in tokens {
        if out.len() >= MAX_TRACK_LANGUAGE_ORDER_LEN {
            break;
        }
        if let Some(token) = sanitize_track_language_token(raw.as_ref())
            && !out.contains(&token)
        {
            out.push(token);
        }
    }
    out
}

pub fn sanitize_subtitle_mode(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "smart" => "Smart",
        "always" => "Always",
        "default" => "Default",
        "onlyforced" | "only_forced" | "only-forced" => "OnlyForced",
        "hearingimpaired" | "hearing_impaired" | "hearing-impaired" => "HearingImpaired",
        "none" => "None",
        _ => "Smart",
    }
    .to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct PlaybackTrackPreferences {
    pub audio_language_order: Vec<String>,
    pub subtitle_language_order: Vec<String>,
    pub subtitle_mode: String,
    pub prefer_external_subtitles: bool,
    pub prefer_ass_subtitles: bool,
    pub prefer_text_subtitles: bool,
}

impl Default for PlaybackTrackPreferences {
    fn default() -> Self {
        Self {
            audio_language_order: vec!["original".to_string()],
            subtitle_language_order: vec![
                "zh-hans-bilingual".into(),
                "zh-hans".into(),
                "zh-hant-bilingual".into(),
                "zh-hant".into(),
                "zho".into(),
            ],
            subtitle_mode: "Smart".to_string(),
            prefer_external_subtitles: true,
            prefer_ass_subtitles: true,
            prefer_text_subtitles: true,
        }
    }
}

impl PlaybackTrackPreferences {
    pub fn sanitized(mut self) -> Self {
        self.audio_language_order = sanitize_track_language_tokens(self.audio_language_order);
        self.subtitle_language_order = sanitize_track_language_tokens(self.subtitle_language_order);
        self.subtitle_mode = sanitize_subtitle_mode(&self.subtitle_mode);
        self
    }

    pub fn from_json_str(raw: &str) -> Self {
        serde_json::from_str::<Self>(raw)
            .unwrap_or_default()
            .sanitized()
    }

    pub fn from_json_value(value: &serde_json::Value) -> Self {
        serde_json::from_value::<Self>(value.clone())
            .unwrap_or_default()
            .sanitized()
    }
}

pub use emby_dto::admin::enhancements::{
    EnhancementGlobalConfig as EnhancementConfig, MediaInfoPersistMode,
};

/// Cached client-network trust configuration (`is_behind_proxy` + configured LAN ranges).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientNetworkConfig {
    pub is_behind_proxy: bool,
    pub local_networks: Vec<String>,
}

/// 运行时可修改的配置（通过 API 写入数据库，热更新无需重启）
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub posterizarr: crate::posterizarr::PosterizarrRuntimeConfig,
    pub tmdb_api_key: Option<String>,
    pub tvdb_api_key: Option<String>,
    pub fanart_api_key: Option<String>,
    pub bangumi_access_token: Option<String>,
    pub opensubtitles_api_key: Option<String>,
    pub opensubtitles_username: Option<String>,
    pub opensubtitles_password: Option<String>,
    pub server_name: Option<String>,
    pub preferred_metadata_language: Option<String>,
    pub metadata_country_code: Option<String>,
    /// HTTP 代理地址，如 "http://127.0.0.1:7890"
    pub http_proxy: Option<String>,
    /// 硬件转码偏好: none / auto / vaapi / qsv / nvenc
    pub hardware_acceleration: String,
    /// 硬解转码在首片/首字节前非零退出时自动回退软件转码（默认关闭，防止低功耗设备 CPU 飙升）
    pub allow_hw_transcode_software_fallback: bool,
    /// 允许服务端实时提取本地视频内嵌字幕（默认关闭，保护网盘挂载与降低 I/O）
    pub enable_subtitle_extraction: bool,
    /// 允许服务端实时提取本地视频内嵌字体等附件（默认关闭）
    pub enable_on_the_fly_attachment_extraction: bool,
    /// 反向代理与局域网白名单缓存（None 表示尚未从数据库加载）
    pub client_network: Option<ClientNetworkConfig>,
    /// 是否启用局域网 UDP 7359 自动发现
    pub discovery_enabled: bool,
    /// 局域网自动发现通告地址（留空时按路由表自动推导本机局域网 IP + 端口）
    pub discovery_advertise_url: Option<String>,
    /// 挂载异常/大批量误删保护的最小基线条目数
    pub scan_delete_protect_min_items: usize,
    /// 单次全量扫描允许自动删除的最大占比（0-100，设为 100 关闭比例保护）
    pub scan_delete_protect_max_ratio_percent: u8,
    /// 全局媒体增强与后台自动化策略
    pub enhancements: EnhancementConfig,
    /// 全局默认音轨与字幕语言偏好策略
    pub playback_track_preferences: PlaybackTrackPreferences,
    /// Test-only TMDB API base override (never populated from production config, env, or routes).
    #[doc(hidden)]
    pub tmdb_api_base_override: Option<String>,
}

impl RuntimeConfig {
    pub fn effective_metadata_country(&self) -> &str {
        self.metadata_country_code
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("US")
    }
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            posterizarr: Default::default(),
            tmdb_api_key: None,
            tvdb_api_key: None,
            fanart_api_key: None,
            bangumi_access_token: None,
            opensubtitles_api_key: None,
            opensubtitles_username: None,
            opensubtitles_password: None,
            server_name: None,
            preferred_metadata_language: None,
            metadata_country_code: None,
            http_proxy: None,
            hardware_acceleration: "none".to_string(),
            allow_hw_transcode_software_fallback: false,
            enable_subtitle_extraction: false,
            enable_on_the_fly_attachment_extraction: false,
            client_network: None,
            discovery_enabled: true,
            discovery_advertise_url: None,
            scan_delete_protect_min_items: DEFAULT_SCAN_DELETE_PROTECT_MIN_ITEMS,
            scan_delete_protect_max_ratio_percent: DEFAULT_SCAN_DELETE_PROTECT_MAX_RATIO_PERCENT,
            enhancements: EnhancementConfig::default(),
            playback_track_preferences: PlaybackTrackPreferences::default(),
            tmdb_api_base_override: None,
        }
    }
}

pub fn non_empty_config_value(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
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

    /// Multi-device API-key session cache: (token, device_id) -> SessionCache
    api_key_sessions: Arc<DashMap<(String, String), SessionCache>>,
    api_key_session_local_expiry: Arc<DashMap<(String, String), std::time::Instant>>,

    /// Monotonic epoch bumped at the start of any authorization or device-ban
    /// invalidation so racing cache fills never publish stale policy/device state.
    auth_cache_epoch: Arc<AtomicU64>,

    /// 设备禁用状态缓存: device_id -> is_disabled
    pub device_disabled: Arc<DashMap<String, bool>>,

    /// 用户可见媒体库缓存: user_id -> library ids
    pub visible_library_ids: Arc<DashMap<Uuid, Vec<i64>>>,
    visible_library_ids_epoch: Arc<AtomicU64>,

    /// UserPolicy changes far less often than media browse requests. Keeping
    /// its JSON available avoids separately loading the same user for library
    /// visibility, rating, tag and download-policy checks in one request.
    pub user_policies: Arc<DashMap<Uuid, serde_json::Value>>,
    user_policy_local_expiry: Arc<DashMap<Uuid, std::time::Instant>>,

    /// Resource IDs are allocated from `emby_public_media_id_seq` and never
    /// remap to another table. Cache positive kind lookups so polymorphic item
    /// and image endpoints dispatch directly without repeating multi-table
    /// probes.
    pub media_resource_kinds: Arc<DashMap<i64, MediaResourceKind>>,

    /// A bounded first-level cache for hot item detail payloads owned by
    /// AppState so every caller (API routes, scanner, background workers)
    /// invalidates it coherently with Redis.
    item_detail_local_cache: Arc<StdRwLock<LocalItemDetailCache>>,
    media_read_cache_epoch: Arc<AtomicU64>,
    user_media_cache_epochs: Arc<DashMap<Uuid, u64>>,
    /// Advances only on catalog/artwork/global invalidations (never on per-user
    /// playstate updates), so shared catalog caches such as image target
    /// metadata stay hot while users play media.
    catalog_media_cache_epoch: Arc<AtomicU64>,
    global_cache_epoch: Arc<AtomicU64>,
    item_detail_cache_limit: Arc<AtomicUsize>,

    /// A migration invokes its own index-only scan and then writes source
    /// metadata. Normal enrichment must not race those writes.
    active_library_imports: Arc<DashMap<i64, ()>>,

    /// Paths recently removed by Linlang's own delete endpoints (scoped per
    /// `(library_id, canonical_path)`) so the resulting CD2 / inotify `Deleted`
    /// echo is ignored only for the library that already removed the catalog row.
    recently_deleted_paths: Arc<DashMap<(i64, String), Instant>>,

    /// Serializes `/System/Configuration` and `/Linlang/Enhancements` updates
    /// so concurrent admin writes apply in the same order in DB and memory.
    pub system_config_update_lock: Arc<tokio::sync::Mutex<()>>,

    /// Per-library mutex serializing library scans with realtime TV orphan
    /// hierarchy pruning so newly created Series/Season rows are never deleted
    /// before their episodes are inserted.
    library_scan_locks: Arc<DashMap<i64, Arc<tokio::sync::Mutex<()>>>>,

    /// Flags libraries that deferred realtime TV orphan pruning because a scan
    /// was already running; the active scan drains this flag before finishing.
    pending_tv_orphan_prunes: Arc<DashMap<i64, ()>>,

    /// 文件 I/O 并发信号量（扫描时限流）
    pub io_semaphore: Arc<Semaphore>,

    /// 媒体探测底层并发信号量（按可用逻辑核数自适应收敛为 2..=16，避免小核容器创建过多并发探测线程）
    pub probe_semaphore: Arc<Semaphore>,

    /// 进程级后台重任务共享 CPU 预算信号量（可用逻辑核数一半、至少 1）：
    /// 统一约束后台扫描探测、BIF/章节抽帧 FFmpeg 与片头指纹 FFmpeg，
    /// 不约束前台 PlaybackInfo、转码、海报渲染及网盘限速睡眠。
    pub background_cpu_budget: Arc<Semaphore>,

    /// 进程级全局后台媒体信息探测并发门控（由「媒体增强」热更新，扫描/手动刷新共享）
    pub background_probe_gate: Arc<DynamicGate>,

    /// 进程级全局元数据刮削并发门控（由「媒体增强」热更新，扫描/追更/手动刷新共享）
    pub metadata_scrape_gate: Arc<DynamicGate>,

    /// 进程级全局片头片尾与视频缩略图分析并发门控（由「媒体增强」热更新，片头/缩略图共享）
    pub analysis_gate: Arc<DynamicGate>,

    /// 进程级远程 STRM 后台探测最小请求间隔限流器（跨扫描共享，取得执行许可后限流）
    pub remote_strm_throttle: Arc<RemoteStrmThrottle>,

    /// 防止手动/后台中文搜索索引重建并发重入
    pub search_index_rebuild_running: Arc<AtomicBool>,

    /// Scans, refreshes and searches share each provider's pacing and cooldown.
    pub tmdb_rate_limiter: Arc<ProviderRateLimiter>,
    pub tvdb_rate_limiter: Arc<ProviderRateLimiter>,
    pub fanart_rate_limiter: Arc<ProviderRateLimiter>,
    pub bangumi_rate_limiter: Arc<ProviderRateLimiter>,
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

    /// Wakes the metadata scrape resume worker when new durable scrape rows
    /// are enqueued or deferred so an empty queue incurs zero idle wakeups.
    pub scrape_queue_notify: Arc<Notify>,

    job_cancellations: JobCancellationRegistry,
    active_jobs: ActiveJobTracker,
    claimed_tasks: Arc<DashMap<String, ClaimedTask>>,

    /// 活跃会话上报通道：auth 中间件每次命中缓存时尝试发送 session id，
    /// 后台任务批量更新 last_activity_date，避免每次请求都写数据库。
    /// It is deliberately bounded: a dropped duplicate activity report is
    /// harmless, while an unbounded queue can grow with every media segment.
    pub activity_tx: mpsc::Sender<String>,

    /// 播放进度上报通道。进度是高频、可合并的状态，后台只持久化每个
    /// 会话最新的位置，避免每个客户端心跳直接写 PostgreSQL。
    pub playback_progress_tx: mpsc::Sender<PlaybackProgressUpdate>,

    /// Optional bounded channel feeding the asynchronous Emby-compatible
    /// Webhook dispatcher. `None` when webhooks are not attached (e.g. unit
    /// tests), making `emit_webhook` a zero-cost no-op.
    pub webhook_tx: Option<mpsc::Sender<crate::webhook::WebhookEvent>>,
    pub posterizarr_dispatch_tx: Option<mpsc::Sender<crate::posterizarr::PosterizarrDispatchEvent>>,

    /// Fast-path atomic flag toggled by `WebhookService::reload` indicating
    /// whether any enabled webhook currently subscribes to `library.deleted`.
    /// Keeps delete hot paths completely DB-query-free when webhooks are unused.
    webhook_has_deleted_subscribers: Arc<AtomicBool>,

    /// Optional bounded channel feeding the asynchronous Trakt / DuckLog
    /// scrobble dispatcher. `None` when scrobbling is not attached.
    pub scrobble_tx: Option<mpsc::Sender<crate::scrobble::ScrobbleEvent>>,

    /// Fast-path user set toggled by `ScrobbleState::reload` containing users
    /// that currently have at least one enabled Trakt or DuckLog account.
    /// Keeps playback / favorite hot paths DB-free and allocation-free for
    /// users who have not enabled any scrobble integration.
    scrobble_active_users: Arc<DashSet<Uuid>>,

    /// Optional non-blocking coalescing queue feeding the asynchronous
    /// Playback Reporting worker. `None` when playback reporting is not
    /// attached (e.g. isolated unit tests).
    pub playback_reporting_queue: Option<crate::playback_reporting::PlaybackReportingQueue>,

    /// WebSocket 连接管理：session_id -> live connection record
    /// 用于向特定会话推送消息并在会话/用户/设备失效时立即断开连接
    pub ws_connections: Arc<DashMap<String, WsSessionConnection>>,
    ws_connection_seq: Arc<AtomicU64>,

    /// 全局 WebSocket 广播通道（向所有连接的客户端广播）
    pub ws_broadcast_tx: Arc<tokio::sync::broadcast::Sender<String>>,

    /// Administrative events such as metadata refreshes and migration progress.
    pub ws_admin_broadcast_tx: Arc<broadcast::Sender<String>>,

    /// Live tracing log lines broadcast in-process to admin log streams,
    /// avoiding per-connection disk polling on the active log file.
    pub log_broadcast_tx: Arc<broadcast::Sender<String>>,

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
        let (ws_broadcast_tx, _) = broadcast::channel(256);
        let (ws_admin_broadcast_tx, _) = broadcast::channel(256);
        let (log_broadcast_tx, _) = broadcast::channel(LOG_BROADCAST_CAPACITY);
        let defaults = EnhancementConfig::default();
        let state = Self {
            db,
            io_semaphore: Arc::new(Semaphore::new(DEFAULT_IO_SEMAPHORE_LIMIT)),
            probe_semaphore: Arc::new(Semaphore::new(available_logical_cpus().clamp(2, 16))),
            background_cpu_budget: Arc::new(Semaphore::new(auto_probe_concurrency())),
            background_probe_gate: Arc::new(DynamicGate::new(defaults.media_info_concurrency)),
            metadata_scrape_gate: Arc::new(DynamicGate::new(defaults.metadata_scrape_concurrency)),
            analysis_gate: Arc::new(DynamicGate::new(defaults.marker_detection_concurrency)),
            remote_strm_throttle: Arc::new(RemoteStrmThrottle::new()),
            search_index_rebuild_running: Arc::new(AtomicBool::new(false)),
            tmdb_rate_limiter: Arc::new(ProviderRateLimiter::new(5, TMDB_MIN_INTERVAL)),
            tvdb_rate_limiter: Arc::new(ProviderRateLimiter::new(3, TVDB_MIN_INTERVAL)),
            fanart_rate_limiter: Arc::new(ProviderRateLimiter::new(3, FANART_MIN_INTERVAL)),
            bangumi_rate_limiter: Arc::new(ProviderRateLimiter::new(2, BANGUMI_MIN_INTERVAL)),
            intro_detection_semaphore: Arc::new(Semaphore::new(1)),
            video_preview_semaphore: Arc::new(Semaphore::new(1)),
            tvdb_token: Arc::new(RwLock::new(None)),
            config,
            redis,
            sessions: Arc::new(DashMap::new()),
            session_local_expiry: Arc::new(DashMap::new()),
            api_key_sessions: Arc::new(DashMap::new()),
            api_key_session_local_expiry: Arc::new(DashMap::new()),
            auth_cache_epoch: Arc::new(AtomicU64::new(0)),
            device_disabled: Arc::new(DashMap::new()),
            visible_library_ids: Arc::new(DashMap::new()),
            visible_library_ids_epoch: Arc::new(AtomicU64::new(0)),
            user_policies: Arc::new(DashMap::new()),
            user_policy_local_expiry: Arc::new(DashMap::new()),
            media_resource_kinds: Arc::new(DashMap::new()),
            item_detail_local_cache: Arc::default(),
            media_read_cache_epoch: Arc::new(AtomicU64::new(0)),
            user_media_cache_epochs: Arc::new(DashMap::new()),
            catalog_media_cache_epoch: Arc::new(AtomicU64::new(0)),
            global_cache_epoch: Arc::new(AtomicU64::new(0)),
            item_detail_cache_limit: Arc::new(AtomicUsize::new(DEFAULT_ITEM_DETAIL_CACHE_LIMIT)),
            active_library_imports: Arc::new(DashMap::new()),
            recently_deleted_paths: Arc::new(DashMap::new()),
            system_config_update_lock: Arc::new(tokio::sync::Mutex::new(())),
            library_scan_locks: Arc::new(DashMap::new()),
            pending_tv_orphan_prunes: Arc::new(DashMap::new()),
            fs_event_tx,
            library_watchers_notify: Arc::new(Notify::new()),
            scheduled_tasks_notify: Arc::new(Notify::new()),
            scrape_queue_notify: Arc::new(Notify::new()),
            job_cancellations: JobCancellationRegistry::new(),
            active_jobs: ActiveJobTracker::new(),
            claimed_tasks: Arc::new(DashMap::new()),
            activity_tx,
            playback_progress_tx,
            webhook_tx: None,
            posterizarr_dispatch_tx: None,
            webhook_has_deleted_subscribers: Arc::new(AtomicBool::new(false)),
            scrobble_tx: None,
            scrobble_active_users: Arc::new(DashSet::new()),
            playback_reporting_queue: None,
            ws_connections: Arc::new(DashMap::new()),
            ws_connection_seq: Arc::new(AtomicU64::new(1)),
            ws_broadcast_tx: Arc::new(ws_broadcast_tx),
            ws_admin_broadcast_tx: Arc::new(ws_admin_broadcast_tx),
            log_broadcast_tx: Arc::new(log_broadcast_tx),
            runtime_config: Arc::new(RwLock::new(RuntimeConfig::default())),
        };
        (state, activity_rx, playback_progress_rx)
    }
}

#[cfg(test)]
mod tests;
