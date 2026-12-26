//! Extended application state for emby-api, wrapping AppState with TranscodeManager.

mod image_scheduler;
pub(crate) use image_scheduler::*;
mod sessions;
pub(crate) use sessions::*;
mod images;
mod media_read;
pub(crate) use images::*;

use chrono::{DateTime, Utc};
use dashmap::{DashMap, mapref::entry::Entry};
pub use emby_app::http_client::{ProxyClientBuildError, ProxyHttpClientCache};
pub use emby_app::types::{BackupStatus, EMBY_COMPAT_VERSION, ServerControl, emby_date};
use emby_clouddrive::{CloudDriveConfig, CloudDriveService};
use emby_core::{
    concurrency::{
        DynamicGate, DynamicGatePermit, InflightClaimSet, InflightGuard, KeyedAsyncLocks,
        lock_unpoisoned,
    },
    config::{
        MAX_IMAGE_RENDER_CONCURRENCY, MAX_ITEM_DTO_CONCURRENCY,
        MAX_PASSWORD_VERIFICATION_CONCURRENCY, MAX_RENDERED_IMAGE_MEM_ENTRY_BYTES,
        default_image_render_concurrency, default_item_dto_concurrency,
        default_password_verification_concurrency, rendered_image_memory_cache_bytes,
    },
    error::{AppError, AppResult},
    state::AppState,
};
use emby_db::repo::images::MediaVersionImageTarget;
use emby_media::{strm::StrmRelayHandler, transcode::TranscodeManager};
use serde_json::Value;
use std::borrow::Cow;
use std::time::{Duration, Instant};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock},
};
use tokio::sync::{Mutex, broadcast, oneshot, watch};
use tracing_subscriber::{EnvFilter, Registry, reload};
use uuid::Uuid;

const ACTIVE_SESSION_SNAPSHOT_TTL: Duration = Duration::from_secs(5);
const SESSION_CAPABILITY_CACHE_LIMIT: usize = 4096;
const PLAYBACK_ACTIVITY_CACHE_LIMIT: usize = 16_384;
/// Stale-now-playing cleanup in `main.rs` uses a 2-minute cutoff; keep an
/// active playback runtime considered live slightly past that boundary so
/// unclean client disconnects trigger DB cleanup and then let idle polling stop.
const PLAYBACK_ACTIVE_RUNTIME_TTL: Duration = Duration::from_secs(3 * 60);
pub(crate) const DEFAULT_IMAGE_DIMENSION_CACHE_LIMIT: usize = 16_384;
pub(crate) const DEFAULT_IMAGE_TARGET_CACHE_LIMIT: usize = 16_384;
const IMAGE_TARGET_CACHE_TTL: Duration = Duration::from_secs(60);
const RENDERED_IMAGE_DISK_WRITE_CONCURRENCY: usize = 8;
// Includes both active writers and renders waiting for a writer.
const RENDERED_IMAGE_DISK_WRITE_QUEUE_LIMIT: usize = 16;

const LOGIN_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(15 * 60);
const LOGIN_ACCOUNT_MAX_FAILURES: u32 = 5;
const LOGIN_ACCOUNT_LOCKOUT: Duration = Duration::from_secs(5 * 60);
const LOGIN_IP_MAX_FAILURES: u32 = 20;
const LOGIN_IP_LOCKOUT: Duration = Duration::from_secs(10 * 60);
const LOGIN_RATE_LIMIT_MAX_ENTRIES: usize = 16_384;

#[derive(Debug, Clone)]
struct LoginFailureWindow {
    failures: VecDeque<Instant>,
    locked_until: Option<Instant>,
    last_activity: Instant,
}

impl LoginFailureWindow {
    fn prune_before(&mut self, now: Instant, window: Duration) {
        while let Some(&oldest) = self.failures.front() {
            if now.saturating_duration_since(oldest) >= window {
                self.failures.pop_front();
            } else {
                break;
            }
        }
    }

    fn is_expired(&self, now: Instant, window: Duration) -> bool {
        self.locked_until.is_none_or(|until| until <= now)
            && self
                .failures
                .back()
                .is_none_or(|&ts| now.saturating_duration_since(ts) >= window)
    }

    fn lockout_remaining(&self, now: Instant) -> Option<Duration> {
        self.locked_until
            .filter(|&until| until > now)
            .map(|until| until.saturating_duration_since(now))
    }
}

#[derive(Default)]
struct LoginRateLimitState {
    accounts: HashMap<(std::net::IpAddr, String), LoginFailureWindow>,
    ips: HashMap<std::net::IpAddr, LoginFailureWindow>,
}

