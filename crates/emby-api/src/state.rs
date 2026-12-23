//! Extended application state for emby-api, wrapping AppState with TranscodeManager.

use dashmap::DashMap;
use emby_clouddrive::{CloudDriveConfig, CloudDriveService};
use emby_core::{
    concurrency::{
        DynamicGate, DynamicGatePermit, InflightClaimSet, InflightGuard, KeyedAsyncLocks,
    },
    config::{
        MAX_IMAGE_RENDER_CONCURRENCY, MAX_ITEM_DTO_CONCURRENCY,
        MAX_PASSWORD_VERIFICATION_CONCURRENCY, default_image_render_concurrency,
        default_item_dto_concurrency, default_password_verification_concurrency,
    },
    error::{AppError, AppResult},
    state::AppState,
};
use emby_media::{strm::StrmRelayHandler, transcode::TranscodeManager};
use serde_json::Value;
use std::time::{Duration, Instant};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex as StdMutex},
};
use tokio::sync::{Mutex, RwLock, broadcast, mpsc, oneshot, watch};
use tracing_subscriber::{EnvFilter, Registry, reload};
use uuid::Uuid;

const ACTIVE_SESSION_SNAPSHOT_TTL: Duration = Duration::from_secs(5);
const SESSION_CAPABILITY_CACHE_LIMIT: usize = 4096;
const PLAYBACK_ACTIVITY_CACHE_LIMIT: usize = 16_384;

/// A small, bounded set of image decode lanes with newest-first dispatch per
/// user and round-robin fairness between users. This keeps a fast scroll
/// responsive without permitting one client to starve everyone else's artwork
/// requests or allowing an unbounded number of full-size decodes in memory.
struct ImageRenderScheduler {
    queue: StdMutex<ImageRenderQueue>,
}

struct ImageRenderQueue {
    active: usize,
    max_concurrent: usize,
    pending: HashMap<Uuid, VecDeque<oneshot::Sender<ImageRenderPermit>>>,
    users: VecDeque<Uuid>,
}

impl ImageRenderQueue {
    fn new(max_concurrent: usize) -> Self {
        Self {
            active: 0,
            max_concurrent: max_concurrent.clamp(1, MAX_IMAGE_RENDER_CONCURRENCY),
            pending: HashMap::new(),
            users: VecDeque::new(),
        }
    }
}

pub(crate) struct ImageRenderPermit {
    scheduler: Arc<ImageRenderScheduler>,
    armed: bool,
}

impl Drop for ImageRenderPermit {
    fn drop(&mut self) {
        if self.armed {
            self.scheduler.release();
        }
    }
}

impl ImageRenderScheduler {
    fn new(max_concurrent: usize) -> Self {
        Self {
            queue: StdMutex::new(ImageRenderQueue::new(max_concurrent)),
        }
    }

    fn set_max_concurrent(self: &Arc<Self>, limit: usize) {
        let clamped = limit.clamp(1, MAX_IMAGE_RENDER_CONCURRENCY);
        let mut to_grant = Vec::new();
        {
            let mut queue = self
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.max_concurrent = clamped;
            while queue.active < queue.max_concurrent {
                let Some(sender) = Self::pop_next_waiter(&mut queue) else {
                    break;
                };
                queue.active += 1;
                to_grant.push(sender);
            }
        }
        for sender in to_grant {
            let permit = ImageRenderPermit {
                scheduler: Arc::clone(self),
                armed: true,
            };
            if let Err(mut returned_permit) = sender.send(permit) {
                returned_permit.armed = false;
                self.release();
            }
        }
    }

    fn pop_next_waiter(queue: &mut ImageRenderQueue) -> Option<oneshot::Sender<ImageRenderPermit>> {
        while let Some(user_id) = queue.users.pop_front() {
            let Some(pending) = queue.pending.get_mut(&user_id) else {
                continue;
            };
            // Latest request wins for this user; users themselves take turns
            // through the outer deque.
            let sender = pending.pop_back();
            if pending.is_empty() {
                queue.pending.remove(&user_id);
            } else {
                queue.users.push_back(user_id);
            }
            if let Some(sender) = sender
                && !sender.is_closed()
            {
                return Some(sender);
            }
        }
        None
    }

    async fn acquire(self: &Arc<Self>, user_id: Uuid) -> AppResult<ImageRenderPermit> {
        let receiver = {
            let mut queue = self
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if queue.active < queue.max_concurrent {
                queue.active += 1;
                None
            } else {
                let pending = queue.pending.entry(user_id).or_default();
                if pending.len() >= 16 {
                    pending.retain(|sender| !sender.is_closed());
                }
                let (sender, receiver) = oneshot::channel();
                let was_empty = pending.is_empty();
                pending.push_back(sender);
                if was_empty && !queue.users.contains(&user_id) {
                    queue.users.push_back(user_id);
                }
                Some(receiver)
            }
        };
        if let Some(receiver) = receiver {
            // Ownership of the active slot is transferred inside the oneshot
            // channel as an armed `ImageRenderPermit`. If this future is
            // cancelled after `send` and before `acquire` polls again, dropping
            // `receiver` automatically drops the queued permit and calls
            // `release()`, preventing permanent lane leaks.
            return receiver.await.map_err(|_| {
                AppError::InternalError("Image render scheduler stopped unexpectedly".into())
            });
        }
        Ok(ImageRenderPermit {
            scheduler: Arc::clone(self),
            armed: true,
        })
    }

