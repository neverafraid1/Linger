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

struct LocalItemDetailCacheEntry {
    value: LocalItemDetailCacheValue,
    expires_at: Instant,
    epoch: u64,
    user_epoch: u64,
    user: Option<Uuid>,
    item: Option<i64>,
}

#[derive(Default)]
struct CacheScope {
    invalidated_at: u64,
    entries: usize,
}

// All indexes change under the same write lock. Invalidations only mark
// affected scopes. Expiry-ordered eviction retires stale entries and their
// scope metadata without sweeping the map or retaining old versions of keys.
#[derive(Default)]
struct LocalItemDetailCache {
    entries: HashMap<Arc<str>, LocalItemDetailCacheEntry>,
    expiry: BTreeSet<(Instant, Arc<str>)>,
    users: HashMap<Uuid, CacheScope>,
    items: HashMap<i64, CacheScope>,
}

impl LocalItemDetailCache {
    fn is_entry_invalid(&self, entry: &LocalItemDetailCacheEntry, now: Instant) -> bool {
        let user = entry.user.and_then(|id| self.users.get(&id));
        let item = entry.item.and_then(|id| self.items.get(&id));
        entry.expires_at <= now
            || user.is_some_and(|scope| scope.invalidated_at > entry.user_epoch)
            || item.is_some_and(|scope| scope.invalidated_at > entry.epoch)
    }

    fn get(&self, key: &str) -> Option<&LocalItemDetailCacheValue> {
        let entry = self.entries.get(key)?;
        if self.is_entry_invalid(entry, Instant::now()) {
            return None;
        }
        Some(&entry.value)
    }