/// Bounded in-memory sliding-window brute-force limiter for public-network logins.
#[derive(Default)]
pub(crate) struct LoginRateLimiter {
    inner: StdMutex<LoginRateLimitState>,
}

impl LoginRateLimiter {
    pub(crate) fn check(&self, ip: std::net::IpAddr, account_key: &str) -> Result<(), Duration> {
        self.check_at(Instant::now(), ip, account_key)
    }

    pub(crate) fn record_failure(&self, ip: std::net::IpAddr, account_key: &str) {
        self.record_failure_at(Instant::now(), ip, account_key);
    }

    pub(crate) fn record_success(&self, ip: std::net::IpAddr, account_key: &str) {
        let mut state = lock_unpoisoned(&self.inner);
        state.accounts.remove(&(ip, account_key.to_owned()));
    }

    fn check_at(
        &self,
        now: Instant,
        ip: std::net::IpAddr,
        account_key: &str,
    ) -> Result<(), Duration> {
        let state = lock_unpoisoned(&self.inner);
        let ip_wait = state
            .ips
            .get(&ip)
            .and_then(|entry| entry.lockout_remaining(now));
        let account_wait = state
            .accounts
            .get(&(ip, account_key.to_owned()))
            .and_then(|entry| entry.lockout_remaining(now));
        match (ip_wait, account_wait) {
            (Some(a), Some(b)) => Err(a.max(b)),
            (Some(wait), None) | (None, Some(wait)) => Err(wait),
            (None, None) => Ok(()),
        }
    }

    fn record_failure_at(&self, now: Instant, ip: std::net::IpAddr, account_key: &str) {
        let mut state = lock_unpoisoned(&self.inner);
        Self::bump_bucket(
            &mut state.accounts,
            (ip, account_key.to_owned()),
            now,
            LOGIN_ACCOUNT_MAX_FAILURES,
            LOGIN_ACCOUNT_LOCKOUT,
            LOGIN_RATE_LIMIT_MAX_ENTRIES,
        );
        Self::bump_bucket(
            &mut state.ips,
            ip,
            now,
            LOGIN_IP_MAX_FAILURES,
            LOGIN_IP_LOCKOUT,
            LOGIN_RATE_LIMIT_MAX_ENTRIES,
        );
    }

    fn bump_bucket<K: Eq + std::hash::Hash + Clone>(
        map: &mut HashMap<K, LoginFailureWindow>,
        key: K,
        now: Instant,
        max_failures: u32,
        lockout: Duration,
        max_entries: usize,
    ) {
        if !map.contains_key(&key) && map.len() >= max_entries {
            map.retain(|_, entry| !entry.is_expired(now, LOGIN_RATE_LIMIT_WINDOW));
            if map.len() >= max_entries
                && let Some(oldest_key) = map
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_activity)
                    .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
        let entry = map.entry(key).or_insert_with(|| LoginFailureWindow {
            failures: VecDeque::with_capacity(max_failures as usize),
            locked_until: None,
            last_activity: now,
        });
        if entry.locked_until.is_some_and(|until| until <= now) {
            entry.locked_until = None;
        }
        entry.prune_before(now, LOGIN_RATE_LIMIT_WINDOW);
        entry.failures.push_back(now);
        entry.last_activity = now;
        if entry.failures.len() >= max_failures as usize {
            entry.locked_until = Some(now + lockout);
            entry.failures.clear();
        }
    }
}

pub type LogFilterHandle = reload::Handle<EnvFilter, Registry>;

pub fn normalize_log_level(value: &str) -> Result<&'static str, &'static str> {
    match value.trim().to_ascii_uppercase().as_str() {
        "ERROR" => Ok("error"),
        "WARN" | "WARNING" => Ok("warn"),
        "INFO" => Ok("info"),
        "DEBUG" => Ok("debug"),
        "TRACE" => Ok("trace"),
        _ => Err("LogLevel must be ERROR, WARN, INFO, DEBUG, or TRACE"),
    }
}

pub(crate) fn hash_id_list(ids: &[i64]) -> String {
    use sha2::Digest;
    let mut digest = sha2::Sha256::new();
    for id in ids {
        digest.update(id.to_be_bytes());
    }
    hex::encode(digest.finalize())
}