    fn release(self: &Arc<Self>) {
        loop {
            let next = {
                let mut queue = self
                    .queue
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                // If `max_concurrent` was shrunk live below `active`, release
                // this lane without handing it to a waiter until active count
                // drops back under the new limit.
                if queue.active > queue.max_concurrent {
                    queue.active = queue.active.saturating_sub(1);
                    return;
                }
                match Self::pop_next_waiter(&mut queue) {
                    Some(sender) => sender,
                    None => {
                        queue.active = queue.active.saturating_sub(1);
                        return;
                    }
                }
            };

            let permit = ImageRenderPermit {
                scheduler: Arc::clone(self),
                armed: true,
            };
            match next.send(permit) {
                Ok(()) => return,
                Err(mut returned_permit) => {
                    // The waiter disconnected in the narrow window after
                    // `is_closed()`. Disarm before dropping so `Arc` refcount
                    // is released cleanly without recursive `release()`, then
                    // continue trying the next queued waiter.
                    returned_permit.armed = false;
                }
            }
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

/// One publisher per server, independent of unrelated administrator events.
/// A capacity of one keeps only the latest complete list for slow subscribers.
pub(crate) struct SessionUpdates {
    changes: watch::Sender<u64>,
    pub(crate) messages: broadcast::Sender<String>,
    running: StdMutex<bool>,
}

impl Default for SessionUpdates {
    fn default() -> Self {
        Self {
            changes: watch::channel(0).0,
            messages: broadcast::channel(1).0,
            running: StdMutex::new(false),
        }
    }
}

impl SessionUpdates {
    fn invalidate(&self) {
        self.changes.send_modify(|generation| {
            *generation = generation.wrapping_add(1);
        });
    }

    /// Serialize startup and retirement to avoid losing a subscriber while
    /// the last worker is exiting. Only the first subscriber starts a worker.
    pub(crate) fn subscribe(&self) -> (broadcast::Receiver<String>, Option<watch::Receiver<u64>>) {
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        let receiver = self.messages.subscribe();
        if *running {
            self.changes.send_modify(|_| {}); // Request an initial snapshot.
            (receiver, None)
        } else {
            *running = true;
            (receiver, Some(self.changes.subscribe()))
        }
    }

    pub(crate) fn retire_if_idle(&self) -> bool {
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        if self.messages.receiver_count() != 0 {
            return false;
        }
        *running = false;
        true
    }
}

#[derive(Default)]
struct ActiveSessionSnapshot {
    generation: u64,
    refreshed_at: Option<Instant>,
    sessions: Vec<emby_db::models::SessionRow>,
}

impl ActiveSessionSnapshot {
    fn is_current(&self, generation: u64) -> bool {
        self.generation == generation
            && self
                .refreshed_at
                .is_some_and(|at| at.elapsed() < ACTIVE_SESSION_SNAPSHOT_TTL)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PlaybackRuntimeSnapshot {
    pub(crate) item_id: i64,
    pub(crate) resolved_item_id: i64,
    pub(crate) library_id: Option<i64>,
    pub(crate) run_time_ticks: Option<i64>,
    pub(crate) item_path: Option<String>,
    pub(crate) scrobble_completion_sent: bool,
}

#[derive(Debug, Clone)]
struct PlaybackRuntimeCacheEntry {
    item_id: i64,
    resolved_item_id: i64,
    library_id: Option<i64>,
    media_source_id: Option<String>,
    play_session_id: Option<String>,
    run_time_ticks: Option<i64>,
    item_path: Option<String>,
    scrobble_completion_sent: bool,
    cached_at: Instant,
}

impl PlaybackRuntimeCacheEntry {
    fn snapshot(&self) -> PlaybackRuntimeSnapshot {
        PlaybackRuntimeSnapshot {
            item_id: self.item_id,
            resolved_item_id: self.resolved_item_id,
            library_id: self.library_id,
            run_time_ticks: self.run_time_ticks,
            item_path: self.item_path.clone(),
            scrobble_completion_sent: self.scrobble_completion_sent,
        }
    }
}

struct CachedHttpClient {
    proxy: Option<String>,
    client: reqwest::Client,
}

#[derive(Debug)]
pub(crate) enum ProxyClientBuildError {
    InvalidProxy(String),
    Build(String),
}

impl From<ProxyClientBuildError> for AppError {
    fn from(error: ProxyClientBuildError) -> Self {
        match error {
            ProxyClientBuildError::InvalidProxy(msg) => AppError::ValidationError(msg),
            ProxyClientBuildError::Build(msg) => AppError::InternalError(msg),
        }
    }
}

#[derive(Default)]
pub(crate) struct ProxyHttpClientCache {
    cached: RwLock<Option<CachedHttpClient>>,
}

impl ProxyHttpClientCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) async fn get_or_build(
        &self,
        state: &AppState,
        configure: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
    ) -> Result<reqwest::Client, ProxyClientBuildError> {
        let proxy = state
            .runtime_config
            .read()
            .await
            .http_proxy
            .clone()
            .filter(|p| !p.trim().is_empty());
        {
            let cached = self.cached.read().await;
            if let Some(entry) = cached.as_ref().filter(|entry| entry.proxy == proxy) {
                return Ok(entry.client.clone());
            }
        }
        let mut cached = self.cached.write().await;
        if let Some(entry) = cached.as_ref().filter(|entry| entry.proxy == proxy) {
            return Ok(entry.client.clone());
        }
        let mut builder = configure(reqwest::Client::builder());
        if let Some(proxy_url) = proxy.as_deref() {
            let proxy_cfg = reqwest::Proxy::all(proxy_url).map_err(|error| {
                ProxyClientBuildError::InvalidProxy(format!("Invalid proxy URL: {error}"))
            })?;
            builder = builder.proxy(proxy_cfg);
        }
        let client = builder.build().map_err(|error| {
            ProxyClientBuildError::Build(format!("Failed to build HTTP client: {error}"))
        })?;
        *cached = Some(CachedHttpClient {
            proxy,
            client: client.clone(),
        });
        Ok(client)
    }
}

/// Atomically unregisters a WebSocket connection only if it is still the active
/// connection for `session_id`, even when the connection task is aborted.
/// Deliberately does NOT hold a `broadcast::Sender` clone so external eviction
/// from `state.ws_connections` immediately closes the session receiver.
pub(crate) struct WsConnectionGuard {
    state: ApiState,
    session_id: String,
    connection_id: u64,
}

impl WsConnectionGuard {
    pub(crate) fn new(state: ApiState, session_id: String, connection_id: u64) -> Self {
        Self {
            state,
            session_id,
            connection_id,
        }
    }
}

impl Drop for WsConnectionGuard {
    fn drop(&mut self) {
        self.state
            .unregister_ws_connection(&self.session_id, self.connection_id);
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

/// Process action requested by an authenticated system-management endpoint.
///
/// The API layer only asks for an action. The server binary owns the actual
/// signal handling and, on Unix, process replacement for a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ServerControl {
    #[default]
    None,
    Shutdown,
    Restart,
}

/// A full library scan requested by an API operation that must not detach
/// from its HTTP lifecycle. The server binary owns the scanner, while the API
/// awaits this completion channel before importing source metadata.
#[derive(Debug)]
pub struct LibraryScanRequest {
    pub library_id: i64,
    pub skip_enrichment: bool,
    pub completion: oneshot::Sender<Result<(), String>>,
}

/// Progress for the administrator-triggered full backup or restore operation.
/// Both operations are deliberately serialized: a database dump must describe
/// one coherent server state, and a restore must not race a new backup.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
#[derive(Default)]
pub struct BackupStatus {
    pub running: bool,
    pub operation: Option<String>,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub completed_at: Option<chrono::DateTime<chrono::Utc>>,
    pub backup_name: Option<String>,
    pub message: Option<String>,
}

type ActiveMigrationCancel = Arc<StdMutex<Option<(Uuid, watch::Sender<bool>)>>>;

/// Tracks the cooperative cancellation channel for the single active Emby
/// migration job. Registering a job returns an RAII guard that automatically
/// clears the entry when the worker exits or panics.
#[derive(Default)]
pub(crate) struct EmbyMigrationCancelRegistry {
    active: ActiveMigrationCancel,
}

pub(crate) struct EmbyMigrationCancelGuard {
    active: ActiveMigrationCancel,
    job_id: Uuid,
}

impl Drop for EmbyMigrationCancelGuard {
    fn drop(&mut self) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if active.as_ref().is_some_and(|(id, _)| *id == self.job_id) {
            *active = None;
        }
    }
}

impl EmbyMigrationCancelRegistry {
    pub(crate) fn register(
        &self,
        job_id: Uuid,
    ) -> (watch::Receiver<bool>, EmbyMigrationCancelGuard) {
        let (tx, rx) = watch::channel(false);
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *active = Some((job_id, tx));
        (
            rx,
            EmbyMigrationCancelGuard {
                active: Arc::clone(&self.active),
                job_id,
            },
        )
    }

    pub(crate) fn cancel(&self, job_id: Uuid) -> bool {
        let active = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((active_id, tx)) = active.as_ref()
            && *active_id == job_id
        {
            tx.send_replace(true);
            return true;
        }
        false
    }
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
    /// Optional bridge to the server-owned, serialized library scanner.
    /// Embedded/test routers can omit it and receive a clear validation error
    /// from operations that require a synchronous scan.
    library_scan_tx: Option<mpsc::Sender<LibraryScanRequest>>,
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
    remote_image_download_pending: Arc<InflightClaimSet<String>>,
    /// Collapses cache misses for the same rendered artwork variant.
    rendered_image_locks: Arc<KeyedAsyncLocks<String>>,
    /// Collapses concurrent expensive shared media-read cache misses, such as
    /// the title-prefix index built during a burst of client logins.
    media_read_cache_locks: Arc<KeyedAsyncLocks<String>>,
    /// Collapses concurrent extraction requests for the same cached subtitle
    /// or attachment. This avoids launching multiple FFmpeg processes for a
    /// single cache miss.
    media_extraction_locks: Arc<KeyedAsyncLocks<String>>,
    /// Coalesces repeated admin requests to download the same artwork before
    /// they race to overwrite one image row and cache file.
    remote_image_download_locks: Arc<KeyedAsyncLocks<String>>,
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
    session_capabilities: Arc<DashMap<String, Value>>,
    /// Bounded per-session cache of the active item's runtime ticks so high-
    /// frequency playback heartbeats do not re-query PostgreSQL for duration.
    playback_runtimes: Arc<DashMap<String, PlaybackRuntimeCacheEntry>>,
    /// Gives newly visible artwork priority within one user's scrolling burst
    /// while preserving a small bounded set of decode lanes for the whole
    /// server.
    image_render_scheduler: Arc<ImageRenderScheduler>,
    /// Remote artwork is an administrative/background path. Bound network
    /// reads and cache writes so a bulk metadata action cannot crowd out
    /// playback-facing work or create an unbounded upstream burst.
    remote_image_download_semaphore: Arc<tokio::sync::Semaphore>,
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
    /// Reuses the connection pool for remote artwork and rebuilds it only
    /// when an administrator changes the configured HTTP proxy.
    image_http_client: Arc<ProxyHttpClientCache>,
    /// FFmpeg's encoder inventory is fixed for the lifetime of the container.
    /// Cache it after the first administrator opens the encoding page instead
    /// of spawning FFmpeg for each codec definition request.
    pub(crate) video_codec_info: Arc<tokio::sync::OnceCell<Vec<Value>>>,
    /// A complete Emby migration can scan many files and download many cached
    /// images. Only one request may perform that work at a time.
    emby_migration_semaphore: Arc<tokio::sync::Semaphore>,
    emby_migration_cancel: Arc<EmbyMigrationCancelRegistry>,
    /// Full archive generation and recovery are filesystem and database-wide
    /// operations and therefore run one at a time.
    pub(crate) backup_operation: Arc<StdMutex<BackupStatus>>,
}

impl ApiState {
    pub fn new(inner: AppState, transcode_manager: Arc<TranscodeManager>) -> Self {
        Self {
            inner,
            transcode_manager,
            strm_relay: StrmRelayHandler::new(),
            clouddrive: CloudDriveService::new(CloudDriveConfig::default()),
            webhooks: Arc::new(crate::webhooks::WebhookService::new()),
            scrobble: Arc::new(crate::scrobble::ScrobbleState::new()),
            playback_reporting: Arc::new(
                crate::playback_reporting::PlaybackReportingState::default(),
            ),
            server_control_tx: None,
            log_filter: None,
            library_scan_tx: None,
            active_session_snapshot: Arc::new(Mutex::new(ActiveSessionSnapshot::default())),
            session_updates: Arc::default(),
            media_info_probe_locks: Arc::new(KeyedAsyncLocks::default()),
            media_info_probe_pending: Arc::new(InflightClaimSet::new()),
            metadata_refresh_pending: Arc::new(InflightClaimSet::new()),
            remote_image_download_pending: Arc::new(InflightClaimSet::new()),
            rendered_image_locks: Arc::new(KeyedAsyncLocks::default()),
            media_read_cache_locks: Arc::new(KeyedAsyncLocks::default()),
            media_extraction_locks: Arc::new(KeyedAsyncLocks::default()),
            remote_image_download_locks: Arc::new(KeyedAsyncLocks::default()),
            playback_lifecycle_locks: Arc::new(KeyedAsyncLocks::default()),
            session_runtime_locks: Arc::new(KeyedAsyncLocks::default()),
            session_capabilities: Arc::new(DashMap::new()),
            playback_runtimes: Arc::new(DashMap::new()),
            image_render_scheduler: Arc::new(ImageRenderScheduler::new(
                default_image_render_concurrency(),
            )),
            remote_image_download_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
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
            image_http_client: Arc::new(ProxyHttpClientCache::new()),
            video_codec_info: Arc::new(tokio::sync::OnceCell::new()),
            emby_migration_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            emby_migration_cancel: Arc::new(EmbyMigrationCancelRegistry::default()),
            backup_operation: Arc::new(StdMutex::new(BackupStatus::default())),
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

    pub fn with_library_scan_sender(mut self, tx: mpsc::Sender<LibraryScanRequest>) -> Self {
        self.library_scan_tx = Some(tx);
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

    pub(crate) fn register_emby_migration_cancel(
        &self,
        job_id: Uuid,
    ) -> (watch::Receiver<bool>, EmbyMigrationCancelGuard) {
        self.emby_migration_cancel.register(job_id)
    }

    pub(crate) fn cancel_emby_migration(&self, job_id: Uuid) -> bool {
        self.emby_migration_cancel.cancel(job_id)
    }

    pub async fn scan_library_and_wait(&self, library_id: i64) -> AppResult<()> {
        let Some(tx) = &self.library_scan_tx else {
            return Err(AppError::ServiceUnavailable(
                "同步媒体库扫描服务暂不可用".into(),
            ));
        };
        let (completion, receiver) = oneshot::channel();
        tx.send(LibraryScanRequest {
            library_id,
            skip_enrichment: true,
            completion,
        })
        .await
        .map_err(|_| AppError::ServiceUnavailable("媒体库扫描工作线程暂不可用".into()))?;
        receiver
            .await
            .map_err(|_| AppError::ServiceUnavailable("媒体库扫描工作线程已停止".into()))?
            .map_err(AppError::InternalError)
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

    pub(crate) fn invalidate_active_sessions_snapshot(&self) {
        // Advance the generation before waking the publisher. A query already
        // in flight can only populate the old generation, never the new one.
        self.session_updates.invalidate();
    }

    pub async fn active_sessions_snapshot(&self) -> AppResult<Vec<emby_db::models::SessionRow>> {
        let mut snapshot = self.active_session_snapshot.lock().await;
        let generation = *self.session_updates.changes.borrow();
        if snapshot.is_current(generation) {
            return Ok(snapshot.sessions.clone());
        }

        let sessions = emby_db::repo::sessions::get_active(&self.db).await?;
        snapshot.sessions = sessions.clone();
        snapshot.generation = generation;
        snapshot.refreshed_at = Some(Instant::now());
        Ok(sessions)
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

    pub(crate) fn try_claim_remote_image_download(
        &self,
        key: String,
    ) -> Option<InflightGuard<String>> {
        self.remote_image_download_pending.try_claim(key)
    }

    pub(crate) fn rendered_image_lock(&self, cache_key: String) -> Arc<Mutex<()>> {
        self.rendered_image_locks.lock_for(cache_key)
    }

    pub(crate) fn media_read_cache_lock(&self, cache_key: String) -> Arc<Mutex<()>> {
        self.media_read_cache_locks.lock_for(cache_key)
    }

    pub(crate) async fn get_or_compute_media_read_json<F, Fut>(
        &self,
        cache_key: &str,
        ttl: Duration,
        compute: F,
    ) -> AppResult<Value>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = AppResult<Value>>,
    {
        if let Some(value) = self.cached_media_read_json(cache_key).await {
            return Ok(value);
        }
        let cache_lock = self.media_read_cache_lock(cache_key.to_owned());
        let _guard = cache_lock.lock().await;
        if let Some(value) = self.cached_media_read_json(cache_key).await {
            return Ok(value);
        }
        let value = compute().await?;
        self.cache_media_read_json(cache_key, &value, ttl).await;
        Ok(value)
    }

    pub(crate) async fn get_or_compute_user_media_read_json<F, Fut>(
        &self,
        user_id: Uuid,
        cache_key: &str,
        ttl: Duration,
        compute: F,
    ) -> AppResult<Value>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = AppResult<Value>>,
    {
        if let Some(value) = self.cached_user_media_read_json(user_id, cache_key).await {
            return Ok(value);
        }
        let cache_lock = self.media_read_cache_lock(cache_key.to_owned());
        let _guard = cache_lock.lock().await;
        if let Some(value) = self.cached_user_media_read_json(user_id, cache_key).await {
            return Ok(value);
        }
        let value = compute().await?;
        self.cache_user_media_read_json(user_id, cache_key, &value, ttl)
            .await;
        Ok(value)
    }

    pub(crate) fn media_extraction_lock(&self, cache_key: String) -> Arc<Mutex<()>> {
        self.media_extraction_locks.lock_for(cache_key)
    }

    pub(crate) fn remote_image_download_lock(&self, cache_key: String) -> Arc<Mutex<()>> {
        self.remote_image_download_locks.lock_for(cache_key)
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

    pub(crate) fn playback_lifecycle_lock(&self, session_id: &str) -> Arc<Mutex<()>> {
        self.playback_lifecycle_locks
            .lock_for(session_id.to_string())
    }

    pub(crate) fn session_runtime_lock(&self, session_id: &str) -> Arc<Mutex<()>> {
        self.session_runtime_locks.lock_for(session_id.to_string())
    }

    pub(crate) fn cached_session_capabilities(&self, session_id: &str) -> Option<Value> {
        self.session_capabilities
            .get(session_id)
            .map(|entry| entry.value().clone())
    }

    pub(crate) fn cache_session_capabilities(&self, session_id: &str, capabilities: Value) {
        // Session rows are retained for history, but this is only a hot
        // playback cache. Bound it so a long-running server does not retain
        // capability JSON for every historical device indefinitely.
        if !self.session_capabilities.contains_key(session_id)
            && self.session_capabilities.len() >= SESSION_CAPABILITY_CACHE_LIMIT
        {
            self.session_capabilities.clear();
        }
        self.session_capabilities
            .insert(session_id.to_string(), capabilities);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn cache_playback_runtime(
        &self,
        session_id: &str,
        item_id: i64,
        resolved_item_id: i64,
        library_id: Option<i64>,
        media_source_id: Option<String>,
        play_session_id: Option<String>,
        run_time_ticks: Option<i64>,
        item_path: Option<String>,
    ) {
        if !self.playback_runtimes.contains_key(session_id)
            && self.playback_runtimes.len() >= PLAYBACK_ACTIVITY_CACHE_LIMIT
            && let Some(oldest) = self
                .playback_runtimes
                .iter()
                .min_by_key(|entry| entry.value().cached_at)
                .map(|entry| entry.key().clone())
        {
            self.playback_runtimes.remove(&oldest);
        }
        self.playback_runtimes.insert(
            session_id.to_string(),
            PlaybackRuntimeCacheEntry {
                item_id,
                resolved_item_id,
                library_id,
                media_source_id,
                play_session_id: play_session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string),
                run_time_ticks,
                item_path,
                scrobble_completion_sent: false,
                cached_at: Instant::now(),
            },
        );
    }

    /// Marks scrobble completion as emitted for this session's current item.
    /// Returns `true` on the first `false -> true` transition (so a subsequent
    /// `/Stopped` report for the same item does not emit a duplicate stop).
    pub(crate) fn mark_playback_scrobble_completed(&self, session_id: &str, item_id: i64) -> bool {
        if let Some(mut entry) = self.playback_runtimes.get_mut(session_id)
            && entry.item_id == item_id
        {
            if entry.scrobble_completion_sent {
                return false;
            }
            entry.scrobble_completion_sent = true;
            return true;
        }
        true
    }

    pub(crate) fn is_playback_scrobble_completed(&self, session_id: &str, item_id: i64) -> bool {
        self.playback_runtimes
            .get(session_id)
            .is_some_and(|entry| entry.item_id == item_id && entry.scrobble_completion_sent)
    }

    pub(crate) fn cached_playback_runtime(
        &self,
        session_id: &str,
        item_id: i64,
        media_source_id: Option<&str>,
    ) -> Option<PlaybackRuntimeSnapshot> {
        self.playback_runtimes
            .get(session_id)
            .filter(|entry| {
                entry.item_id == item_id
                    && media_source_id
                        .filter(|s| !s.trim().is_empty())
                        .is_none_or(|requested| entry.media_source_id.as_deref() == Some(requested))
            })
            .map(|entry| entry.snapshot())
    }

    pub(crate) fn cached_session_playback_runtime(
        &self,
        session_id: &str,
    ) -> Option<PlaybackRuntimeSnapshot> {
        self.playback_runtimes
            .get(session_id)
            .map(|entry| entry.snapshot())
    }

    /// One-way binds a late-arriving `play_session_id` onto an active cached
    /// playback runtime when `Start` omitted `PlaySessionId`.
    pub(crate) fn bind_playback_runtime_play_session_id(
        &self,
        session_id: &str,
        item_id: i64,
        play_session_id: Option<&str>,
    ) {
        let Some(ps_id) = play_session_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        if let Some(mut entry) = self.playback_runtimes.get_mut(session_id)
            && entry.item_id == item_id
            && entry.play_session_id.is_none()
        {
            entry.play_session_id = Some(ps_id.to_string());
        }
    }

    /// Atomically removes and returns the cached playback runtime only when it
    /// matches the stopping `item_id` (when provided) and `play_session_id`
    /// (when both cached and incoming are present). Returns `(matched, snapshot)`
    /// so a delayed Stop for an older item or play session cannot clear a newly
    /// started playback on the same session.
    pub(crate) fn clear_playback_runtime_if_matches(
        &self,
        session_id: &str,
        item_id: Option<i64>,
        play_session_id: Option<&str>,
    ) -> (bool, Option<PlaybackRuntimeSnapshot>) {
        let incoming_ps = play_session_id.map(str::trim).filter(|s| !s.is_empty());
        let mut existed = false;
        let removed = self.playback_runtimes.remove_if(session_id, |_, entry| {
            existed = true;
            let item_ok = item_id.is_none_or(|id| entry.item_id == id);
            let ps_ok = match (entry.play_session_id.as_deref(), incoming_ps) {
                (Some(cur), Some(inc)) => cur == inc,
                _ => true,
            };
            item_ok && ps_ok
        });
        match removed {
            Some((_, entry)) => (true, Some(entry.snapshot())),
            None => (!existed, None),
        }
    }

    pub(crate) async fn acquire_image_render_permit(&self) -> AppResult<ImageRenderPermit> {
        self.image_render_scheduler.acquire(Uuid::nil()).await
    }

    pub(crate) async fn acquire_image_render_permit_for_user(
        &self,
        user_id: Uuid,
    ) -> AppResult<ImageRenderPermit> {
        self.image_render_scheduler.acquire(user_id).await
    }

    pub(crate) async fn acquire_remote_image_download_permit(
        &self,
    ) -> AppResult<tokio::sync::SemaphorePermit<'_>> {
        self.remote_image_download_semaphore
            .acquire()
            .await
            .map_err(|_| AppError::ServiceUnavailable("远程图片下载并发队列暂不可用".into()))
    }

    pub(crate) async fn acquire_media_extraction_permit(
        &self,
    ) -> AppResult<tokio::sync::SemaphorePermit<'_>> {
        self.media_extraction_semaphore
            .acquire()
            .await
            .map_err(|_| AppError::ServiceUnavailable("媒体提取并发队列暂不可用".into()))
    }

    pub fn set_image_render_concurrency(&self, limit: usize) {
        self.image_render_scheduler
            .set_max_concurrent(limit.clamp(1, MAX_IMAGE_RENDER_CONCURRENCY));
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

    pub(crate) async fn image_http_client(&self) -> AppResult<reqwest::Client> {
        // Redirects are followed by the image route only after every target
        // has passed the same SSRF checks as the original URL.
        self.image_http_client
            .get_or_build(&self.inner, |builder| {
                builder
                    .timeout(Duration::from_secs(60))
                    .redirect(reqwest::redirect::Policy::none())
            })
            .await
            .map_err(Into::into)
    }
}

impl std::ops::Deref for ApiState {
    type Target = AppState;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::{ImageRenderScheduler, KeyedAsyncLocks, normalize_log_level};
    use std::sync::Arc;
    use tokio::sync::{mpsc, oneshot};
    use uuid::Uuid;

    #[test]
    fn session_events_coalesce_and_only_one_publisher_owns_refreshes() {
        let updates = super::SessionUpdates::default();
        updates.invalidate();
        let (first, worker) = updates.subscribe();
        let mut changes = worker.unwrap();
        let snapshot = super::ActiveSessionSnapshot {
            generation: 1,
            refreshed_at: Some(std::time::Instant::now()),
            ..Default::default()
        };
        assert!(snapshot.is_current(*changes.borrow()));
        let (second, duplicate) = updates.subscribe();
        assert!(duplicate.is_none());
        for _ in 0..100 {
            updates.invalidate();
        }
        assert!(changes.has_changed().unwrap());
        assert!(!snapshot.is_current(*changes.borrow()));
        assert_eq!(*changes.borrow_and_update(), 101);
        assert!(!changes.has_changed().unwrap());
        drop(first);
        assert!(!updates.retire_if_idle());
        drop(second);
        assert!(updates.retire_if_idle());
        assert!(updates.subscribe().1.is_some());
    }

    #[test]
    fn normalizes_supported_log_levels() {
        assert_eq!(normalize_log_level("debug"), Ok("debug"));
        assert_eq!(normalize_log_level(" WARNING "), Ok("warn"));
        assert!(normalize_log_level("verbose").is_err());
    }

    #[tokio::test]
    async fn media_info_probe_locks_are_shared_and_released() {
        let locks = KeyedAsyncLocks::default();
        let item_id = Uuid::new_v4();
        let first = locks.lock_for(item_id.to_string());
        let second = locks.lock_for(item_id.to_string());
        assert!(Arc::ptr_eq(&first, &second));

        drop(first);
        drop(second);
        let replacement = locks.lock_for(item_id.to_string());
        assert_eq!(Arc::strong_count(&replacement), 1);
    }

    #[tokio::test]
    async fn keyed_locks_serialize_same_cache_miss() {
        let locks = Arc::new(KeyedAsyncLocks::<String>::default());
        let first = locks.lock_for("poster-variant".into());
        let first_guard = first.lock().await;
        let second = locks.lock_for("poster-variant".into());
        let (entered_tx, mut entered_rx) = oneshot::channel();
        tokio::spawn(async move {
            let _second_guard = second.lock().await;
            let _ = entered_tx.send(());
        });
        tokio::task::yield_now().await;
        assert!(entered_rx.try_recv().is_err());

        drop(first_guard);
        assert!(entered_rx.await.is_ok());
    }

    #[tokio::test]
    async fn image_render_scheduler_prefers_latest_request_without_starving_other_users() {
        let scheduler = Arc::new(ImageRenderScheduler::new(1));
        let first_user = Uuid::new_v4();
        let second_user = Uuid::new_v4();
        let active = scheduler.acquire(first_user).await.unwrap();
        let (order_tx, mut order_rx) = mpsc::unbounded_channel();

        for (user_id, label) in [
            (first_user, "oldest"),
            (second_user, "other-user"),
            (first_user, "latest"),
        ] {
            let scheduler = Arc::clone(&scheduler);
            let order_tx = order_tx.clone();
            tokio::spawn(async move {
                let _permit = scheduler.acquire(user_id).await.unwrap();
                let _ = order_tx.send(label);
            });
            tokio::task::yield_now().await;
        }
        drop(order_tx);
        drop(active);

        let mut order = Vec::new();
        for _ in 0..3 {
            order.push(
                tokio::time::timeout(std::time::Duration::from_secs(1), order_rx.recv())
                    .await
                    .expect("scheduler should wake a waiting request")
                    .expect("sender should remain available"),
            );
        }
        assert_eq!(order, ["latest", "other-user", "oldest"]);
    }

    #[tokio::test]
    async fn image_render_scheduler_never_discards_a_queued_request() {
        let scheduler = Arc::new(ImageRenderScheduler::new(1));
        let user_id = Uuid::new_v4();
        let active = scheduler.acquire(user_id).await.unwrap();
        let (done_tx, mut done_rx) = mpsc::unbounded_channel();

        for label in 0..17 {
            let scheduler = Arc::clone(&scheduler);
            let done_tx = done_tx.clone();
            tokio::spawn(async move {
                let _permit = scheduler.acquire(user_id).await.unwrap();
                let _ = done_tx.send(label);
            });
            tokio::task::yield_now().await;
        }
        drop(done_tx);
        drop(active);

        let mut completed = Vec::new();
        while completed.len() < 17 {
            completed.push(
                tokio::time::timeout(std::time::Duration::from_secs(1), done_rx.recv())
                    .await
                    .expect("scheduler should wake every queued request")
                    .expect("request sender should remain available"),
            );
        }
        completed.sort_unstable();
        assert_eq!(completed, (0..17).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn image_render_scheduler_allows_its_bounded_parallelism() {
        let scheduler = Arc::new(ImageRenderScheduler::new(2));
        let first = scheduler.acquire(Uuid::new_v4()).await.unwrap();
        let second = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            scheduler.acquire(Uuid::new_v4()),
        )
        .await
        .expect("second lane should be admitted immediately")
        .unwrap();

        let waiting_scheduler = Arc::clone(&scheduler);
        let (entered_tx, mut entered_rx) = oneshot::channel();
        tokio::spawn(async move {
            let _third = waiting_scheduler.acquire(Uuid::new_v4()).await.unwrap();
            let _ = entered_tx.send(());
        });
        tokio::task::yield_now().await;
        assert!(entered_rx.try_recv().is_err());

        drop(first);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), entered_rx)
                .await
                .expect("queued request should enter after a lane is released")
                .is_ok()
        );
        drop(second);
    }

    #[tokio::test]
    async fn image_render_scheduler_set_max_concurrent_wakes_waiters_live() {
        let scheduler = Arc::new(ImageRenderScheduler::new(1));
        let first = scheduler.acquire(Uuid::new_v4()).await.unwrap();

        let waiting_scheduler = Arc::clone(&scheduler);
        let (entered_tx, mut entered_rx) = oneshot::channel();
        tokio::spawn(async move {
            let _second = waiting_scheduler.acquire(Uuid::new_v4()).await.unwrap();
            let _ = entered_tx.send(());
        });
        tokio::task::yield_now().await;
        assert!(entered_rx.try_recv().is_err());

        // Raising concurrency live must immediately wake the queued waiter
        // without waiting for `first` to drop.
        scheduler.set_max_concurrent(3);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), entered_rx)
                .await
                .expect("raising max_concurrent must immediately admit queued waiter")
                .is_ok()
        );
        drop(first);
    }

    #[tokio::test]
    async fn image_render_scheduler_recovers_slot_when_granted_waiter_is_cancelled_before_polling()
    {
        let scheduler = Arc::new(ImageRenderScheduler::new(1));
        let user_id = Uuid::new_v4();

        // Hold the sole lane.
        let active = scheduler.acquire(user_id).await.unwrap();

        // Poll a queued future once so its oneshot sender is registered, then
        // never poll it again. Dropping `active` transfers the armed permit
        // into `doomed_waiter`'s oneshot channel; dropping `doomed_waiter`
        // afterwards must automatically release the lane.
        let mut doomed_waiter = Box::pin(scheduler.acquire(user_id));
        let noop_waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(noop_waker);
        assert!(doomed_waiter.as_mut().poll(&mut cx).is_pending());

        // Also register a burst of waiters that disconnect before `release()`.
        for _ in 0..32 {
            let mut cancelled = Box::pin(scheduler.acquire(user_id));
            assert!(cancelled.as_mut().poll(&mut cx).is_pending());
            drop(cancelled);
        }

        drop(active);
        // `doomed_waiter` now holds the granted permit unread inside its channel.
        drop(doomed_waiter);

        // If the slot leaked, this acquire would hang forever.
        let next = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            scheduler.acquire(user_id),
        )
        .await
        .expect("cancelled waiter must not leak the render slot")
        .unwrap();
        drop(next);

        let queue = scheduler.queue.lock().unwrap();
        assert_eq!(queue.active, 0);
        assert!(queue.pending.is_empty());
    }
}