    fn invalidate_user(&mut self, user_id: Uuid, user_epoch: u64) {
        if let Some(scope) = self.users.get_mut(&user_id) {
            scope.invalidated_at = user_epoch;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn insert(
        &mut self,
        key: String,
        value: LocalItemDetailCacheValue,
        ttl: Duration,
        epoch: u64,
        expected_user_epoch: Option<u64>,
        user_epochs: &DashMap<Uuid, u64>,
        limit: usize,
    ) {
        let (user, item) = item_detail_scopes(&key);
        let user_epoch = user
            .and_then(|id| user_epochs.get(&id).map(|v| *v))
            .unwrap_or(0);
        if let Some(expected_u) = expected_user_epoch
            && user_epoch != expected_u
        {
            return;
        }
        let key: Arc<str> = key.into();
        if let Some(old) = self.entries.remove(&key) {
            self.expiry.remove(&(old.expires_at, key.clone()));
            self.release_scopes(old);
        }
        self.trim_to(limit.saturating_sub(1));
        if let Some(id) = user {
            self.users.entry(id).or_default().entries += 1;
        }
        if let Some(id) = item {
            self.items.entry(id).or_default().entries += 1;
        }
        let expires_at = Instant::now() + ttl;
        self.expiry.insert((expires_at, key.clone()));
        self.entries.insert(
            key,
            LocalItemDetailCacheEntry {
                value,
                expires_at,
                epoch,
                user_epoch,
                user,
                item,
            },
        );
    }

    fn trim_to(&mut self, limit: usize) {
        if self.entries.len() <= limit {
            return;
        }
        let now = Instant::now();
        while let Some((expires_at, _)) = self.expiry.first() {
            if *expires_at > now {
                break;
            }
            let Some((_, key)) = self.expiry.pop_first() else {
                break;
            };
            if let Some(old) = self.entries.remove(&key) {
                self.release_scopes(old);
            }
        }
        if self.entries.len() > limit {
            let invalidated_keys: Vec<(Instant, Arc<str>)> = self
                .entries
                .iter()
                .filter(|(_, entry)| self.is_entry_invalid(entry, now))
                .map(|(key, entry)| (entry.expires_at, Arc::clone(key)))
                .collect();
            for (expires_at, key) in invalidated_keys {
                self.expiry.remove(&(expires_at, key.clone()));
                if let Some(old) = self.entries.remove(&key) {
                    self.release_scopes(old);
                }
            }
        }
        while self.entries.len() > limit {
            let Some((_, key)) = self.expiry.pop_first() else {
                break;
            };
            if let Some(old) = self.entries.remove(&key) {
                self.release_scopes(old);
            }
        }
    }

    fn release_scopes(&mut self, entry: LocalItemDetailCacheEntry) {
        if let Some(id) = entry.user {
            release_scope(&mut self.users, id);
        }
        if let Some(id) = entry.item {
            release_scope(&mut self.items, id);
        }
    }
}

fn release_scope<K: Eq + std::hash::Hash>(scopes: &mut HashMap<K, CacheScope>, id: K) {
    if let Some(scope) = scopes.get_mut(&id) {
        scope.entries -= 1;
        if scope.entries == 0 {
            scopes.remove(&id);
        }
    }
}

fn item_detail_scopes(key: &str) -> (Option<Uuid>, Option<i64>) {
    let mut parts = key.split(':');
    match (parts.next(), parts.next()) {
        (Some("item-detail"), Some("local")) if parts.next() == Some("user") => (
            parts.next().and_then(|id| id.parse().ok()),
            parts.next().and_then(|id| id.parse().ok()),
        ),
        (Some("item-detail"), Some("user")) => {
            let third = parts.next();
            if let Some(user_id) = third.and_then(|id| id.parse::<Uuid>().ok()) {
                (
                    Some(user_id),
                    parts.next().and_then(|id| id.parse::<i64>().ok()),
                )
            } else {
                (None, third.and_then(|id| id.parse::<i64>().ok()))
            }
        }
        (Some("item-detail"), Some("shared")) => {
            (None, parts.next().and_then(|id| id.parse().ok()))
        }
        (Some("show-episodes"), Some(user_id)) => (
            user_id.parse().ok(),
            parts.next().and_then(|id| id.parse().ok()),
        ),
        _ => (None, None),
    }
}

enum LocalItemDetailCacheValue {
    Json(serde_json::Value),
    Encoded(Bytes),
}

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

/// 活跃会话信息（内存缓存）
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SessionCache {
    pub session_id: String,
    pub user_id: Uuid,
    #[serde(default)]
    pub user_name: Option<String>,
    pub device_id: String,
    pub is_admin: bool,
    pub is_api_key: bool,
    pub client_name: Option<String>,
    pub device_name: Option<String>,
}

pub type CachedSession = SessionCache;

/// Latest position reported by a playback client. Progress reports are
/// lossy-by-design: only the newest position for a session needs persistence.
#[derive(Debug, Clone)]
pub struct PlaybackProgressUpdate {
    pub session_id: String,
    pub user_id: Uuid,
    pub item_id: i64,
    pub position_ticks: i64,
    pub run_time_ticks: Option<i64>,
    pub played_to_completion: Option<bool>,
    pub reported_at: chrono::DateTime<chrono::Utc>,
}

/// 文件系统事件（用于触发扫描）
#[derive(Debug, Clone)]
pub struct FsEvent {
    pub library_id: Option<i64>,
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

    pub fn with_log_broadcast(mut self, log_broadcast_tx: Arc<broadcast::Sender<String>>) -> Self {
        self.log_broadcast_tx = log_broadcast_tx;
        self
    }

    pub fn with_posterizarr_dispatch(
        mut self,
        tx: mpsc::Sender<crate::posterizarr::PosterizarrDispatchEvent>,
    ) -> Self {
        self.posterizarr_dispatch_tx = Some(tx);
        self
    }

    pub fn emit_posterizarr_dispatch(&self, event: crate::posterizarr::PosterizarrDispatchEvent) {
        if let Some(tx) = &self.posterizarr_dispatch_tx
            && let Err(error) = tx.try_send(event)
        {
            tracing::warn!(
                item_id = error.into_inner().item_id,
                "Posterizarr queue unavailable"
            );
        }
    }

    pub fn broadcast_image_change(&self, item_id: i64) {
        self.broadcast_ws(WsMessage {
            message_type: "LibraryChanged".into(),
            data: serde_json::json!({
                "ItemsAdded": [], "ItemsRemoved": [], "ItemsUpdated": [item_id.to_string()],
                "FoldersAddedTo": [], "FoldersRemovedFrom": [], "IsEmpty": false,
            }),
            message_id: uuid::Uuid::new_v4().to_string(),
        });
    }

    pub fn with_webhook_sender(
        mut self,
        webhook_tx: mpsc::Sender<crate::webhook::WebhookEvent>,
    ) -> Self {
        self.webhook_tx = Some(webhook_tx);
        self
    }

    pub fn with_scrobble_sender(
        mut self,
        scrobble_tx: mpsc::Sender<crate::scrobble::ScrobbleEvent>,
    ) -> Self {
        self.scrobble_tx = Some(scrobble_tx);
        self
    }

    pub fn with_playback_reporting_queue(
        mut self,
        queue: crate::playback_reporting::PlaybackReportingQueue,
    ) -> Self {
        self.playback_reporting_queue = Some(queue);
        self
    }

    pub fn emit_playback_reporting(
        &self,
        event: crate::playback_reporting::PlaybackReportingEvent,
    ) {
        if let Some(queue) = self.playback_reporting_queue.as_ref() {
            let _ = queue.enqueue(event);
        }
    }

    pub fn sync_scrobble_active_users(&self, user_ids: impl IntoIterator<Item = Uuid>) {
        let next: std::collections::HashSet<Uuid> = user_ids.into_iter().collect();
        self.scrobble_active_users.retain(|uid| next.contains(uid));
        for uid in next {
            self.scrobble_active_users.insert(uid);
        }
    }

    pub fn has_active_scrobble_user(&self, user_id: Uuid) -> bool {
        self.scrobble_tx.is_some() && self.scrobble_active_users.contains(&user_id)
    }

    pub fn has_any_active_scrobble_users(&self) -> bool {
        self.scrobble_tx.is_some() && !self.scrobble_active_users.is_empty()
    }

    pub fn emit_scrobble(&self, event: crate::scrobble::ScrobbleEvent) {
        let Some(tx) = self.scrobble_tx.as_ref() else {
            return;
        };
        match event.user_id() {
            Some(uid) if !self.scrobble_active_users.contains(&uid) => return,
            None if self.scrobble_active_users.is_empty() => return,
            _ => {}
        }
        let kind = event.kind_label();
        if let Err(error) = tx.try_send(event) {
            match error {
                mpsc::error::TrySendError::Full(_) => {
                    tracing::warn!(event = kind, "Scrobble event queue full; dropping event");
                }
                mpsc::error::TrySendError::Closed(_) => {
                    tracing::debug!(
                        event = kind,
                        "Scrobble event channel closed; skipping event"
                    );
                }
            }
        }
    }

    pub fn emit_scrobble_library_items(&self, library_id: i64, item_ids: Vec<i64>) {
        if item_ids.is_empty()
            || self.scrobble_tx.is_none()
            || self.scrobble_active_users.is_empty()
        {
            return;
        }
        self.emit_scrobble(crate::scrobble::ScrobbleEvent::LibraryItemsIdentified {
            library_id,
            item_ids,
        });
    }

    pub fn has_deleted_webhook_subscribers(&self) -> bool {
        self.webhook_tx.is_some()
            && self
                .webhook_has_deleted_subscribers
                .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set_deleted_webhook_subscribers(&self, enabled: bool) {
        self.webhook_has_deleted_subscribers
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn emit_webhook(&self, event: crate::webhook::WebhookEvent) {
        let Some(tx) = self.webhook_tx.as_ref() else {
            return;
        };
        let event_id = event.event_id();
        if let Err(error) = tx.try_send(event) {
            match error {
                mpsc::error::TrySendError::Full(_) => {
                    tracing::warn!(event = event_id, "Webhook event queue full; dropping event");
                }
                mpsc::error::TrySendError::Closed(_) => {
                    tracing::debug!(
                        event = event_id,
                        "Webhook event channel closed; skipping event"
                    );
                }
            }
        }
    }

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

    pub async fn cache_session_if_current(
        &self,
        token: &str,
        session: SessionCache,
        expected_epoch: u64,
    ) {
        if self.auth_cache_epoch() != expected_epoch {
            return;
        }
        let user_id = session.user_id;
        let session_device_id = session.device_id.clone();
        self.cache_session(token.to_owned(), session).await;
        if self.auth_cache_epoch() != expected_epoch {
            self.sessions.remove(token);
            self.session_local_expiry.remove(token);
            if let Some(redis) = &self.redis {
                let key = session_cache_key(token);
                let _ = redis.delete_critical(&key).await;
                let _ = redis
                    .remove_from_set_critical(&user_session_index_key(user_id), &key)
                    .await;
                let _ = redis
                    .remove_from_set_critical(&device_session_index_key(&session_device_id), &key)
                    .await;
            }
        }
    }

    fn local_session_ttl(&self) -> Duration {
        if self.redis.is_some() {
            LOCAL_SHARED_SESSION_TTL
        } else {
            LOCAL_STANDALONE_SESSION_TTL
        }
    }

    fn cache_session_locally(&self, token: String, session: SessionCache) {
        if !self.sessions.contains_key(&token) && self.sessions.len() >= LOCAL_SESSION_CACHE_LIMIT {
            prune_local_session_cache(&self.sessions, &self.session_local_expiry);
        }
        let expires_at = std::time::Instant::now() + self.local_session_ttl();
        self.sessions.insert(token.clone(), session);
        self.session_local_expiry.insert(token, expires_at);
    }

    pub async fn cached_session(&self, token: &str) -> Option<SessionCache> {
        let now = std::time::Instant::now();
        if let Some(redis) = &self.redis {
            if self
                .session_local_expiry
                .get(token)
                .is_some_and(|expiry| *expiry > now)
                && let Some(session) = self.sessions.get(token)
            {
                return Some(session.clone());
            }
            let epoch = self.auth_cache_epoch();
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
                    if self.auth_cache_epoch() == epoch {
                        self.cache_session_locally(token.to_string(), session.clone());
                        if self.auth_cache_epoch() != epoch {
                            self.sessions.remove(token);
                            self.session_local_expiry.remove(token);
                        }
                    }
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
                Err(_) => {
                    self.session_local_expiry.remove(token);
                    return None;
                }
            }
        }
        if self
            .session_local_expiry
            .get(token)
            .is_some_and(|expiry| *expiry > now)
        {
            return self.sessions.get(token).map(|session| session.clone());
        }
        self.sessions.remove(token);
        self.session_local_expiry.remove(token);
        None
    }

    /// Cache a validated `(api_key, device_id)` session without overwriting
    /// other devices sharing the same API key.
    pub async fn cache_api_key_session(
        &self,
        token: String,
        device_id: String,
        session: CachedSession,
    ) {
        self.cache_api_key_session_locally(token.clone(), device_id.clone(), session.clone());
        if let Some(redis) = &self.redis {
            let key = api_key_session_cache_key(&token, &device_id);
            let token_index = api_key_token_index_key(&token);
            let user_index = user_session_index_key(session.user_id);
            let session_device_index = device_session_index_key(&session.device_id);
            let extra_device_index =
                (device_id != session.device_id).then(|| device_session_index_key(&device_id));
            let ttl = Duration::from_secs(600);
            let mut indexes = [
                (token_index.as_str(), ttl),
                (user_index.as_str(), ttl),
                (session_device_index.as_str(), ttl),
                ("", ttl),
            ];
            let mut count = 3;
            if let Some(ref lookup_device_index) = extra_device_index {
                indexes[count].0 = lookup_device_index.as_str();
                count += 1;
            }
            redis
                .set_json_indexed(&key, &session, ttl, &indexes[..count])
                .await;
        }
    }

    pub async fn cache_api_key_session_if_current(
        &self,
        token: &str,
        device_id: &str,
        session: SessionCache,
        expected_epoch: u64,
    ) {
        if self.auth_cache_epoch() != expected_epoch {
            return;
        }
        let user_id = session.user_id;
        let session_device_id = session.device_id.clone();
        self.cache_api_key_session(token.to_owned(), device_id.to_owned(), session)
            .await;
        if self.auth_cache_epoch() != expected_epoch {
            let local_key = (token.to_owned(), device_id.to_owned());
            self.api_key_sessions.remove(&local_key);
            self.api_key_session_local_expiry.remove(&local_key);
            if let Some(redis) = &self.redis {
                let key = api_key_session_cache_key(token, device_id);
                let _ = redis.delete_critical(&key).await;
                let _ = redis
                    .remove_from_set_critical(&api_key_token_index_key(token), &key)
                    .await;
                let _ = redis
                    .remove_from_set_critical(&user_session_index_key(user_id), &key)
                    .await;
                let _ = redis
                    .remove_from_set_critical(&device_session_index_key(&session_device_id), &key)
                    .await;
                if device_id != session_device_id {
                    let _ = redis
                        .remove_from_set_critical(&device_session_index_key(device_id), &key)
                        .await;
                }
            }
        }
    }

    fn cache_api_key_session_locally(
        &self,
        token: String,
        device_id: String,
        session: SessionCache,
    ) {
        let key = (token, device_id);
        if !self.api_key_sessions.contains_key(&key)
            && self.api_key_sessions.len() >= LOCAL_SESSION_CACHE_LIMIT
        {
            prune_local_session_cache(&self.api_key_sessions, &self.api_key_session_local_expiry);
        }
        let expires_at = std::time::Instant::now() + self.local_session_ttl();
        self.api_key_sessions.insert(key.clone(), session);
        self.api_key_session_local_expiry.insert(key, expires_at);
    }

    pub async fn cached_api_key_session(
        &self,
        token: &str,
        device_id: &str,
    ) -> Option<CachedSession> {
        let now = std::time::Instant::now();
        let local_key = (token.to_owned(), device_id.to_owned());
        if let Some(redis) = &self.redis {
            if self
                .api_key_session_local_expiry
                .get(&local_key)
                .is_some_and(|expiry| *expiry > now)
                && let Some(session) = self.api_key_sessions.get(&local_key)
            {
                return Some(session.clone());
            }
            let epoch = self.auth_cache_epoch();
            match redis
                .get_json::<SessionCache>(&api_key_session_cache_key(token, device_id))
                .await
            {
                Ok(Some(session)) => {
                    if self.auth_cache_epoch() == epoch {
                        self.cache_api_key_session_locally(
                            local_key.0.clone(),
                            local_key.1.clone(),
                            session.clone(),
                        );
                        if self.auth_cache_epoch() != epoch {
                            self.api_key_sessions.remove(&local_key);
                            self.api_key_session_local_expiry.remove(&local_key);
                        }
                    }
                    return Some(session);
                }
                Ok(None) => {
                    self.api_key_sessions.remove(&local_key);
                    self.api_key_session_local_expiry.remove(&local_key);
                    return None;
                }
                Err(_) => {
                    self.api_key_session_local_expiry.remove(&local_key);
                    return None;
                }
            }
        }
        if self
            .api_key_session_local_expiry
            .get(&local_key)
            .is_some_and(|expiry| *expiry > now)
        {
            return self
                .api_key_sessions
                .get(&local_key)
                .map(|session| session.clone());
        }
        self.api_key_sessions.remove(&local_key);
        self.api_key_session_local_expiry.remove(&local_key);
        None
    }

    /// Registers an active WebSocket for `session_id` and returns its unique
    /// connection ID plus the session-scoped broadcast receiver. Any previous
    /// WebSocket on the same `session_id` has its sender dropped immediately.
    pub fn register_ws_connection(
        &self,
        session_id: String,
        user_id: Uuid,
        device_id: String,
        token: &str,
    ) -> (u64, broadcast::Receiver<String>) {
        let connection_id = self.ws_connection_seq.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = broadcast::channel(64);
        let token_hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        self.ws_connections.insert(
            session_id,
            WsSessionConnection {
                connection_id,
                user_id,
                device_id,
                token_hash,
                tx,
            },
        );
        (connection_id, rx)
    }

    /// Unregisters a WebSocket only if `connection_id` is still the active
    /// connection for `session_id`.
    pub fn unregister_ws_connection(&self, session_id: &str, connection_id: u64) {
        self.ws_connections
            .remove_if(session_id, |_, conn| conn.connection_id == connection_id);
    }

    pub async fn remove_cached_session(&self, token: &str) {
        self.advance_auth_cache_epoch();
        let session = self.sessions.remove(token).map(|(_, session)| session);
        self.session_local_expiry.remove(token);
        if let Some(ref session) = session {
            self.ws_connections.remove(&session.session_id);
        }
        let api_key_entries: Vec<((String, String), String)> = self
            .api_key_sessions
            .iter()
            .filter(|entry| entry.key().0 == token)
            .map(|entry| (entry.key().clone(), entry.value().session_id.clone()))
            .collect();
        for (key, session_id) in api_key_entries {
            self.api_key_sessions.remove(&key);
            self.api_key_session_local_expiry.remove(&key);
            self.ws_connections.remove(&session_id);
        }
        let token_hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        self.ws_connections
            .retain(|_, conn| conn.token_hash != token_hash);
        if let Some(redis) = &self.redis {
            let key = session_cache_key(token);
            let _ = redis.delete_critical(&key).await;
            if let Some(session) = session {
                let _ = redis
                    .remove_from_set_critical(&user_session_index_key(session.user_id), &key)
                    .await;
                let _ = redis
                    .remove_from_set_critical(&device_session_index_key(&session.device_id), &key)
                    .await;
            }
            let _ = redis
                .delete_indexed_members_critical(&api_key_token_index_key(token), &[])
                .await;
        }
    }

    fn evict_local_sessions_where(&self, predicate: impl Fn(&SessionCache) -> bool) {
        let tokens: Vec<(String, String)> = self
            .sessions
            .iter()
            .filter(|entry| predicate(entry.value()))
            .map(|entry| (entry.key().clone(), entry.value().session_id.clone()))
            .collect();
        for (token, session_id) in tokens {
            self.sessions.remove(&token);
            self.session_local_expiry.remove(&token);
            self.ws_connections.remove(&session_id);
        }
        let api_keys: Vec<((String, String), String)> = self
            .api_key_sessions
            .iter()
            .filter(|entry| predicate(entry.value()))
            .map(|entry| (entry.key().clone(), entry.value().session_id.clone()))
            .collect();
        for (key, session_id) in api_keys {
            self.api_key_sessions.remove(&key);
            self.api_key_session_local_expiry.remove(&key);
            self.ws_connections.remove(&session_id);
        }
    }

    /// Evict cached sessions matching any of the given session IDs (used when
    /// inactive sessions are timed out in PostgreSQL) and drop their WebSocket
    /// channels so timed-out sessions cannot stay cached in memory.
    pub async fn evict_cached_sessions_by_ids(&self, session_ids: &[String]) {
        self.advance_auth_cache_epoch();
        if session_ids.is_empty() {
            return;
        }
        let id_set: std::collections::HashSet<&str> =
            session_ids.iter().map(String::as_str).collect();
        for sid in session_ids {
            self.ws_connections.remove(sid);
        }
        let tokens: Vec<(String, SessionCache)> = self
            .sessions
            .iter()
            .filter(|entry| id_set.contains(entry.value().session_id.as_str()))
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect();
        for (token, _) in &tokens {
            self.sessions.remove(token);
            self.session_local_expiry.remove(token);
        }
        let api_keys: Vec<((String, String), SessionCache)> = self
            .api_key_sessions
            .iter()
            .filter(|entry| id_set.contains(entry.value().session_id.as_str()))
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect();
        for (key, _) in &api_keys {
            self.api_key_sessions.remove(key);
            self.api_key_session_local_expiry.remove(key);
        }
        if let Some(redis) = &self.redis {
            for (token, session) in tokens {
                let key = session_cache_key(&token);
                let _ = redis.delete_critical(&key).await;
                let _ = redis
                    .remove_from_set_critical(&user_session_index_key(session.user_id), &key)
                    .await;
                let _ = redis
                    .remove_from_set_critical(&device_session_index_key(&session.device_id), &key)
                    .await;
            }
            for ((token, device_id), session) in api_keys {
                let key = api_key_session_cache_key(&token, &device_id);
                let _ = redis.delete_critical(&key).await;
                let _ = redis
                    .remove_from_set_critical(&api_key_token_index_key(&token), &key)
                    .await;
                let _ = redis
                    .remove_from_set_critical(&user_session_index_key(session.user_id), &key)
                    .await;
                let _ = redis
                    .remove_from_set_critical(&device_session_index_key(&session.device_id), &key)
                    .await;
                if device_id != session.device_id {
                    let _ = redis
                        .remove_from_set_critical(&device_session_index_key(&device_id), &key)
                        .await;
                }
            }
        }
    }

    /// Clear all process-local and shared access/read caches (used after full
    /// backup restoration so stale permissions or catalog entries cannot linger).
    pub async fn invalidate_all_caches(&self) -> Result<(), RedisCacheError> {
        self.advance_auth_cache_epoch();
        self.global_cache_epoch.fetch_add(1, Ordering::AcqRel);
        self.sessions.clear();
        self.session_local_expiry.clear();
        self.api_key_sessions.clear();
        self.api_key_session_local_expiry.clear();
        self.ws_connections.clear();
        self.device_disabled.clear();
        self.user_policies.clear();
        self.user_policy_local_expiry.clear();
        self.media_resource_kinds.clear();
        self.runtime_config.write().await.client_network = None;
        self.clear_local_visible_library_ids();
        self.clear_local_media_read_cache();
        // The full prefix sweep also removes the Redis invalidation indexes.
        if let Some(redis) = &self.redis {
            redis.delete_all_prefixed_critical().await?;
        }
        Ok(())
    }

    /// Update cached username for a user's active sessions without disconnecting
    /// live WebSockets; when Redis is configured, evict shared session entries
    /// so sibling instances reload the new username cleanly.
    pub async fn refresh_cached_user_name(&self, user_id: Uuid, user_name: &str) {
        let mut matched_tokens = Vec::new();
        for mut entry in self.sessions.iter_mut() {
            if entry.value().user_id == user_id {
                entry.value_mut().user_name = Some(user_name.to_owned());
                matched_tokens.push(entry.key().clone());
            }
        }
        let mut matched_api_keys = Vec::new();
        for mut entry in self.api_key_sessions.iter_mut() {
            if entry.value().user_id == user_id {
                entry.value_mut().user_name = Some(user_name.to_owned());
                matched_api_keys.push(entry.key().clone());
            }
        }
        if let Some(redis) = &self.redis {
            for token in matched_tokens {
                self.session_local_expiry.remove(&token);
            }
            for key in matched_api_keys {
                self.api_key_session_local_expiry.remove(&key);
            }
            let index_key = user_session_index_key(user_id);
            let _ = redis.delete_indexed_members_critical(&index_key, &[]).await;
        }
    }

    pub async fn remove_cached_device_sessions(&self, device_id: &str) {
        self.advance_auth_cache_epoch();
        self.ws_connections
            .retain(|_, conn| conn.device_id != device_id);
        self.evict_local_sessions_where(|session| session.device_id == device_id);
        if let Some(redis) = &self.redis {
            let index_key = device_session_index_key(device_id);
            let _ = redis.delete_indexed_members_critical(&index_key, &[]).await;
        }
    }

    pub async fn remove_cached_user_sessions(&self, user_id: Uuid) {
        self.advance_auth_cache_epoch();
        self.ws_connections
            .retain(|_, conn| conn.user_id != user_id);
        self.evict_local_sessions_where(|session| session.user_id == user_id);
        if let Some(redis) = &self.redis {
            let index_key = user_session_index_key(user_id);
            let _ = redis.delete_indexed_members_critical(&index_key, &[]).await;
        }
    }

    pub fn auth_cache_epoch(&self) -> u64 {
        self.auth_cache_epoch.load(Ordering::Acquire)
    }

    fn advance_auth_cache_epoch(&self) -> u64 {
        self.auth_cache_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn clear_local_visible_library_ids(&self) {
        self.visible_library_ids_epoch
            .fetch_add(1, Ordering::AcqRel);
        self.visible_library_ids.clear();
    }

    pub fn visible_library_ids_epoch(&self) -> u64 {
        self.visible_library_ids_epoch.load(Ordering::Acquire)
    }

    pub fn global_cache_epoch(&self) -> u64 {
        self.global_cache_epoch.load(Ordering::Acquire)
    }

    pub async fn cached_visible_library_ids(&self, user_id: Uuid) -> Option<Vec<i64>> {
        if let Some(redis) = &self.redis {
            return redis
                .get_json::<Vec<i64>>(&format!("visible-libraries:{user_id}"))
                .await
                .ok()
                .flatten();
        }
        self.visible_library_ids
            .get(&user_id)
            .map(|library_ids| library_ids.clone())
    }

    pub async fn cache_visible_library_ids(&self, user_id: Uuid, library_ids: Vec<i64>) {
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
            return;
        }
        self.visible_library_ids.insert(user_id, library_ids);
    }

    pub async fn cache_visible_library_ids_if_current(
        &self,
        user_id: Uuid,
        library_ids: Vec<i64>,
        expected_epoch: u64,
    ) {
        if self.visible_library_ids_epoch() != expected_epoch {
            return;
        }
        self.cache_visible_library_ids(user_id, library_ids).await;
        // Invalidation can race either the local insert or the Redis write.
        if self.visible_library_ids_epoch() != expected_epoch {
            self.visible_library_ids.remove(&user_id);
            if let Some(redis) = &self.redis {
                let _ = redis
                    .delete_critical(&format!("visible-libraries:{user_id}"))
                    .await;
            }
        }
    }

    /// Gets a current UserPolicy snapshot. When Redis is configured it is the
    /// sole cross-instance authority; otherwise the process-local DashMap is used.
    pub async fn cached_user_policy(&self, user_id: Uuid) -> Option<serde_json::Value> {
        if let Some(redis) = &self.redis {
            let key = format!("user-policy:{user_id}");
            return redis
                .get_json::<serde_json::Value>(&key)
                .await
                .ok()
                .flatten();
        }
        let now = std::time::Instant::now();
        if self
            .user_policy_local_expiry
            .get(&user_id)
            .is_some_and(|expiry| *expiry > now)
        {
            return self
                .user_policies
                .get(&user_id)
                .map(|policy| policy.clone());
        }
        self.user_policies.remove(&user_id);
        self.user_policy_local_expiry.remove(&user_id);
        None
    }

    fn insert_user_policy_locally(&self, user_id: Uuid, policy: serde_json::Value) {
        let now = std::time::Instant::now();
        if !self.user_policies.contains_key(&user_id)
            && self.user_policies.len() >= LOCAL_USER_POLICY_CACHE_LIMIT
        {
            prune_local_user_policy_cache(&self.user_policies, &self.user_policy_local_expiry, now);
        }
        self.user_policies.insert(user_id, policy);
        self.user_policy_local_expiry
            .insert(user_id, now + LOCAL_USER_POLICY_TTL);
    }

    pub async fn cache_user_policy(&self, user_id: Uuid, policy: serde_json::Value) {
        let epoch = self.auth_cache_epoch();
        self.cache_user_policy_if_current(user_id, policy, epoch)
            .await;
    }

    pub async fn cache_user_policy_if_current(
        &self,
        user_id: Uuid,
        policy: serde_json::Value,
        expected_epoch: u64,
    ) {
        if self.auth_cache_epoch() != expected_epoch {
            return;
        }
        if let Some(redis) = &self.redis {
            let key = format!("user-policy:{user_id}");
            redis.set_json(&key, &policy, LOCAL_USER_POLICY_TTL).await;
            if self.auth_cache_epoch() != expected_epoch {
                let _ = redis.delete_critical(&key).await;
            }
            return;
        }
        self.insert_user_policy_locally(user_id, policy);
        if self.auth_cache_epoch() != expected_epoch {
            self.user_policies.remove(&user_id);
            self.user_policy_local_expiry.remove(&user_id);
        }
    }

    pub async fn invalidate_all_visible_library_ids(&self) {
        self.clear_local_visible_library_ids();
        if let Some(redis) = &self.redis {
            let _ = redis
                .delete_indexed_members_critical("visible-library-keys", &[])
                .await;
        }
        self.invalidate_media_read_cache().await;
    }

    pub fn cached_item_detail_locally(&self, cache_key: &str) -> Option<serde_json::Value> {
        let cache = self
            .item_detail_local_cache
            .read()
            .unwrap_or_else(|e| e.into_inner());
        match cache.get(cache_key)? {
            LocalItemDetailCacheValue::Json(value) => Some(value.clone()),
            _ => None,
        }
    }

    pub fn cache_item_detail_locally(
        &self,
        cache_key: String,
        value: serde_json::Value,
        ttl: Duration,
    ) {
        self.insert_local_item_detail_cache(
            cache_key,
            LocalItemDetailCacheValue::Json(value),
            ttl,
            None,
            None,
        );
    }

    pub fn cache_item_detail_locally_if_current(
        &self,
        cache_key: String,
        value: serde_json::Value,
        ttl: Duration,
        expected_epoch: u64,
    ) {
        self.insert_local_item_detail_cache(
            cache_key,
            LocalItemDetailCacheValue::Json(value),
            ttl,
            Some(expected_epoch),
            None,
        );
    }

    pub fn cached_item_detail_response_locally(&self, cache_key: &str) -> Option<Bytes> {
        let cache = self
            .item_detail_local_cache
            .read()
            .unwrap_or_else(|e| e.into_inner());
        match cache.get(cache_key)? {
            LocalItemDetailCacheValue::Encoded(value) => Some(value.clone()),
            _ => None,
        }
    }

    pub fn cache_item_detail_response_locally(
        &self,
        cache_key: String,
        value: Bytes,
        ttl: Duration,
    ) {
        self.insert_local_item_detail_cache(
            cache_key,
            LocalItemDetailCacheValue::Encoded(value),
            ttl,
            None,
            None,
        );
    }

    pub fn cache_item_detail_response_locally_if_current(
        &self,
        cache_key: String,
        value: Bytes,
        ttl: Duration,
        expected_epoch: u64,
    ) {
        self.insert_local_item_detail_cache(
            cache_key,
            LocalItemDetailCacheValue::Encoded(value),
            ttl,
            Some(expected_epoch),
            None,
        );
    }

    pub fn cache_item_detail_response_locally_for_user_if_current(
        &self,
        cache_key: String,
        value: Bytes,
        ttl: Duration,
        expected_epoch: (u64, u64),
    ) {
        self.insert_local_item_detail_cache(
            cache_key,
            LocalItemDetailCacheValue::Encoded(value),
            ttl,
            Some(expected_epoch.0),
            Some(expected_epoch.1),
        );
    }

    pub fn item_detail_cache_limit(&self) -> usize {
        self.item_detail_cache_limit.load(Ordering::Relaxed)
    }

    pub fn set_item_detail_cache_limit(&self, limit: usize) {
        let clamped = limit.clamp(MIN_ITEM_DETAIL_CACHE_LIMIT, MAX_ITEM_DETAIL_CACHE_LIMIT);
        let mut cache = self.local_item_cache_mut();
        self.item_detail_cache_limit
            .store(clamped, Ordering::Relaxed);
        cache.trim_to(clamped);
    }

    fn local_item_cache_mut(&self) -> std::sync::RwLockWriteGuard<'_, LocalItemDetailCache> {
        self.item_detail_local_cache
            .write()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn insert_local_item_detail_cache(
        &self,
        cache_key: String,
        value: LocalItemDetailCacheValue,
        ttl: Duration,
        expected_epoch: Option<u64>,
        expected_user_epoch: Option<u64>,
    ) {
        let mut cache = self.local_item_cache_mut();
        let current_epoch = self.media_read_cache_epoch();
        if let Some(expected) = expected_epoch
            && current_epoch != expected
        {
            return;
        }
        cache.insert(
            cache_key,
            value,
            ttl,
            current_epoch,
            expected_user_epoch,
            &self.user_media_cache_epochs,
            self.item_detail_cache_limit(),
        );
    }

    /// Shared by all clones. Readers can detect catalog/item invalidation during a cache fill.
    pub fn media_read_cache_epoch(&self) -> u64 {
        self.media_read_cache_epoch.load(Ordering::Acquire)
    }

    /// Combined `(global_epoch, user_epoch)` pair for user-scoped media read
    /// cache fills so per-user playstate heartbeats do not invalidate unrelated
    /// users or global catalog cache fills.
    pub fn user_media_read_cache_epoch(&self, user_id: Uuid) -> (u64, u64) {
        let global_epoch = self.media_read_cache_epoch();
        let user_epoch = self
            .user_media_cache_epochs
            .get(&user_id)
            .map(|entry| *entry)
            .unwrap_or(0);
        (global_epoch, user_epoch)
    }

    /// Epoch for catalog-wide metadata caches (such as image targets) that must
    /// survive per-user playstate updates while invalidating immediately on any
    /// catalog, artwork, or global cache clear.
    pub fn catalog_media_cache_epoch(&self) -> u64 {
        self.catalog_media_cache_epoch.load(Ordering::Acquire)
    }

    fn advance_media_read_cache_epoch(&self) -> u64 {
        self.media_read_cache_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn advance_catalog_media_cache_epoch(&self) -> u64 {
        self.catalog_media_cache_epoch
            .fetch_add(1, Ordering::AcqRel)
            + 1
    }

    fn clear_local_media_read_cache(&self) {
        let old = {
            let mut cache = self.local_item_cache_mut();
            self.advance_media_read_cache_epoch();
            self.advance_catalog_media_cache_epoch();
            self.user_media_cache_epochs.clear();
            std::mem::take(&mut *cache)
        };
        drop(old);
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

    async fn cache_indexed_media_read_json(
        &self,
        user_id: Option<Uuid>,
        item_id: Option<i64>,
        key: &str,
        value: &serde_json::Value,
        ttl: Duration,
    ) {
        let Some(redis) = &self.redis else { return };
        let scoped_key = user_id.map(|id| user_media_read_cache_key(id, key));
        let key = scoped_key.as_deref().unwrap_or(key);
        let user_index = user_id.map(user_media_read_index_key);
        let item_index = item_id.map(item_detail_index_key);

        // The global index always comes first, followed by user and item when present.
        let mut indexes = [(MEDIA_READ_INDEX_KEY, MEDIA_READ_INDEX_TTL); 3];
        let mut count = 1;
        for index in user_index.iter().chain(&item_index) {
            indexes[count].0 = index;
            count += 1;
        }
        redis
            .set_json_indexed(key, value, ttl, &indexes[..count])
            .await;
    }

    /// Store a response that is independent of an individual user's playback
    /// state and authorization.  It still participates in the global media
    /// invalidation set used after library and metadata changes.
    pub async fn cache_media_read_json(&self, key: &str, value: &serde_json::Value, ttl: Duration) {
        self.cache_indexed_media_read_json(None, None, key, value, ttl)
            .await;
    }

    pub async fn cache_media_read_json_if_current(
        &self,
        key: &str,
        value: &serde_json::Value,
        ttl: Duration,
        expected_epoch: u64,
    ) {
        if self.media_read_cache_epoch() != expected_epoch {
            return;
        }
        self.cache_media_read_json(key, value, ttl).await;
        if self.media_read_cache_epoch() != expected_epoch
            && let Some(redis) = &self.redis
        {
            let _ = redis.delete_critical(key).await;
            let _ = redis
                .remove_from_set_critical(MEDIA_READ_INDEX_KEY, key)
                .await;
        }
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
        self.cache_indexed_media_read_json(Some(user_id), None, key, value, ttl)
            .await;
    }

    pub async fn cache_user_media_read_json_if_current(
        &self,
        user_id: Uuid,
        key: &str,
        value: &serde_json::Value,
        ttl: Duration,
        expected_epoch: (u64, u64),
    ) {
        if self.user_media_read_cache_epoch(user_id) != expected_epoch {
            return;
        }
        self.cache_user_media_read_json(user_id, key, value, ttl)
            .await;
        if self.user_media_read_cache_epoch(user_id) != expected_epoch
            && let Some(redis) = &self.redis
        {
            let scoped_key = user_media_read_cache_key(user_id, key);
            let _ = redis.delete_critical(&scoped_key).await;
            let _ = redis
                .remove_from_set_critical(&user_media_read_index_key(user_id), &scoped_key)
                .await;
            let _ = redis
                .remove_from_set_critical(MEDIA_READ_INDEX_KEY, &scoped_key)
                .await;
        }
    }

    /// Store a shared item-detail JSON entry indexed under both the global
    /// media read set and this specific item's invalidation set so single-item
    /// media probes can invalidate just this title without flushing the global
    /// browse cache for all users.
    pub async fn cache_item_detail_json(
        &self,
        item_id: i64,
        key: &str,
        value: &serde_json::Value,
        ttl: Duration,
    ) {
        self.cache_indexed_media_read_json(None, Some(item_id), key, value, ttl)
            .await;
    }

    /// Store a user-scoped item-detail JSON entry indexed under the global,
    /// per-user, and per-item invalidation sets.
    pub async fn cache_user_item_detail_json(
        &self,
        user_id: Uuid,
        item_id: i64,
        key: &str,
        value: &serde_json::Value,
        ttl: Duration,
    ) {
        self.cache_indexed_media_read_json(Some(user_id), Some(item_id), key, value, ttl)
            .await;
    }

    pub async fn cache_user_item_detail_json_if_current(
        &self,
        user_id: Uuid,
        item_id: i64,
        key: &str,
        value: &serde_json::Value,
        ttl: Duration,
        expected_epoch: (u64, u64),
    ) {
        if self.user_media_read_cache_epoch(user_id) != expected_epoch {
            return;
        }
        self.cache_user_item_detail_json(user_id, item_id, key, value, ttl)
            .await;
        if self.user_media_read_cache_epoch(user_id) != expected_epoch
            && let Some(redis) = &self.redis
        {
            let scoped_key = user_media_read_cache_key(user_id, key);
            let _ = redis.delete_critical(&scoped_key).await;
            let _ = redis
                .remove_from_set_critical(&user_media_read_index_key(user_id), &scoped_key)
                .await;
            let _ = redis
                .remove_from_set_critical(&item_detail_index_key(item_id), &scoped_key)
                .await;
            let _ = redis
                .remove_from_set_critical(MEDIA_READ_INDEX_KEY, &scoped_key)
                .await;
        }
    }

    /// Invalidate cached detail payloads for a specific set of item IDs
    /// without clearing unrelated items or global browse/home read caches.
    pub async fn invalidate_item_detail_caches(&self, item_ids: &[i64]) {
        if item_ids.is_empty() {
            return;
        }
        {
            let mut cache = self.local_item_cache_mut();
            let epoch = self.advance_media_read_cache_epoch();
            for id in item_ids {
                if let Some(scope) = cache.items.get_mut(id) {
                    scope.invalidated_at = epoch;
                }
            }
        }
        let Some(redis) = &self.redis else { return };
        let indexes: Vec<_> = item_ids
            .iter()
            .copied()
            .map(item_detail_index_key)
            .collect();
        redis
            .delete_indexed_members_batch(&indexes, &[MEDIA_READ_INDEX_KEY])
            .await;
    }

    pub async fn invalidate_media_read_cache(&self) {
        self.clear_local_media_read_cache();
        let Some(redis) = &self.redis else { return };
        redis
            .delete_indexed_members(MEDIA_READ_INDEX_KEY, &[])
            .await;
    }

    pub async fn invalidate_user_media_read_cache(&self, user_id: Uuid) {
        self.invalidate_users_media_read_cache(&[user_id]).await;
    }

    pub async fn invalidate_users_media_read_cache(&self, user_ids: &[Uuid]) {
        if user_ids.is_empty() {
            return;
        }
        {
            let mut cache = self.local_item_cache_mut();
            for &user_id in user_ids {
                let next_epoch = {
                    let mut entry = self.user_media_cache_epochs.entry(user_id).or_insert(0);
                    *entry += 1;
                    *entry
                };
                cache.invalidate_user(user_id, next_epoch);
            }
        }
        let Some(redis) = &self.redis else { return };
        let indexes: Vec<_> = user_ids
            .iter()
            .copied()
            .map(user_media_read_index_key)
            .collect();
        redis
            .delete_indexed_members_batch(&indexes, &[MEDIA_READ_INDEX_KEY])
            .await;
    }

    pub async fn invalidate_user_authorization_cache(&self, user_id: Uuid) {
        self.advance_auth_cache_epoch();
        self.visible_library_ids_epoch
            .fetch_add(1, Ordering::AcqRel);
        self.visible_library_ids.remove(&user_id);
        self.user_policies.remove(&user_id);
        self.user_policy_local_expiry.remove(&user_id);
        self.remove_cached_user_sessions(user_id).await;
        if let Some(redis) = &self.redis {
            let _ = redis
                .delete_critical(&format!("visible-libraries:{user_id}"))
                .await;
            let _ = redis
                .delete_critical(&format!("user-policy:{user_id}"))
                .await;
        }
        self.invalidate_user_media_read_cache(user_id).await;
    }

    pub fn cache_media_resource_kind(&self, id: i64, kind: MediaResourceKind) {
        if !self.media_resource_kinds.contains_key(&id)
            && self.media_resource_kinds.len() >= LOCAL_MEDIA_RESOURCE_KIND_CACHE_LIMIT
        {
            self.media_resource_kinds.clear();
        }
        self.media_resource_kinds.insert(id, kind);
    }

    pub fn invalidate_media_resource_kind(&self, id: i64) {
        self.advance_media_read_cache_epoch();
        self.advance_catalog_media_cache_epoch();
        self.media_resource_kinds.remove(&id);
    }

    pub async fn cached_device_disabled(&self, device_id: &str) -> Option<bool> {
        if let Some(redis) = &self.redis {
            return redis
                .get_json::<bool>(&format!("device-disabled:{device_id}"))
                .await
                .ok()
                .flatten();
        }
        self.device_disabled.get(device_id).map(|value| *value)
    }

    pub async fn cache_device_disabled(&self, device_id: String, disabled: bool) {
        let epoch = self.auth_cache_epoch();
        self.cache_device_disabled_if_current(device_id, disabled, epoch)
            .await;
    }

    pub async fn cache_device_disabled_if_current(
        &self,
        device_id: String,
        disabled: bool,
        expected_epoch: u64,
    ) {
        if self.auth_cache_epoch() != expected_epoch {
            return;
        }
        if let Some(redis) = &self.redis {
            let key = format!("device-disabled:{device_id}");
            redis
                .set_json(&key, &disabled, Duration::from_secs(300))
                .await;
            if self.auth_cache_epoch() != expected_epoch {
                let _ = redis.delete_critical(&key).await;
            }
            return;
        }
        self.insert_device_disabled_locally(device_id.clone(), disabled);
        if self.auth_cache_epoch() != expected_epoch {
            self.device_disabled.remove(&device_id);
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
        self.advance_auth_cache_epoch();
        self.device_disabled.remove(device_id);
        if let Some(redis) = &self.redis {
            let _ = redis
                .delete_critical(&format!("device-disabled:{device_id}"))
                .await;
        }
    }

    /// 向所有 WebSocket 客户端广播消息
    pub fn broadcast_ws(&self, msg: WsMessage) {
        if let Ok(json) = serde_json::to_string(&msg) {
            let _ = self.ws_broadcast_tx.send(json);
        }
    }

    /// Broadcast operational events only to administrator WebSockets.
    pub fn broadcast_admin_ws(&self, msg: WsMessage) {
        if let Ok(json) = serde_json::to_string(&msg) {
            let _ = self.ws_admin_broadcast_tx.send(json);
        }
    }
}

fn prune_local_session_cache<K>(
    sessions: &DashMap<K, SessionCache>,
    expiry: &DashMap<K, std::time::Instant>,
) where
    K: Eq + std::hash::Hash + Clone,
{
    let now = std::time::Instant::now();
    let expired = expiry
        .iter()
        .filter(|entry| *entry.value() <= now)
        .map(|entry| entry.key().clone())
        .collect::<Vec<_>>();
    for expired_key in expired {
        sessions.remove(&expired_key);
        expiry.remove(&expired_key);
    }
    // Redis or PostgreSQL remains authoritative. This hard ceiling is
    // preferable to retaining every historical device token forever on a
    // long-running, public installation.
    if sessions.len() >= LOCAL_SESSION_CACHE_LIMIT {
        sessions.clear();
        expiry.clear();
    }
}

fn prune_local_user_policy_cache(
    policies: &DashMap<Uuid, serde_json::Value>,
    expiry: &DashMap<Uuid, std::time::Instant>,
    now: std::time::Instant,
) {
    let expired: Vec<Uuid> = expiry
        .iter()
        .filter(|entry| *entry.value() <= now)
        .map(|entry| *entry.key())
        .collect();
    for user_id in expired {
        policies.remove(&user_id);
        expiry.remove(&user_id);
    }
    if policies.len() >= LOCAL_USER_POLICY_CACHE_LIMIT {
        let excess = policies.len() - LOCAL_USER_POLICY_CACHE_LIMIT + 1;
        let mut by_expiry: Vec<(Uuid, std::time::Instant)> = expiry
            .iter()
            .map(|entry| (*entry.key(), *entry.value()))
            .collect();
        by_expiry.sort_unstable_by_key(|(_, expires_at)| *expires_at);
        for (user_id, _) in by_expiry.into_iter().take(excess) {
            policies.remove(&user_id);
            expiry.remove(&user_id);
        }
        if policies.len() >= LOCAL_USER_POLICY_CACHE_LIMIT {
            policies.clear();
            expiry.clear();
        }
    }
}

fn session_cache_key(token: &str) -> String {
    format!("session:{}", hex::encode(Sha256::digest(token.as_bytes())))
}

fn api_key_session_cache_key(token: &str, device_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hasher.update([0]);
    hasher.update(device_id.as_bytes());
    format!("api-key-session:{}", hex::encode(hasher.finalize()))
}

fn api_key_token_index_key(token: &str) -> String {
    format!(
        "api-key-sessions:{}",
        hex::encode(Sha256::digest(token.as_bytes()))
    )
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

fn user_media_read_index_key(user_id: Uuid) -> String {
    format!("user-media-read-keys:{user_id}")
}

fn item_detail_index_key(item_id: i64) -> String {
    format!("item-detail-keys:{item_id}")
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

fn record_recently_deleted_path_at(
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

fn check_recently_deleted_path_at(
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

#[cfg(test)]
mod tests {
    use super::{
        LOCAL_SESSION_CACHE_LIMIT, SessionCache, prune_local_session_cache, session_cache_key,
        user_media_read_cache_key,
    };
    use uuid::Uuid;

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
                    user_name: None,
                    device_id: "device".into(),
                    is_admin: false,
                    is_api_key: false,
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
                user_name: None,
                device_id: "device".into(),
                is_admin: false,
                is_api_key: false,
                client_name: None,
                device_name: None,
            },
        );

        assert_eq!(sessions.len(), 1);
        assert!(sessions.contains_key("fresh"));
    }

    #[tokio::test]
    async fn claimed_task_stays_registered_and_active_across_queue_handoff() {
        let state = test_state();
        let key = "RefreshLibrary";
        state.track_claimed_task(key);
        assert!(!state.wait_for_active_jobs(std::time::Duration::ZERO).await);
        assert!(state.cancel_running_task(key));
        let claim = state.take_claimed_task(key).unwrap();
        assert!(state.take_claimed_task(key).is_none());
        assert!(!state.wait_for_active_jobs(std::time::Duration::ZERO).await);
        assert_eq!(
            *claim.cancel_rx.borrow(),
            Some(super::CancelReason::UserRequested)
        );
        drop(claim);
        assert!(!state.cancel_running_task(key));
        assert!(state.wait_for_active_jobs(std::time::Duration::ZERO).await);
    }

    #[tokio::test]
    async fn task_cancellation_guard_signals_and_cleans_up_channel() {
        let state = test_state();
        let (mut rx, guard) = state.register_task_cancellation("markers");
        assert!(!*rx.borrow());
        assert!(state.cancel_running_task("markers"));
        assert!(rx.wait_for(|cancelled| *cancelled).await.is_ok());
        drop(guard);
        assert!(!state.cancel_running_task("markers"));

        let (reason, supervisor) = state.register_job_cancellation("task:markers");
        let (mut rx, worker) = state.register_task_cancellation("markers");
        assert_eq!(
            state.cancel_all_jobs(super::CancelReason::ServerShutdown),
            1
        );
        assert!(rx.wait_for(|cancelled| *cancelled).await.is_ok());
        drop(worker);
        assert_eq!(*reason.borrow(), Some(super::CancelReason::ServerShutdown));
        assert!(state.cancel_running_task("markers"));
        drop(supervisor);
        assert!(!state.cancel_running_task("markers"));
    }

    #[test]
    fn recently_deleted_path_is_library_scoped_and_expires_after_ttl() {
        let map = dashmap::DashMap::new();
        let now = std::time::Instant::now();
        let ttl = std::time::Duration::from_secs(60);
        let lib_a = 10_i64;
        let lib_b = 11_i64;

        super::record_recently_deleted_path_at(
            &map,
            lib_a,
            std::path::Path::new("/media/115//Movies/Foo.mkv"),
            now,
            ttl,
        );

        assert!(super::check_recently_deleted_path_at(
            &map,
            lib_a,
            std::path::Path::new("/media/115/Movies/Foo.mkv"),
            now + std::time::Duration::from_secs(5),
            ttl,
        ));
        // Another library sharing the same path MUST NOT be suppressed!
        assert!(!super::check_recently_deleted_path_at(
            &map,
            lib_b,
            std::path::Path::new("/media/115/Movies/Foo.mkv"),
            now + std::time::Duration::from_secs(5),
            ttl,
        ));
        assert!(!super::check_recently_deleted_path_at(
            &map,
            lib_a,
            std::path::Path::new("/media/115/Movies/Other.mkv"),
            now + std::time::Duration::from_secs(5),
            ttl,
        ));
        // Expired past TTL -> no longer suppressed
        assert!(!super::check_recently_deleted_path_at(
            &map,
            lib_a,
            std::path::Path::new("/media/115/Movies/Foo.mkv"),
            now + std::time::Duration::from_secs(61),
            ttl,
        ));
    }

    fn test_state() -> super::AppState {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://postgres:postgres@127.0.0.1:1/unused")
            .unwrap();
        let config = crate::config::AppConfig {
            database_url: "postgres://postgres:postgres@127.0.0.1:1/unused".into(),
            database_max_connections: 2,
            redis_url: None,
            redis_key_prefix: "test".into(),
            server_host: "127.0.0.1".into(),
            server_port: 8096,
            ffmpeg_path: std::path::PathBuf::from("ffmpeg"),
            ffprobe_path: std::path::PathBuf::from("ffprobe"),
            transcode_dir: std::env::temp_dir(),
            cache_dir: std::env::temp_dir(),
            config_dir: std::env::temp_dir(),
            data_dir: std::env::temp_dir(),
            server_id: "test-server".into(),
            web_dir: None,
        };
        let (fs_tx, _fs_rx) = tokio::sync::mpsc::channel(4);
        super::AppState::new(pool, config, fs_tx, None).0
    }

    #[tokio::test]
    async fn visible_library_ids_reject_fills_started_before_invalidation() {
        let state = test_state();
        let reader = state.clone();
        let user_id = Uuid::nil();
        let epoch = reader.visible_library_ids_epoch();
        state.invalidate_all_visible_library_ids().await;
        reader
            .cache_visible_library_ids_if_current(user_id, vec![10], epoch)
            .await;
        assert_eq!(state.cached_visible_library_ids(user_id).await, None);

        let current = reader.visible_library_ids_epoch();
        reader
            .cache_visible_library_ids_if_current(user_id, vec![20], current)
            .await;
        assert_eq!(
            state.cached_visible_library_ids(user_id).await,
            Some(vec![20])
        );

        let before_user_policy_invalidation = reader.visible_library_ids_epoch();
        state.invalidate_user_authorization_cache(user_id).await;
        assert!(
            reader.visible_library_ids_epoch() > before_user_policy_invalidation,
            "per-user policy invalidation must advance visible_library_ids_epoch for active HLS checks"
        );
        reader
            .cache_visible_library_ids_if_current(
                user_id,
                vec![30],
                before_user_policy_invalidation,
            )
            .await;
        assert_eq!(state.cached_visible_library_ids(user_id).await, None);

        let before_global_invalidation = reader.global_cache_epoch();
        state.invalidate_all_caches().await.unwrap();
        assert!(reader.global_cache_epoch() > before_global_invalidation);
        reader
            .cache_visible_library_ids_if_current(user_id, vec![20], current)
            .await;
        assert_eq!(state.cached_visible_library_ids(user_id).await, None);
    }

    #[tokio::test]
    async fn media_epoch_and_scope_generations_are_shared_across_clones() {
        let state = test_state();
        let reader = state.clone();
        let ttl = std::time::Duration::from_secs(60);
        let users = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        let keys = users.map(|id| format!("item-detail:local:user:{id}:42:fields=abc"));
        let put =
            |key: &str| state.cache_item_detail_locally(key.into(), serde_json::json!(1), ttl);
        let hit = |key: &str| reader.cached_item_detail_locally(key).is_some();
        let shared = "item-detail:shared:42";
        let other = "item-detail:shared:420";
        put(shared);
        put(other);
        for key in &keys {
            put(key);
        }
        let before = reader.media_read_cache_epoch();
        state.invalidate_item_detail_caches(&[]).await;
        state.invalidate_users_media_read_cache(&[]).await;
        assert_eq!(reader.media_read_cache_epoch(), before);
        // Per-user invalidation advances only per-user epochs without advancing
        // the global media_read_cache_epoch.
        state.invalidate_users_media_read_cache(&users[..2]).await;
        assert_eq!(reader.media_read_cache_epoch(), before);
        assert_eq!(reader.user_media_read_cache_epoch(users[0]), (before, 1));
        assert_eq!(reader.user_media_read_cache_epoch(users[1]), (before, 1));
        assert_eq!(reader.user_media_read_cache_epoch(users[2]), (before, 0));
        assert!(!hit(&keys[0]) && !hit(&keys[1]));
        assert!(hit(&keys[2]) && hit(shared));
        put(&keys[0]);
        assert!(hit(&keys[0]));
        state.invalidate_user_media_read_cache(users[2]).await;
        assert_eq!(reader.media_read_cache_epoch(), before);
        assert_eq!(reader.user_media_read_cache_epoch(users[2]), (before, 1));
        assert!(!hit(&keys[2]) && hit(&keys[0]));
        state.invalidate_item_detail_caches(&[42, 42, 999]).await;
        assert_eq!(reader.media_read_cache_epoch(), before + 1);
        assert_eq!(
            reader.user_media_read_cache_epoch(users[0]),
            (before + 1, 1)
        );
        assert!(!state.local_item_cache_mut().items.contains_key(&999));
        assert!(!hit(&keys[0]) && !hit(shared) && hit(other));
        put(shared);
        assert!(hit(shared) && !hit(&keys[0]));
        state.invalidate_media_read_cache().await;
        assert_eq!(reader.media_read_cache_epoch(), before + 2);
        assert!(!hit(shared) && !hit(other));
        put(shared);
        state.invalidate_all_caches().await.unwrap();
        assert_eq!(reader.media_read_cache_epoch(), before + 3);
        assert!(!hit(shared));
    }

    #[tokio::test]
    async fn capacity_eviction_retires_scope_and_expiry_metadata_on_replacement() {
        let state = test_state();
        state.set_item_detail_cache_limit(256);
        let ttl = std::time::Duration::from_secs(60);
        let short = std::time::Duration::from_secs(10);
        let key = format!("item-detail:local:user:{}:1", Uuid::new_v4());
        state.cache_item_detail_locally(key.clone(), serde_json::json!(1), short);
        state.cache_item_detail_locally(key.clone(), serde_json::json!(2), ttl);
        state.cache_item_detail_locally("item-detail:shared:2".into(), serde_json::json!(2), short);
        for i in 3..=257 {
            state.cache_item_detail_locally(
                format!("item-detail:shared:{i}"),
                serde_json::json!(i),
                ttl,
            );
        }
        assert_eq!(
            state.cached_item_detail_locally(&key),
            Some(serde_json::json!(2))
        );
        assert!(
            state
                .cached_item_detail_locally("item-detail:shared:2")
                .is_none()
        );
        let cache = state.local_item_cache_mut();
        assert_eq!(cache.entries.len(), 256);
        assert_eq!(cache.expiry.len(), 256);
        assert_eq!(cache.items.len(), 256);
        assert_eq!(cache.users.len(), 1);
        assert_eq!(cache.items[&1].entries, 1);
    }

    #[tokio::test]
    async fn item_detail_cache_limit_and_scoped_invalidation_preserve_unrelated_items() {
        let state = test_state();
        let user_id = Uuid::new_v4();
        let item_a = 100_i64;
        let item_b = 101_i64;
        let ttl = std::time::Duration::from_secs(60);

        state.cache_item_detail_locally(
            format!("item-detail:shared:{item_a}"),
            serde_json::json!({"id": "a"}),
            ttl,
        );
        state.cache_item_detail_response_locally(
            format!("item-detail:local:user:{user_id}:{item_a}:fields=abc"),
            bytes::Bytes::from_static(b"{}"),
            ttl,
        );
        state.cache_item_detail_locally(
            format!("item-detail:shared:{item_b}"),
            serde_json::json!({"id": "b"}),
            ttl,
        );

        state.invalidate_item_detail_caches(&[item_a]).await;
        assert!(
            state
                .cached_item_detail_locally(&format!("item-detail:shared:{item_a}"))
                .is_none()
        );
        assert!(
            state
                .cached_item_detail_response_locally(&format!(
                    "item-detail:local:user:{user_id}:{item_a}:fields=abc"
                ))
                .is_none()
        );
        assert!(
            state
                .cached_item_detail_locally(&format!("item-detail:shared:{item_b}"))
                .is_some()
        );

        // Dynamic cache limit shrinks cleanly to minimum bound (256)
        state.set_item_detail_cache_limit(512);
        assert_eq!(state.item_detail_cache_limit(), 512);
        for i in 0..300_i64 {
            state.cache_item_detail_locally(
                format!("item-detail:shared:{}", 1000 + i),
                serde_json::json!({"i": i}),
                ttl,
            );
        }
        state.set_item_detail_cache_limit(256);
        assert_eq!(state.item_detail_cache_limit(), 256);
        let cache = state.local_item_cache_mut();
        assert_eq!(cache.entries.len(), 256);
        assert_eq!(cache.expiry.len(), 256);
        assert_eq!(cache.items.len(), 256);
        assert!(cache.users.is_empty());
    }

    #[tokio::test]
    async fn show_episodes_local_cache_invalidates_per_user_and_globally() {
        let state = test_state();
        let user_a = Uuid::new_v4();
        let user_b = Uuid::new_v4();
        let series_id = 4242_i64;
        let ttl = std::time::Duration::from_secs(60);
        let key_a = format!("show-episodes:{user_a}:{series_id}:deadbeef");
        let key_b = format!("show-episodes:{user_b}:{series_id}:cafebabe");

        state.cache_item_detail_response_locally(
            key_a.clone(),
            bytes::Bytes::from_static(b"{\"Items\":[\"a\"]}"),
            ttl,
        );
        state.cache_item_detail_response_locally(
            key_b.clone(),
            bytes::Bytes::from_static(b"{\"Items\":[\"b\"]}"),
            ttl,
        );
        assert!(state.cached_item_detail_response_locally(&key_a).is_some());
        assert!(state.cached_item_detail_response_locally(&key_b).is_some());

        // Per-user invalidation clears only user_a's show-episodes cache.
        state.invalidate_user_media_read_cache(user_a).await;
        assert!(state.cached_item_detail_response_locally(&key_a).is_none());
        assert!(state.cached_item_detail_response_locally(&key_b).is_some());

        // Global invalidation clears remaining users as well.
        state.invalidate_media_read_cache().await;
        assert!(state.cached_item_detail_response_locally(&key_b).is_none());
    }

    #[tokio::test]
    async fn catalog_media_cache_epoch_survives_user_playstate_but_advances_on_catalog_invalidation()
     {
        let state = test_state();
        let user_id = Uuid::new_v4();
        let start = state.catalog_media_cache_epoch();

        // User playstate and single-item detail invalidations must not churn
        // catalog-wide artwork metadata caches.
        state.invalidate_user_media_read_cache(user_id).await;
        state.invalidate_item_detail_caches(&[42]).await;
        assert_eq!(state.catalog_media_cache_epoch(), start);

        // Catalog, resource-kind, and full cache invalidations advance immediately.
        state.invalidate_media_read_cache().await;
        assert_eq!(state.catalog_media_cache_epoch(), start + 1);
        state.invalidate_media_resource_kind(42);
        assert_eq!(state.catalog_media_cache_epoch(), start + 2);
        state.invalidate_all_caches().await.unwrap();
        assert_eq!(state.catalog_media_cache_epoch(), start + 3);
    }

    #[test]
    fn playback_track_preferences_defaults_and_sanitization() {
        let defaults = super::PlaybackTrackPreferences::default();
        assert_eq!(defaults.audio_language_order, vec!["original"]);
        assert_eq!(
            defaults.subtitle_language_order,
            vec![
                "zh-hans-bilingual",
                "zh-hans",
                "zh-hant-bilingual",
                "zh-hant",
                "zho"
            ]
        );
        assert_eq!(defaults.subtitle_mode, "Smart");
        assert!(defaults.prefer_external_subtitles);
        assert!(defaults.prefer_ass_subtitles);
        assert!(defaults.prefer_text_subtitles);

        let serialized = serde_json::to_value(&defaults).unwrap();
        assert_eq!(serialized["SubtitleMode"], "Smart");
        assert_eq!(
            serialized["AudioLanguageOrder"],
            serde_json::json!(["original"])
        );

        let dirty = super::PlaybackTrackPreferences {
            audio_language_order: vec![
                "  ZH-Mandarin ".into(),
                "zh-mandarin".into(),
                "bad-token!".into(),
                "EN".into(),
                "jpn".into(),
                "a".into(),
                "abcd".into(),
                "Original".into(),
            ],
            subtitle_language_order: (0_u8..25)
                .map(|i| {
                    let c1 = (b'a' + (i / 26)) as char;
                    let c2 = (b'a' + (i % 26)) as char;
                    format!("{c1}{c2}")
                })
                .collect(),
            subtitle_mode: "onlyforced".into(),
            prefer_external_subtitles: false,
            prefer_ass_subtitles: true,
            prefer_text_subtitles: false,
        }
        .sanitized();

        assert_eq!(
            dirty.audio_language_order,
            vec!["zh-mandarin", "en", "jpn", "original"]
        );
        assert_eq!(dirty.subtitle_language_order.len(), 16);
        assert_eq!(dirty.subtitle_language_order[0], "aa");
        assert_eq!(dirty.subtitle_language_order[15], "ap");
        assert_eq!(dirty.subtitle_mode, "OnlyForced");

        let from_invalid_json = super::PlaybackTrackPreferences::from_json_str("not json");
        assert_eq!(from_invalid_json, defaults);

        let from_val = super::PlaybackTrackPreferences::from_json_value(&serde_json::json!({
            "SubtitleMode": "hearingimpaired",
            "AudioLanguageOrder": ["ZH_CANTONESE", "invalid_123", "zh-cantonese", "yue"],
            "PreferAssSubtitles": false
        }));
        assert_eq!(from_val.subtitle_mode, "HearingImpaired");
        assert_eq!(from_val.audio_language_order, vec!["zh-cantonese", "yue"]);
        assert!(!from_val.prefer_ass_subtitles);
        assert!(from_val.prefer_external_subtitles);
        assert_eq!(
            super::PlaybackTrackPreferences::from_json_str(r#"{"SubtitleMode":"Bogus"}"#)
                .subtitle_mode,
            "Smart"
        );
    }

    #[test]
    fn item_detail_scopes_extracts_user_and_item_for_all_key_variants() {
        let user_id = Uuid::new_v4();
        assert_eq!(
            super::item_detail_scopes(&format!("item-detail:user:{user_id}:42")),
            (Some(user_id), Some(42))
        );
        assert_eq!(
            super::item_detail_scopes(&format!("item-detail:user:{user_id}:42:fields=abc")),
            (Some(user_id), Some(42))
        );
        assert_eq!(
            super::item_detail_scopes(&format!("item-detail:local:user:{user_id}:99:fields=1")),
            (Some(user_id), Some(99))
        );
        assert_eq!(
            super::item_detail_scopes("item-detail:user:42"),
            (None, Some(42))
        );
        assert_eq!(
            super::item_detail_scopes("item-detail:shared:77"),
            (None, Some(77))
        );
    }

    #[tokio::test]
    async fn item_detail_if_current_guards_stale_fills_and_trim_prunes_invalidated_before_live() {
        let state = test_state();
        state.set_item_detail_cache_limit(256);
        let user_id = Uuid::new_v4();
        let long_ttl = std::time::Duration::from_secs(120);
        let short_ttl = std::time::Duration::from_secs(30);

        let stale_epoch = state.media_read_cache_epoch();
        state.invalidate_item_detail_caches(&[1]).await;
        state.cache_item_detail_locally_if_current(
            "item-detail:shared:1".into(),
            serde_json::json!({"stale": true}),
            long_ttl,
            stale_epoch,
        );
        assert!(
            state
                .cached_item_detail_locally("item-detail:shared:1")
                .is_none(),
            "stale reader must not stamp current epoch after invalidation"
        );

        let current_epoch = state.media_read_cache_epoch();
        state.cache_item_detail_locally_if_current(
            format!("item-detail:user:{user_id}:500"),
            serde_json::json!({"v": 1}),
            long_ttl,
            current_epoch,
        );
        assert!(
            state
                .cached_item_detail_locally(&format!("item-detail:user:{user_id}:500"))
                .is_some()
        );
        // Both user and item invalidations reach `item-detail:user:{uuid}:{item_id}`.
        state.invalidate_user_media_read_cache(user_id).await;
        assert!(
            state
                .cached_item_detail_locally(&format!("item-detail:user:{user_id}:500"))
                .is_none()
        );

        // Fill 128 long-TTL entries, invalidate them, then fill 256 short-TTL live entries:
        // trim_to must prune the 128 invalidated long-TTL entries instead of evicting live ones.
        state.invalidate_media_read_cache().await;
        for i in 0..128_i64 {
            state.cache_item_detail_locally(
                format!("item-detail:shared:{}", 2000 + i),
                serde_json::json!(i),
                long_ttl,
            );
        }
        let dead_ids: Vec<i64> = (2000..2128).collect();
        state.invalidate_item_detail_caches(&dead_ids).await;
        for i in 0..256_i64 {
            state.cache_item_detail_locally(
                format!("item-detail:shared:{}", 3000 + i),
                serde_json::json!(i),
                short_ttl,
            );
        }
        for i in 0..256_i64 {
            assert!(
                state
                    .cached_item_detail_locally(&format!("item-detail:shared:{}", 3000 + i))
                    .is_some(),
                "live short-TTL entry {i} must survive because invalidated slots were pruned first"
            );
        }
    }

    #[tokio::test]
    async fn api_key_multi_device_sessions_and_auth_epochs_reject_stale_fills() {
        let state = test_state();
        let user_a = Uuid::new_v4();
        let user_b = Uuid::new_v4();

        let mk_session = |sid: &str, uid: Uuid, dev: &str| super::CachedSession {
            session_id: sid.into(),
            user_id: uid,
            user_name: Some("Alice".into()),
            device_id: dev.into(),
            is_admin: true,
            is_api_key: true,
            client_name: Some("Infuse".into()),
            device_name: Some(dev.into()),
        };

        let init_epoch = state.auth_cache_epoch();
        state
            .cache_api_key_session_if_current(
                "shared-api-key",
                "apple-tv",
                mk_session("s1", user_a, "apple-tv"),
                init_epoch,
            )
            .await;
        state
            .cache_api_key_session_if_current(
                "shared-api-key",
                "iphone",
                mk_session("s2", user_a, "iphone"),
                init_epoch,
            )
            .await;
        state
            .cache_api_key_session_if_current(
                "other-api-key",
                "ipad",
                mk_session("s3", user_b, "ipad"),
                init_epoch,
            )
            .await;

        assert_eq!(
            state
                .cached_api_key_session("shared-api-key", "apple-tv")
                .await
                .unwrap()
                .session_id,
            "s1"
        );
        assert_eq!(
            state
                .cached_api_key_session("shared-api-key", "iphone")
                .await
                .unwrap()
                .session_id,
            "s2"
        );

        // Device eviction bumps auth_cache_epoch, removes only that device's API-key slot,
        // and rejects stale fills started before the eviction.
        let before_device_evict = state.auth_cache_epoch();
        state.remove_cached_device_sessions("apple-tv").await;
        assert!(state.auth_cache_epoch() > before_device_evict);
        state
            .cache_api_key_session_if_current(
                "shared-api-key",
                "apple-tv",
                mk_session("s1-stale", user_a, "apple-tv"),
                before_device_evict,
            )
            .await;
        assert!(
            state
                .cached_api_key_session("shared-api-key", "apple-tv")
                .await
                .is_none()
        );
        assert!(
            state
                .cached_api_key_session("shared-api-key", "iphone")
                .await
                .is_some()
        );

        // Token eviction bumps auth_cache_epoch, removes remaining devices sharing that API key
        // without touching other keys, and rejects stale session fills.
        let before_token_evict = state.auth_cache_epoch();
        state.remove_cached_session("shared-api-key").await;
        assert!(state.auth_cache_epoch() > before_token_evict);
        state
            .cache_session_if_current(
                "shared-api-key",
                mk_session("s2-stale", user_a, "iphone"),
                before_token_evict,
            )
            .await;
        assert!(state.cached_session("shared-api-key").await.is_none());
        assert!(
            state
                .cached_api_key_session("shared-api-key", "iphone")
                .await
                .is_none()
        );
        assert!(
            state
                .cached_api_key_session("other-api-key", "ipad")
                .await
                .is_some()
        );

        // Session-ID eviction and user session eviction also bump auth_cache_epoch.
        let before_id_evict = state.auth_cache_epoch();
        state.evict_cached_sessions_by_ids(&["s3".into()]).await;
        assert!(state.auth_cache_epoch() > before_id_evict);
        assert!(
            state
                .cached_api_key_session("other-api-key", "ipad")
                .await
                .is_none()
        );

        let before_user_evict = state.auth_cache_epoch();
        state.remove_cached_user_sessions(user_a).await;
        assert!(state.auth_cache_epoch() > before_user_evict);

        // User authorization invalidation bumps auth_cache_epoch and rejects stale policy fills.
        let old_auth_epoch = state.auth_cache_epoch();
        state.invalidate_user_authorization_cache(user_b).await;
        assert!(state.auth_cache_epoch() > old_auth_epoch);
        state
            .cache_user_policy_if_current(
                user_b,
                serde_json::json!({"IsAdministrator": true}),
                old_auth_epoch,
            )
            .await;
        assert!(state.cached_user_policy(user_b).await.is_none());

        let cur_auth_epoch = state.auth_cache_epoch();
        state
            .cache_user_policy_if_current(
                user_b,
                serde_json::json!({"IsAdministrator": false}),
                cur_auth_epoch,
            )
            .await;
        assert_eq!(
            state.cached_user_policy(user_b).await,
            Some(serde_json::json!({"IsAdministrator": false}))
        );

        // User-scoped local item-detail response fill rejects stale user_epoch
        // even when global media_read_cache_epoch has NOT changed.
        let ttl = std::time::Duration::from_secs(60);
        let stale_user_epoch = state.user_media_read_cache_epoch(user_a);
        let user_key = format!("item-detail:local:user:{user_a}:88");
        state.invalidate_user_media_read_cache(user_a).await;
        assert_eq!(state.media_read_cache_epoch(), stale_user_epoch.0);
        state.cache_item_detail_response_locally_for_user_if_current(
            user_key.clone(),
            bytes::Bytes::from_static(b"{\"stale\":true}"),
            ttl,
            stale_user_epoch,
        );
        assert!(
            state
                .cached_item_detail_response_locally(&user_key)
                .is_none(),
            "stale user_epoch fill must be rejected even when global media_read_cache_epoch is unchanged"
        );
        let fresh_user_epoch = state.user_media_read_cache_epoch(user_a);
        state.cache_item_detail_response_locally_for_user_if_current(
            user_key.clone(),
            bytes::Bytes::from_static(b"{\"fresh\":true}"),
            ttl,
            fresh_user_epoch,
        );
        assert_eq!(
            state
                .cached_item_detail_response_locally(&user_key)
                .as_deref(),
            Some(&b"{\"fresh\":true}"[..])
        );
    }
}