pub(crate) fn hash_sorted_id_list(ids: &[i64]) -> String {
    let mut sorted = ids.to_vec();
    sorted.sort_unstable();
    hash_id_list(&sorted)
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SearchSortFlags {
    pub enable_chinese_search: bool,
    pub enable_pinyin_sort: bool,
}

/// Extended state used by all emby-api route handlers.
/// Wraps the core AppState and adds the TranscodeManager.
#[derive(Clone)]
pub struct ApiState {
    /// Core application state (DB, config, sessions, etc.)
    pub inner: AppState,
    /// Transcode manager for FFmpeg operations
    pub transcode_manager: Arc<TranscodeManager>,
    /// Process-wide HTTP client for remote STRM relay.  Reqwest clients own
    /// their connection pool, so rebuilding one per Range request prevents
    /// keep-alive and TLS reuse during seeking.
    pub strm_relay: StrmRelayHandler,
    /// Built-in CloudDrive2 integration service (gRPC-Web client, change
    /// monitor status, and playback prefetch coordinator).
    pub clouddrive: Arc<CloudDriveService>,
    /// Shared resolver configuration, redirect cache and recent resolution logs.
    pub direct_link: Arc<emby_app::direct_link::DirectLinkService>,
    /// Keep concurrent admin updates in the same order in the database and in memory.
    pub(crate) direct_link_config_update_lock: Arc<Mutex<()>>,
    pub posterizarr: Arc<emby_app::posterizarr::PosterizarrService>,
    pub(crate) posterizarr_config_update_lock: Arc<Mutex<()>>,
    /// Built-in Emby-compatible Webhook configuration cache, test sender, and
    /// recent delivery log.
    pub webhooks: Arc<crate::webhooks::WebhookService>,
    /// Shared Trakt & DuckLog OAuth/scrobble/sync state (shared with dispatcher
    /// and scheduled tasks).
    pub scrobble: Arc<crate::scrobble::ScrobbleState>,
    /// Shared Playback Reporting runtime configuration & serialized settings handle.
    pub playback_reporting: Arc<crate::playback_reporting::PlaybackReportingState>,
    /// Optional process-control channel installed by the server binary.
    /// Test routers and embedded callers deliberately leave this unset.
    server_control_tx: Option<watch::Sender<ServerControl>>,
    /// Runtime-reloadable tracing filter installed by the server binary.
    log_filter: Option<LogFilterHandle>,
    active_session_snapshot: Arc<Mutex<ActiveSessionSnapshot>>,
    pub(crate) session_updates: Arc<SessionUpdates>,
    /// Coalesces concurrent on-demand probes for the same media item.
    media_info_probe_locks: Arc<KeyedAsyncLocks<String>>,
    /// Items that have already been handed to the background probe queue.
    /// RAII guards automatically release claims on cancellation or panic.
    media_info_probe_pending: Arc<InflightClaimSet<i64>>,
    /// Administrator actions acknowledge before their scraper/download worker
    /// completes. RAII guards keep one worker per target without leaking claims.
    metadata_refresh_pending: Arc<InflightClaimSet<i64>>,
    images: Arc<ImageState>,
    /// Collapses concurrent expensive shared media-read cache misses, such as
    /// the title-prefix index built during a burst of client logins.
    media_read_cache_locks: Arc<KeyedAsyncLocks<String>>,
    /// Collapses concurrent extraction requests for the same cached subtitle
    /// or attachment. This avoids launching multiple FFmpeg processes for a
    /// single cache miss.
    media_extraction_locks: Arc<KeyedAsyncLocks<String>>,
    /// Serializes playback lifecycle transitions (Start/Progress/Stop) per
    /// session so delayed Stop requests cannot race with a newly started item
    /// and clear its runtime cache or database `now_playing_item_id`.
    playback_lifecycle_locks: Arc<KeyedAsyncLocks<String>>,
    /// Serializes updates to a session's capability JSON. Playback reports
    /// carry a partial player state, so concurrent read-modify-write updates
    /// must not discard queue or remote-control fields.
    session_runtime_locks: Arc<KeyedAsyncLocks<String>>,
    /// A session's capabilities change rarely, while playback clients can
    /// repeat identical state on every heartbeat. Keep the current JSON in
    /// a sharded map so concurrent sessions do not serialize on one mutex.
    session_capabilities: Arc<DashMap<String, Arc<Value>>>,
    /// Bounded per-session cache of the active item's runtime ticks so high-
    /// frequency playback heartbeats do not re-query PostgreSQL for duration.
    playback_runtimes: Arc<DashMap<String, PlaybackSessionRuntime>>,
    /// Limits auxiliary FFmpeg work (subtitle and attachment extraction) so
    /// bursts of metadata requests cannot compete with active playback.
    media_extraction_semaphore: Arc<tokio::sync::Semaphore>,
    /// Manual refresh is an asynchronous administrative operation. Keep the
    /// number of whole refresh trees bounded across requests, not just the
    /// per-series fan-out within one request.
    metadata_refresh_semaphore: Arc<tokio::sync::Semaphore>,
    /// Bounds CPU-bound Argon2 work so authentication bursts do not occupy
    /// every Tokio worker that serves media APIs. Dynamically resizable live.
    password_verification_gate: Arc<DynamicGate>,
    /// Bounds CPU-heavy JSON decoding used to materialize large item pages.
    /// Wide `Fields=MediaStreams` queries can otherwise keep every async
    /// worker busy during a concurrent library browse. Dynamically resizable live.
    item_dto_gate: Arc<DynamicGate>,
    /// FFmpeg's encoder inventory is fixed for the lifetime of the container.
    /// Cache it after the first administrator opens the encoding page instead
    /// of spawning FFmpeg for each codec definition request.
    pub(crate) video_codec_info: Arc<tokio::sync::OnceCell<Vec<Value>>>,
    /// Cached per-codec software encoder parameters (`V-E-libx264` / `V-E-libx265`)
    /// tagged with `AppState::global_cache_epoch()` so HLS playlist refreshes avoid
    /// hitting PostgreSQL while full cache invalidations (e.g. backup restore) clear them.
    pub(crate) software_encoder_settings:
        Arc<DashMap<&'static str, (u64, crate::routes::encoding::SoftwareEncoderSettings)>>,
    /// A complete Emby migration can scan many files and download many cached
    /// images. Only one request may perform that work at a time.
    emby_migration_semaphore: Arc<tokio::sync::Semaphore>,
    /// Full archive generation and recovery are filesystem and database-wide
    /// operations and therefore run one at a time.
    pub(crate) backup_operation: Arc<StdMutex<BackupStatus>>,
    /// Sliding-window login brute-force limiter for public-network clients.
    pub(crate) login_rate_limiter: Arc<LoginRateLimiter>,
}

impl ApiState {
    pub(crate) async fn search_sort_flags(&self) -> SearchSortFlags {
        let config = self.runtime_config.read().await;
        SearchSortFlags {
            enable_chinese_search: config.enhancements.enable_chinese_search,
            enable_pinyin_sort: config.enhancements.enable_pinyin_sort,
        }
    }

    pub fn new(inner: AppState, transcode_manager: Arc<TranscodeManager>) -> Self {
        Self {
            inner,
            transcode_manager,
            strm_relay: StrmRelayHandler::new(),
            clouddrive: CloudDriveService::new(CloudDriveConfig::default()),
            direct_link: Arc::new(emby_app::direct_link::DirectLinkService::new()),
            direct_link_config_update_lock: Arc::default(),
            posterizarr: Arc::default(),
            posterizarr_config_update_lock: Arc::default(),
            webhooks: Arc::new(crate::webhooks::WebhookService::new()),
            scrobble: Arc::new(crate::scrobble::ScrobbleState::new()),
            playback_reporting: Arc::new(
                crate::playback_reporting::PlaybackReportingState::default(),
            ),
            server_control_tx: None,
            log_filter: None,
            active_session_snapshot: Arc::new(Mutex::new(ActiveSessionSnapshot::default())),
            session_updates: Arc::default(),
            media_info_probe_locks: Arc::new(KeyedAsyncLocks::default()),
            media_info_probe_pending: Arc::new(InflightClaimSet::new()),
            metadata_refresh_pending: Arc::new(InflightClaimSet::new()),
            images: Arc::new(ImageState::default()),
            media_read_cache_locks: Arc::new(KeyedAsyncLocks::default()),
            media_extraction_locks: Arc::new(KeyedAsyncLocks::default()),
            playback_lifecycle_locks: Arc::new(KeyedAsyncLocks::default()),
            session_runtime_locks: Arc::new(KeyedAsyncLocks::default()),
            session_capabilities: Arc::new(DashMap::new()),
            playback_runtimes: Arc::new(DashMap::new()),
            media_extraction_semaphore: Arc::new(tokio::sync::Semaphore::new(
                std::thread::available_parallelism()
                    .map(|parallelism| parallelism.get().clamp(1, 4))
                    .unwrap_or(1),
            )),
            metadata_refresh_semaphore: Arc::new(tokio::sync::Semaphore::new(2)),
            password_verification_gate: Arc::new(DynamicGate::new(
                default_password_verification_concurrency(),
            )),
            item_dto_gate: Arc::new(DynamicGate::new(default_item_dto_concurrency())),
            video_codec_info: Arc::new(tokio::sync::OnceCell::new()),
            software_encoder_settings: Arc::new(DashMap::new()),
            emby_migration_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            backup_operation: Arc::new(StdMutex::new(BackupStatus::default())),
            login_rate_limiter: Arc::new(LoginRateLimiter::default()),
        }
    }

    pub fn with_server_control(mut self, tx: watch::Sender<ServerControl>) -> Self {
        self.server_control_tx = Some(tx);
        self
    }

    pub fn with_log_filter(mut self, log_filter: LogFilterHandle) -> Self {
        self.log_filter = Some(log_filter);
        self
    }

    pub fn with_clouddrive(mut self, clouddrive: Arc<CloudDriveService>) -> Self {
        self.clouddrive = clouddrive;
        self
    }

    pub fn with_scrobble(mut self, scrobble: Arc<crate::scrobble::ScrobbleState>) -> Self {
        self.scrobble = scrobble;
        self
    }

    pub fn with_playback_reporting(
        mut self,
        playback_reporting: Arc<crate::playback_reporting::PlaybackReportingState>,
    ) -> Self {
        self.playback_reporting = playback_reporting;
        self
    }

    pub(crate) fn try_begin_emby_migration(&self) -> AppResult<tokio::sync::OwnedSemaphorePermit> {
        self.emby_migration_semaphore
            .clone()
            .try_acquire_owned()
            .map_err(|_| AppError::ValidationError("An Emby migration is already running".into()))
    }

    pub fn validate_log_level(&self, value: &str) -> Result<&'static str, String> {
        let level = normalize_log_level(value).map_err(str::to_string)?;
        if self.log_filter.is_none() {
            return Err("Runtime log filtering is unavailable".into());
        }
        Ok(level)
    }

    pub fn set_log_level(&self, value: &str) -> Result<&'static str, String> {
        let level = self.validate_log_level(value)?;
        let Some(filter) = &self.log_filter else {
            return Err("Runtime log filtering is unavailable".into());
        };
        filter
            .reload(EnvFilter::new(level))
            .map_err(|error| format!("Cannot update log level: {error}"))?;
        Ok(level)
    }

    pub fn can_control_server(&self) -> bool {
        self.server_control_tx.is_some()
    }

    /// Requests a process action from the hosting server.
    ///
    /// The watch sender remains valid even if no web handler is currently
    /// awaiting a request, so a successfully installed channel is enough to
    /// accept the command exactly once for the current server lifecycle.
    pub fn request_server_control(&self, action: ServerControl) -> bool {
        let Some(tx) = &self.server_control_tx else {
            return false;
        };
        tx.send_replace(action);
        true
    }

    pub(crate) fn media_info_probe_lock(&self, item_id: i64) -> Arc<Mutex<()>> {
        self.media_info_probe_locks.lock_for(item_id.to_string())
    }

    pub(crate) fn try_claim_media_info_probe(&self, item_id: i64) -> Option<InflightGuard<i64>> {
        self.media_info_probe_pending.try_claim(item_id)
    }

    pub(crate) fn try_claim_metadata_refresh(&self, item_id: i64) -> Option<InflightGuard<i64>> {
        self.metadata_refresh_pending.try_claim(item_id)
    }

    pub(crate) fn media_extraction_lock(&self, cache_key: String) -> Arc<Mutex<()>> {
        self.media_extraction_locks.lock_for(cache_key)
    }

    pub(crate) async fn acquire_metadata_refresh_permit(
        &self,
    ) -> AppResult<tokio::sync::OwnedSemaphorePermit> {
        self.metadata_refresh_semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| AppError::ServiceUnavailable("元数据刷新队列暂不可用".into()))
    }

    pub(crate) async fn acquire_media_extraction_permit(
        &self,
    ) -> AppResult<tokio::sync::SemaphorePermit<'_>> {
        self.media_extraction_semaphore
            .acquire()
            .await
            .map_err(|_| AppError::ServiceUnavailable("媒体提取并发队列暂不可用".into()))
    }

    pub fn set_item_dto_concurrency(&self, limit: usize) {
        self.item_dto_gate
            .set_limit(limit.clamp(1, MAX_ITEM_DTO_CONCURRENCY));
    }

    pub fn set_password_verification_concurrency(&self, limit: usize) {
        self.password_verification_gate
            .set_limit(limit.clamp(1, MAX_PASSWORD_VERIFICATION_CONCURRENCY));
    }

    pub(crate) async fn acquire_password_verification_permit(
        &self,
    ) -> AppResult<DynamicGatePermit> {
        Ok(self.password_verification_gate.acquire().await)
    }

    pub(crate) async fn acquire_item_dto_permit(&self) -> AppResult<DynamicGatePermit> {
        Ok(self.item_dto_gate.acquire().await)
    }
}

impl std::ops::Deref for ApiState {
    type Target = AppState;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[cfg(test)]
mod tests;
