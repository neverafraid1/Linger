//! Shared Trakt API v2 / DuckLog HTTP client, Device Code OAuth manager,
//! single-flight token refresh, and atomic per-account rate limiter.

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use dashmap::DashMap;
use emby_core::{concurrency::KeyedAsyncLocks, error::AppError, state::AppState};
use emby_db::models::UserScrobbleAccountRow;
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, RwLock, Semaphore, watch};
use tracing::{debug, warn};
use uuid::Uuid;

use crate::scrobble::provider::{
    ExternalMediaIds, ScrobbleProvider, ScrobbleRuntimeOverrides, parse_remote_ids,
};

const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_CONCURRENT_HTTP: usize = 4;
const DEFAULT_WRITE_SPACING: Duration = Duration::from_millis(1100);
const DEFAULT_DEVICE_CODE_SPACING: Duration = Duration::from_secs(5);
const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(5);
const TOKEN_PREEMPTIVE_REFRESH_MARGIN_SECS: i64 = 300;
const DUCKLOG_REFRESH_REPLAY_DELAY: Duration = Duration::from_secs(1);
const TRANSIENT_RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(600), Duration::from_secs(2)];
const DEVICE_CODE_REUSE_WINDOW: Duration = Duration::from_secs(5);
const MAX_SYNC_PAGES: u32 = 500;
pub const SYNC_PAGE_LIMIT: u32 = 100;

#[derive(Debug)]
pub enum ScrobbleClientError {
    NotConfigured(ScrobbleProvider),
    AccountDisconnected,
    ReauthRequired(String),
    RateLimited {
        retry_after: Duration,
    },
    FavoritesLimitExceeded,
    Cancelled,
    Unsupported(String),
    IncompleteSnapshot(String),
    Upstream {
        status: Option<u16>,
        message: String,
    },
    Database(AppError),
}

impl std::fmt::Display for ScrobbleClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConfigured(provider) => {
                write!(f, "当前构建未内置 {} 客户端凭据", provider.display_name())
            }
            Self::AccountDisconnected => f.write_str("账号未连接或已断开"),
            Self::ReauthRequired(msg) => write!(f, "授权已失效，请重新连接（{msg}）"),
            Self::RateLimited { retry_after } => {
                write!(
                    f,
                    "触发上游 API 限流，需等待 {} 秒",
                    retry_after.as_secs().max(1)
                )
            }
            Self::FavoritesLimitExceeded => f.write_str("收藏数量已达上游上限（100 部）"),
            Self::Cancelled => f.write_str("同步任务已取消"),
            Self::Unsupported(msg) => write!(f, "当前平台不支持该接口: {msg}"),
            Self::IncompleteSnapshot(msg) => write!(f, "远端同步快照不完整: {msg}"),
            Self::Upstream {
                status: Some(code),
                message,
            } => write!(f, "上游服务返回 HTTP {code}: {message}"),
            Self::Upstream {
                status: None,
                message,
            } => write!(f, "上游网络请求失败: {message}"),
            Self::Database(err) => write!(f, "数据库错误: {err}"),
        }
    }
}

impl From<AppError> for ScrobbleClientError {
    fn from(value: AppError) -> Self {
        Self::Database(value)
    }
}

impl ScrobbleClientError {
    /// Converts an upstream / client error into a safe API error that NEVER
    /// leaks an upstream HTTP 401 back to the browser (which would clear the
    /// user's Linlang login session in `admin-ui/src/api.ts`).
    pub fn into_api_error(self) -> AppError {
        match self {
            Self::NotConfigured(provider) => AppError::PlainText {
                status: StatusCode::SERVICE_UNAVAILABLE,
                message: format!(
                    "当前构建未内置 {} 客户端凭据（请使用官方发布镜像或在编译期配置 CI Secrets）",
                    provider.display_name()
                ),
            },
            Self::AccountDisconnected => {
                AppError::NotFound("Scrobble account is not connected".into())
            }
            Self::ReauthRequired(msg) => AppError::PlainText {
                status: StatusCode::CONFLICT,
                message: format!("授权已失效，请重新连接: {msg}"),
            },
            Self::RateLimited { retry_after } => AppError::PlainText {
                status: StatusCode::TOO_MANY_REQUESTS,
                message: format!(
                    "上游 API 触发限流，请 {} 秒后再试",
                    retry_after.as_secs().max(1)
                ),
            },
            Self::FavoritesLimitExceeded => AppError::PlainText {
                status: StatusCode::CONFLICT,
                message: "收藏数量已达上游上限（100 部）".into(),
            },
            Self::Cancelled => AppError::PlainText {
                status: StatusCode::CONFLICT,
                message: "同步任务已取消".into(),
            },
            Self::Unsupported(msg) => AppError::ValidationError(msg),
            Self::IncompleteSnapshot(msg) => AppError::PlainText {
                status: StatusCode::BAD_GATEWAY,
                message: format!("远端同步快照不完整: {msg}"),
            },
            Self::Upstream { status, message } => AppError::PlainText {
                status: StatusCode::BAD_GATEWAY,
                message: match status {
                    Some(code) => format!("上游服务错误 (HTTP {code}): {message}"),
                    None => format!("上游服务网络错误: {message}"),
                },
            },
            Self::Database(err) => err,
        }
    }
}

#[derive(Debug, Clone)]
struct RateLimitSlot {
    next_write_at: Instant,
    cooldown_until: Instant,
}

impl Default for RateLimitSlot {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            next_write_at: now,
            cooldown_until: now,
        }
    }
}

/// Per-account atomic rate limiter shared across real-time scrobbling, manual
/// sync, scheduled tasks, and retries.
///
/// Guarantees:
/// - Concurrent writes atomically reserve non-overlapping slots (`min_spacing`).
/// - Server `Retry-After` deadlines are NEVER truncated; if a wait exceeds the
///   caller's `max_wait` budget, the full deadline remains intact and the
///   caller fails fast instead of hitting upstream early.
pub struct KeyedRateLimiter {
    slots: DashMap<String, Arc<AsyncMutex<RateLimitSlot>>>,
    write_spacing: Duration,
    device_code_gate: AsyncMutex<Instant>,
    device_code_spacing: Duration,
}

impl KeyedRateLimiter {
    pub fn new(write_spacing: Duration, device_code_spacing: Duration) -> Self {
        Self {
            slots: DashMap::new(),
            write_spacing,
            device_code_gate: AsyncMutex::new(Instant::now()),
            device_code_spacing,
        }
    }

    fn slot(&self, key: &str) -> Arc<AsyncMutex<RateLimitSlot>> {
        Arc::clone(
            &*self
                .slots
                .entry(key.to_string())
                .or_insert_with(|| Arc::new(AsyncMutex::new(RateLimitSlot::default()))),
        )
    }

    /// Computes the rate-limit bucket key for an account. Trakt enforces rate
    /// limits per authenticated remote user, while DuckLog enforces per token.
    pub fn rate_key(
        provider: ScrobbleProvider,
        user_id: Uuid,
        remote_username: Option<&str>,
    ) -> String {
        match provider {
            ScrobbleProvider::Trakt => {
                match remote_username.map(str::trim).filter(|s| !s.is_empty()) {
                    Some(name) => format!("trakt:user:{}", name.to_ascii_lowercase()),
                    None => format!("trakt:local:{user_id}"),
                }
            }
            ScrobbleProvider::DuckLog => format!("ducklog:local:{user_id}"),
        }
    }

    /// Atomically attempts to reserve a write slot right NOW (called ONLY while
    /// holding an HTTP concurrency permit so semaphore queueing can never burst
    /// multiple writes for the same account simultaneously).
    ///
    /// Returns:
    /// - `Ok(None)`: write slot reserved immediately; caller may send now.
    /// - `Ok(Some(wait))`: caller MUST drop its HTTP permit, sleep `wait`, and retry.
    /// - `Err(RateLimited)`: required wait exceeds `deadline_budget`; full
    ///   cooldown remains intact on the limiter.
    pub async fn try_reserve_write_now(
        &self,
        key: &str,
        deadline_budget: Instant,
    ) -> Result<Option<Duration>, ScrobbleClientError> {
        let slot_mutex = self.slot(key);
        let mut slot = slot_mutex.lock().await;
        let now = Instant::now();
        let earliest = slot.next_write_at.max(slot.cooldown_until);
        if earliest > deadline_budget {
            return Err(ScrobbleClientError::RateLimited {
                retry_after: earliest.saturating_duration_since(now),
            });
        }
        if earliest > now {
            return Ok(Some(earliest.saturating_duration_since(now)));
        }
        slot.next_write_at = now + self.write_spacing;
        Ok(None)
    }

    /// Checks whether a read (`GET`) may proceed immediately under the current
    /// `429 Retry-After` cooldown.
    pub async fn check_read_cooldown_now(
        &self,
        key: &str,
        deadline_budget: Instant,
    ) -> Result<Option<Duration>, ScrobbleClientError> {
        let slot_mutex = self.slot(key);
        let slot = slot_mutex.lock().await;
        let now = Instant::now();
        if slot.cooldown_until > deadline_budget {
            return Err(ScrobbleClientError::RateLimited {
                retry_after: slot.cooldown_until.saturating_duration_since(now),
            });
        }
        if slot.cooldown_until > now {
            return Ok(Some(slot.cooldown_until.saturating_duration_since(now)));
        }
        Ok(None)
    }

    /// Waits for a write slot (`POST`/`PUT`/`DELETE`) enforcing both minimum
    /// write spacing and any active `429 Retry-After` cooldown.
    pub async fn acquire_write(
        &self,
        key: &str,
        max_wait: Duration,
        mut cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<(), ScrobbleClientError> {
        let deadline_budget = Instant::now() + max_wait;
        loop {
            if is_cancelled(cancel_rx.as_deref()) {
                return Err(ScrobbleClientError::Cancelled);
            }
            match self.try_reserve_write_now(key, deadline_budget).await? {
                None => return Ok(()),
                Some(wait) => sleep_cancellable(wait, cancel_rx.as_deref_mut()).await?,
            }
        }
    }

    /// Waits for any active `429 Retry-After` cooldown before issuing a `GET`.
    pub async fn acquire_read(
        &self,
        key: &str,
        max_wait: Duration,
        mut cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<(), ScrobbleClientError> {
        let deadline_budget = Instant::now() + max_wait;
        loop {
            if is_cancelled(cancel_rx.as_deref()) {
                return Err(ScrobbleClientError::Cancelled);
            }
            match self.check_read_cooldown_now(key, deadline_budget).await? {
                None => return Ok(()),
                Some(wait) => sleep_cancellable(wait, cancel_rx.as_deref_mut()).await?,
            }
        }
    }

    /// Records an upstream `429 Retry-After` cooldown without clamping or
    /// truncating the duration requested by the server.
    pub async fn record_retry_after(&self, key: &str, retry_after: Duration) {
        let retry_after = retry_after.max(Duration::from_secs(1));
        let slot_mutex = self.slot(key);
        let mut slot = slot_mutex.lock().await;
        let until = Instant::now() + retry_after;
        if until > slot.cooldown_until {
            slot.cooldown_until = until;
        }
        if until > slot.next_write_at {
            slot.next_write_at = until;
        }
    }

    /// Shared IP-level pacing for `/oauth/device/code` (DuckLog allows 20 burst,
    /// 1 refill per 5 seconds per IP).
    pub async fn acquire_device_code_slot(&self) {
        let target = {
            let mut next = self.device_code_gate.lock().await;
            let now = Instant::now();
            let target = (*next).max(now);
            *next = target + self.device_code_spacing;
            target
        };
        let now = Instant::now();
        if target > now {
            tokio::time::sleep(target.saturating_duration_since(now)).await;
        }
    }

    pub async fn record_device_code_retry_after(&self, retry_after: Duration) {
        let retry_after = retry_after.max(Duration::from_secs(1));
        let mut next = self.device_code_gate.lock().await;
        let until = Instant::now() + retry_after;
        if until > *next {
            *next = until;
        }
    }

    pub fn remove_user_slots(&self, user_id: Uuid) {
        let needle = user_id.to_string();
        self.slots.retain(|k, _| !k.contains(&needle));
    }
}

pub fn is_cancelled(cancel_rx: Option<&watch::Receiver<bool>>) -> bool {
    cancel_rx.is_some_and(|rx| *rx.borrow())
}

pub async fn sleep_cancellable(
    duration: Duration,
    cancel_rx: Option<&mut watch::Receiver<bool>>,
) -> Result<(), ScrobbleClientError> {
    if duration.is_zero() {
        return Ok(());
    }
    match cancel_rx {
        Some(rx) => {
            if *rx.borrow() {
                return Err(ScrobbleClientError::Cancelled);
            }
            tokio::select! {
                _ = tokio::time::sleep(duration) => Ok(()),
                changed = rx.changed() => {
                    if changed.is_ok() && *rx.borrow() {
                        Err(ScrobbleClientError::Cancelled)
                    } else {
                        Ok(())
                    }
                }
            }
        }
        None => {
            tokio::time::sleep(duration).await;
            Ok(())
        }
    }
}

struct CachedHttpClient {
    proxy: Option<String>,
    client: reqwest::Client,
}

#[derive(Debug, Clone)]
pub struct PendingDeviceFlow {
    pub device_code: String,
    pub user_code: String,
    pub verification_url: String,
    pub activate_url: String,
    pub created_at: Instant,
    pub expires_at: Instant,
    pub interval_secs: u64,
    pub next_poll_at: Instant,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct DeviceCodeStartDto {
    pub user_code: String,
    pub verification_url: String,
    pub activate_url: String,
    pub expires_in: u64,
    pub interval: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct DevicePollResultDto {
    pub status: String,
    pub interval: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UpstreamDeviceCodeResponse {
    device_code: String,
    user_code: String,
    verification_url: String,
    expires_in: u64,
    #[serde(default = "default_poll_interval")]
    interval: u64,
}

fn default_poll_interval() -> u64 {
    5
}

#[derive(Debug, Deserialize)]
struct UpstreamTokenResponse {
    access_token: String,
    refresh_token: String,
    expires_in: i64,
    #[serde(default)]
    created_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct UpstreamOAuthError {
    #[serde(default)]
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ScrobbleActionResult {
    pub action: String,
    pub duplicate: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SyncWriteCounts {
    pub added_movies: u64,
    pub added_shows: u64,
    pub added_episodes: u64,
    pub deleted_movies: u64,
    pub deleted_shows: u64,
    pub deleted_episodes: u64,
    pub not_found_movies: u64,
    pub not_found_shows: u64,
    pub not_found_episodes: u64,
}

#[derive(Debug, Clone)]
pub enum ConditionalFetch<T> {
    NotModified,
    Data {
        items: T,
        etags: Vec<(String, String)>,
    },
}

#[derive(Debug, Clone)]
pub struct RemoteWatchedMovie {
    pub ids: ExternalMediaIds,
    pub plays: i32,
    pub last_watched_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct RemoteWatchedEpisode {
    pub show_ids: ExternalMediaIds,
    pub season: i32,
    pub number: i32,
    pub plays: i32,
    pub last_watched_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct RemotePlaybackItem {
    pub is_movie: bool,
    pub ids: ExternalMediaIds,
    pub season: Option<i32>,
    pub number: Option<i32>,
    pub progress: f64,
    pub paused_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct LastActivitiesSnapshot {
    pub raw: Value,
    pub movies_watched_at: Option<String>,
    pub episodes_watched_at: Option<String>,
    pub movies_paused_at: Option<String>,
    pub episodes_paused_at: Option<String>,
}

pub struct ScrobbleClient {
    overrides: ScrobbleRuntimeOverrides,
    http_client: RwLock<Option<CachedHttpClient>>,
    http_semaphore: Arc<Semaphore>,
    pub rate_limiter: KeyedRateLimiter,
    pub account_locks: KeyedAsyncLocks<(Uuid, ScrobbleProvider)>,
    pending_flows: DashMap<(Uuid, ScrobbleProvider), PendingDeviceFlow>,
}

impl ScrobbleClient {
    pub fn new(overrides: ScrobbleRuntimeOverrides) -> Self {
        let write_spacing = overrides.write_spacing.unwrap_or(DEFAULT_WRITE_SPACING);
        let device_code_spacing = overrides
            .device_code_spacing
            .unwrap_or(DEFAULT_DEVICE_CODE_SPACING);
        Self {
            overrides,
            http_client: RwLock::new(None),
            http_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_HTTP)),
            rate_limiter: KeyedRateLimiter::new(write_spacing, device_code_spacing),
            account_locks: KeyedAsyncLocks::default(),
            pending_flows: DashMap::new(),
        }
    }

    pub fn api_base_url(&self, provider: ScrobbleProvider) -> &str {
        self.overrides.api_base_url(provider)
    }

    pub fn auth_base_url(&self, provider: ScrobbleProvider) -> &str {
        self.overrides.auth_base_url(provider)
    }

    pub fn is_configured(&self, provider: ScrobbleProvider) -> bool {
        self.overrides.client_id(provider).is_some()
    }

    fn require_client_id(&self, provider: ScrobbleProvider) -> Result<&str, ScrobbleClientError> {
        self.overrides
            .client_id(provider)
            .ok_or(ScrobbleClientError::NotConfigured(provider))
    }

    pub fn clear_pending_flow(&self, user_id: Uuid, provider: ScrobbleProvider) {
        self.pending_flows.remove(&(user_id, provider));
    }

    pub fn clear_user_memory(&self, user_id: Uuid) {
        for provider in ScrobbleProvider::ALL {
            self.pending_flows.remove(&(user_id, provider));
        }
        self.rate_limiter.remove_user_slots(user_id);
    }

    async fn http_client(&self, state: &AppState) -> Result<reqwest::Client, ScrobbleClientError> {
        let proxy = state
            .runtime_config
            .read()
            .await
            .http_proxy
            .clone()
            .filter(|p| !p.trim().is_empty());
        {
            let cached = self.http_client.read().await;
            if let Some(entry) = cached.as_ref().filter(|entry| entry.proxy == proxy) {
                return Ok(entry.client.clone());
            }
        }
        let mut cached = self.http_client.write().await;
        if let Some(entry) = cached.as_ref().filter(|entry| entry.proxy == proxy) {
            return Ok(entry.client.clone());
        }
        let user_agent = format!("Linlang/{}", emby_core::linlang_version());
        let mut builder = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .user_agent(user_agent)
            .redirect(reqwest::redirect::Policy::none());
        if let Some(proxy_url) = proxy.as_deref() {
            let proxy_cfg =
                reqwest::Proxy::all(proxy_url).map_err(|error| ScrobbleClientError::Upstream {
                    status: None,
                    message: format!("Invalid proxy URL: {error}"),
                })?;
            builder = builder.proxy(proxy_cfg);
        }
        let client = builder
            .build()
            .map_err(|error| ScrobbleClientError::Upstream {
                status: None,
                message: format!("Failed to build HTTP client: {error}"),
            })?;
        *cached = Some(CachedHttpClient {
            proxy,
            client: client.clone(),
        });
        Ok(client)
    }

    // ── Device Code OAuth Flow ───────────────────────────────────

    pub async fn start_device_flow(
        &self,
        state: &AppState,
        user_id: Uuid,
        provider: ScrobbleProvider,
    ) -> Result<DeviceCodeStartDto, ScrobbleClientError> {
        let now = Instant::now();
        if let Some(existing) = self.pending_flows.get(&(user_id, provider))
            && existing.expires_at > now
            && now.saturating_duration_since(existing.created_at) < DEVICE_CODE_REUSE_WINDOW
        {
            return Ok(DeviceCodeStartDto {
                user_code: existing.user_code.clone(),
                verification_url: existing.verification_url.clone(),
                activate_url: existing.activate_url.clone(),
                expires_in: existing.expires_at.saturating_duration_since(now).as_secs(),
                interval: existing.interval_secs,
            });
        }

        let client_id = self.require_client_id(provider)?;
        self.rate_limiter.acquire_device_code_slot().await;
        let client = self.http_client(state).await?;
        let url = format!("{}/oauth/device/code", self.auth_base_url(provider));
        let resp = {
            let _permit = self
                .http_semaphore
                .acquire()
                .await
                .map_err(|_| ScrobbleClientError::Cancelled)?;
            client
                .post(&url)
                .header("Content-Type", "application/json")
                .json(&json!({ "client_id": client_id }))
                .send()
                .await
                .map_err(|err| ScrobbleClientError::Upstream {
                    status: None,
                    message: err.without_url().to_string(),
                })?
        };

        let status = resp.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            let retry_after = parse_retry_after(resp.headers());
            self.rate_limiter
                .record_device_code_retry_after(retry_after)
                .await;
            return Err(ScrobbleClientError::RateLimited { retry_after });
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ScrobbleClientError::Upstream {
                status: Some(status.as_u16()),
                message: sanitize_error_snippet(&body),
            });
        }

        let parsed: UpstreamDeviceCodeResponse =
            resp.json()
                .await
                .map_err(|err| ScrobbleClientError::Upstream {
                    status: Some(status.as_u16()),
                    message: format!("Invalid device code response: {err}"),
                })?;
        let interval_secs = parsed.interval.max(1);
        let activate_url = provider.activate_url(&parsed.verification_url, &parsed.user_code);
        let created_at = Instant::now();
        let expires_at = created_at + Duration::from_secs(parsed.expires_in.max(60));
        let flow = PendingDeviceFlow {
            device_code: parsed.device_code,
            user_code: parsed.user_code.clone(),
            verification_url: parsed.verification_url.clone(),
            activate_url: activate_url.clone(),
            created_at,
            expires_at,
            interval_secs,
            next_poll_at: created_at + Duration::from_secs(interval_secs),
        };
        self.pending_flows.insert((user_id, provider), flow);

        Ok(DeviceCodeStartDto {
            user_code: parsed.user_code,
            verification_url: parsed.verification_url,
            activate_url,
            expires_in: parsed.expires_in,
            interval: interval_secs,
        })
    }

    pub async fn poll_device_flow(
        &self,
        state: &AppState,
        user_id: Uuid,
        provider: ScrobbleProvider,
    ) -> Result<DevicePollResultDto, ScrobbleClientError> {
        let now = Instant::now();
        // Atomically check expiry & claim the next poll window under the shard
        // write lock so concurrent polls cannot hit upstream in parallel.
        let flow = {
            let Some(mut entry) = self.pending_flows.get_mut(&(user_id, provider)) else {
                return Ok(DevicePollResultDto {
                    status: "not_found".into(),
                    interval: 5,
                    remote_username: None,
                    error: Some("设备码会话不存在，请重新发起授权".into()),
                });
            };
            if now >= entry.expires_at {
                let interval = entry.interval_secs;
                drop(entry);
                self.pending_flows.remove(&(user_id, provider));
                return Ok(DevicePollResultDto {
                    status: "expired".into(),
                    interval,
                    remote_username: None,
                    error: Some("设备码已过期，请重新获取".into()),
                });
            }
            if now < entry.next_poll_at {
                return Ok(DevicePollResultDto {
                    status: "pending".into(),
                    interval: entry.interval_secs,
                    remote_username: None,
                    error: None,
                });
            }
            entry.next_poll_at = now + Duration::from_secs(entry.interval_secs);
            entry.clone()
        };

        let client_id = self.require_client_id(provider)?;
        let client = self.http_client(state).await?;
        let url = format!("{}/oauth/device/token", self.auth_base_url(provider));
        let resp = {
            let _permit = self
                .http_semaphore
                .acquire()
                .await
                .map_err(|_| ScrobbleClientError::Cancelled)?;
            client
                .post(&url)
                .header("Content-Type", "application/json")
                .json(&json!({
                    "code": flow.device_code,
                    "client_id": client_id,
                }))
                .send()
                .await
                .map_err(|err| ScrobbleClientError::Upstream {
                    status: None,
                    message: err.without_url().to_string(),
                })?
        };

        let status = resp.status();
        let headers = resp.headers().clone();
        let body_text = resp.text().await.unwrap_or_default();

        match status {
            StatusCode::OK => {
                let token: UpstreamTokenResponse =
                    serde_json::from_str(&body_text).map_err(|err| {
                        ScrobbleClientError::Upstream {
                            status: Some(status.as_u16()),
                            message: format!("Invalid token payload: {err}"),
                        }
                    })?;
                let expires_at = compute_token_expiry(token.created_at, token.expires_in);
                let remote_username = self
                    .fetch_username_with_token(state, provider, &token.access_token)
                    .await
                    .ok()
                    .flatten();

                // Acquire the per-account mutex and re-verify that the same
                // `device_code` is still active so a concurrent Disconnect or
                // newer DeviceCode session cannot be overwritten by a stale poll.
                let lock = self.account_locks.lock_for((user_id, provider));
                let _guard = lock.lock().await;
                let still_matching = self
                    .pending_flows
                    .get(&(user_id, provider))
                    .is_some_and(|cur| cur.device_code == flow.device_code);
                if !still_matching {
                    return Ok(DevicePollResultDto {
                        status: "not_found".into(),
                        interval: flow.interval_secs,
                        remote_username: None,
                        error: Some("设备码会话已取消或被新会话替代".into()),
                    });
                }
                emby_db::repo::scrobble::upsert_tokens(
                    &state.db,
                    user_id,
                    provider.as_str(),
                    remote_username.as_deref(),
                    &token.access_token,
                    &token.refresh_token,
                    expires_at,
                )
                .await?;
                self.pending_flows
                    .remove_if(&(user_id, provider), |_, cur| {
                        cur.device_code == flow.device_code
                    });

                Ok(DevicePollResultDto {
                    status: "authorized".into(),
                    interval: flow.interval_secs,
                    remote_username,
                    error: None,
                })
            }
            StatusCode::BAD_REQUEST => {
                let err_code = serde_json::from_str::<UpstreamOAuthError>(&body_text)
                    .map(|e| e.error)
                    .unwrap_or_default();
                if err_code.is_empty() || err_code == "authorization_pending" {
                    if let Some(mut entry) = self.pending_flows.get_mut(&(user_id, provider))
                        && entry.device_code == flow.device_code
                    {
                        entry.next_poll_at =
                            Instant::now() + Duration::from_secs(entry.interval_secs);
                    }
                    Ok(DevicePollResultDto {
                        status: "pending".into(),
                        interval: flow.interval_secs,
                        remote_username: None,
                        error: None,
                    })
                } else if err_code == "expired_token" {
                    self.pending_flows.remove(&(user_id, provider));
                    Ok(DevicePollResultDto {
                        status: "expired".into(),
                        interval: flow.interval_secs,
                        remote_username: None,
                        error: Some("设备码已过期，请重新获取".into()),
                    })
                } else {
                    self.pending_flows.remove(&(user_id, provider));
                    Ok(DevicePollResultDto {
                        status: "error".into(),
                        interval: flow.interval_secs,
                        remote_username: None,
                        error: Some(format!("授权失败: {err_code}")),
                    })
                }
            }
            StatusCode::TOO_MANY_REQUESTS => {
                let retry_after = parse_retry_after(&headers).as_secs();
                let new_interval = (flow.interval_secs + 5).max(retry_after).max(5);
                if let Some(mut entry) = self.pending_flows.get_mut(&(user_id, provider)) {
                    entry.interval_secs = new_interval;
                    entry.next_poll_at = Instant::now() + Duration::from_secs(new_interval);
                }
                Ok(DevicePollResultDto {
                    status: "pending".into(),
                    interval: new_interval,
                    remote_username: None,
                    error: None,
                })
            }
            StatusCode::GONE => {
                self.pending_flows.remove(&(user_id, provider));
                Ok(DevicePollResultDto {
                    status: "expired".into(),
                    interval: flow.interval_secs,
                    remote_username: None,
                    error: Some("设备码已过期，请重新获取".into()),
                })
            }
            code if code.as_u16() == 418 => {
                self.pending_flows.remove(&(user_id, provider));
                Ok(DevicePollResultDto {
                    status: "denied".into(),
                    interval: flow.interval_secs,
                    remote_username: None,
                    error: Some("用户已拒绝授权".into()),
                })
            }
            StatusCode::NOT_FOUND | StatusCode::CONFLICT => {
                self.pending_flows.remove(&(user_id, provider));
                Ok(DevicePollResultDto {
                    status: "not_found".into(),
                    interval: flow.interval_secs,
                    remote_username: None,
                    error: Some("设备码无效或已被领取，请重新获取".into()),
                })
            }
            _ => Err(ScrobbleClientError::Upstream {
                status: Some(status.as_u16()),
                message: sanitize_error_snippet(&body_text),
            }),
        }
    }

    /// Best-effort token revocation on disconnect (errors are logged, never block disconnect).
    pub async fn revoke_token_best_effort(
        &self,
        state: &AppState,
        provider: ScrobbleProvider,
        access_token: &str,
    ) {
        let Some(client_id) = self.overrides.client_id(provider) else {
            return;
        };
        let Ok(client) = self.http_client(state).await else {
            return;
        };
        let url = format!("{}/oauth/revoke", self.auth_base_url(provider));
        let Ok(_permit) = self.http_semaphore.acquire().await else {
            return;
        };
        match client
            .post(&url)
            .header("Content-Type", "application/json")
            .json(&json!({
                "token": access_token,
                "client_id": client_id,
            }))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                debug!(provider = %provider, "Revoked remote scrobble token");
            }
            Ok(resp) => {
                warn!(
                    provider = %provider,
                    status = resp.status().as_u16(),
                    "Remote token revocation returned non-success; continuing local disconnect"
                );
            }
            Err(err) => {
                warn!(
                    provider = %provider,
                    error = %err.without_url(),
                    "Remote token revocation failed; continuing local disconnect"
                );
            }
        }
    }

    async fn fetch_username_with_token(
        &self,
        state: &AppState,
        provider: ScrobbleProvider,
        access_token: &str,
    ) -> Result<Option<String>, ScrobbleClientError> {
        let client_id = self.require_client_id(provider)?;
        let client = self.http_client(state).await?;
        let url = format!("{}/users/me?extended=full", self.api_base_url(provider));
        let _permit = self
            .http_semaphore
            .acquire()
            .await
            .map_err(|_| ScrobbleClientError::Cancelled)?;
        let resp = client
            .get(&url)
            .header("trakt-api-key", client_id)
            .header("trakt-api-version", "2")
            .header("Authorization", format!("Bearer {access_token}"))
            .send()
            .await
            .map_err(|err| ScrobbleClientError::Upstream {
                status: None,
                message: err.without_url().to_string(),
            })?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let name = body
            .get("username")
            .and_then(Value::as_str)
            .or_else(|| body.get("name").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        Ok(name)
    }

    // ── Single-Flight Token Refresh ──────────────────────────────

    /// Refreshes OAuth tokens under `account_locks[(user_id, provider)]`.
    ///
    /// - If `failed_access_token` is `Some(used)` and the DB already holds a
    ///   different `access_token`, another concurrent coroutine already refreshed
    ///   it—simply return the fresh DB row without issuing a second refresh.
    /// - If `failed_access_token` is `Some(used)` and matches the DB row,
    ///   refresh unconditionally even if local `token_expires_at > now` (handles
    ///   revoked/unexpired 401s).
    /// - For DuckLog, retries once on ambiguous network timeout (60s replay
    ///   protection per DuckLog §4.3); never replays Trakt single-use tokens.
    #[allow(clippy::too_many_arguments)]
    async fn refresh_account_token(
        &self,
        state: &AppState,
        user_id: Uuid,
        provider: ScrobbleProvider,
        failed_access_token: Option<&str>,
        expected_binding_version: Option<i64>,
        max_wait: Duration,
        mut cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<UserScrobbleAccountRow, ScrobbleClientError> {
        let lock = self.account_locks.lock_for((user_id, provider));
        let _guard = lock.lock().await;

        let Some(current) =
            emby_db::repo::scrobble::get(&state.db, user_id, provider.as_str()).await?
        else {
            return Err(ScrobbleClientError::AccountDisconnected);
        };
        if !current.enabled {
            return Err(ScrobbleClientError::ReauthRequired(
                "账号同步已暂停或授权已失效".into(),
            ));
        }
        if let Some(expected) = expected_binding_version
            && current.binding_version != expected
        {
            return Err(ScrobbleClientError::AccountDisconnected);
        }

        if let Some(used_token) = failed_access_token {
            if current.access_token != used_token {
                return Ok(current);
            }
        } else if current.token_expires_at
            > Utc::now() + ChronoDuration::seconds(TOKEN_PREEMPTIVE_REFRESH_MARGIN_SECS)
        {
            return Ok(current);
        }

        // Respect any active 429 cooldown before hitting `/oauth/token`.
        let rate_key =
            KeyedRateLimiter::rate_key(provider, user_id, current.remote_username.as_deref());
        self.rate_limiter
            .acquire_read(&rate_key, max_wait, cancel_rx.as_deref_mut())
            .await?;

        let client = self.http_client(state).await?;
        let url = format!("{}/oauth/token", self.auth_base_url(provider));
        let max_attempts = if provider.supports_refresh_token_replay() {
            2
        } else {
            1
        };

        let mut last_net_err = None;
        let mut response_parts: Option<(StatusCode, reqwest::header::HeaderMap, String)> = None;
        for attempt in 0..max_attempts {
            if attempt > 0 {
                sleep_cancellable(DUCKLOG_REFRESH_REPLAY_DELAY, cancel_rx.as_deref_mut()).await?;
            }
            if is_cancelled(cancel_rx.as_deref()) {
                return Err(ScrobbleClientError::Cancelled);
            }
            let send_and_read = {
                let client_id = self.require_client_id(provider)?;
                let _permit = self
                    .http_semaphore
                    .acquire()
                    .await
                    .map_err(|_| ScrobbleClientError::Cancelled)?;
                match client
                    .post(&url)
                    .header("Content-Type", "application/json")
                    .json(&json!({
                        "refresh_token": current.refresh_token,
                        "client_id": client_id,
                        "grant_type": "refresh_token",
                    }))
                    .send()
                    .await
                {
                    Ok(resp) => {
                        let status = resp.status();
                        let headers = resp.headers().clone();
                        match resp.text().await {
                            Ok(body_text) => Ok((status, headers, body_text)),
                            Err(err) => Err(err.without_url().to_string()),
                        }
                    }
                    Err(err) => Err(err.without_url().to_string()),
                }
            };
            match send_and_read {
                Ok(parts) => {
                    response_parts = Some(parts);
                    break;
                }
                Err(err_msg) => {
                    last_net_err = Some(err_msg);
                }
            }
        }

        let Some((status, headers, body_text)) = response_parts else {
            return Err(ScrobbleClientError::Upstream {
                status: None,
                message: last_net_err.unwrap_or_else(|| "token refresh request failed".into()),
            });
        };

        if status == StatusCode::TOO_MANY_REQUESTS {
            let retry_after = parse_retry_after(&headers);
            self.rate_limiter
                .record_retry_after(&rate_key, retry_after)
                .await;
            return Err(ScrobbleClientError::RateLimited { retry_after });
        }

        if status == StatusCode::BAD_REQUEST || status == StatusCode::UNAUTHORIZED {
            let oauth_err = serde_json::from_str::<UpstreamOAuthError>(&body_text).ok();
            let err_code = oauth_err
                .as_ref()
                .map(|e| e.error.as_str())
                .unwrap_or_default();
            if err_code == "invalid_grant" || status == StatusCode::UNAUTHORIZED {
                let msg = oauth_err
                    .and_then(|e| e.error_description)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "refresh_token 已失效".into());
                let _ = emby_db::repo::scrobble::disable_with_error(
                    &state.db,
                    user_id,
                    provider.as_str(),
                    &format!("授权已失效，请重新连接（{msg}）"),
                )
                .await;
                if let Ok(active_users) =
                    emby_db::repo::scrobble::list_active_user_ids(&state.db).await
                {
                    state.sync_scrobble_active_users(active_users);
                }
                return Err(ScrobbleClientError::ReauthRequired(msg));
            }
        }

        if !status.is_success() {
            return Err(ScrobbleClientError::Upstream {
                status: Some(status.as_u16()),
                message: sanitize_error_snippet(&body_text),
            });
        }

        let token: UpstreamTokenResponse =
            serde_json::from_str(&body_text).map_err(|err| ScrobbleClientError::Upstream {
                status: Some(status.as_u16()),
                message: format!("Invalid refreshed token payload: {err}"),
            })?;
        let new_expires_at = compute_token_expiry(token.created_at, token.expires_in);

        match emby_db::repo::scrobble::update_tokens_if_refresh_matches(
            &state.db,
            user_id,
            provider.as_str(),
            &current.refresh_token,
            &token.access_token,
            &token.refresh_token,
            new_expires_at,
        )
        .await?
        {
            Some(updated) => Ok(updated),
            None => Err(ScrobbleClientError::AccountDisconnected),
        }
    }

    // ── Core Authorized Request Execution ────────────────────────

    #[allow(clippy::too_many_arguments)]
    async fn authorized_request(
        &self,
        state: &AppState,
        user_id: Uuid,
        provider: ScrobbleProvider,
        method: Method,
        path_and_query: &str,
        body: Option<&Value>,
        if_none_match: Option<&str>,
        expected_binding_version: Option<i64>,
        max_rate_wait: Duration,
        mut cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<(StatusCode, reqwest::header::HeaderMap, String), ScrobbleClientError> {
        let is_write = method != Method::GET;
        let mut account = emby_db::repo::scrobble::get(&state.db, user_id, provider.as_str())
            .await?
            .ok_or(ScrobbleClientError::AccountDisconnected)?;
        if !account.enabled {
            return Err(ScrobbleClientError::ReauthRequired(
                "账号同步已暂停或授权已失效".into(),
            ));
        }
        if let Some(expected) = expected_binding_version
            && account.binding_version != expected
        {
            return Err(ScrobbleClientError::AccountDisconnected);
        }

        if account.token_expires_at
            <= Utc::now() + ChronoDuration::seconds(TOKEN_PREEMPTIVE_REFRESH_MARGIN_SECS)
        {
            account = self
                .refresh_account_token(
                    state,
                    user_id,
                    provider,
                    None,
                    expected_binding_version,
                    max_rate_wait,
                    cancel_rx.as_deref_mut(),
                )
                .await?;
        }

        let client_id = self.require_client_id(provider)?;
        let client = self.http_client(state).await?;
        let url = format!("{}{}", self.api_base_url(provider), path_and_query);
        let mut refreshed_on_401 = false;
        let mut transient_retries = 0usize;
        let mut rate_limit_retries = 0usize;

        loop {
            if is_cancelled(cancel_rx.as_deref()) {
                return Err(ScrobbleClientError::Cancelled);
            }

            let rate_key =
                KeyedRateLimiter::rate_key(provider, user_id, account.remote_username.as_deref());
            let wait_deadline = Instant::now() + max_rate_wait;

            // Acquire the HTTP concurrency permit FIRST, then atomically check
            // and reserve the per-account rate-limit slot. If a wait is needed,
            // drop the permit before sleeping so saturated permits can NEVER
            // allow multiple queued writes for the same account to burst at once.
            let permit = loop {
                if is_cancelled(cancel_rx.as_deref()) {
                    return Err(ScrobbleClientError::Cancelled);
                }
                let permit = self
                    .http_semaphore
                    .acquire()
                    .await
                    .map_err(|_| ScrobbleClientError::Cancelled)?;
                if is_cancelled(cancel_rx.as_deref()) {
                    return Err(ScrobbleClientError::Cancelled);
                }
                let needed_wait = if is_write {
                    self.rate_limiter
                        .try_reserve_write_now(&rate_key, wait_deadline)
                        .await?
                } else {
                    self.rate_limiter
                        .check_read_cooldown_now(&rate_key, wait_deadline)
                        .await?
                };
                match needed_wait {
                    None => break permit,
                    Some(wait) => {
                        drop(permit);
                        sleep_cancellable(wait, cancel_rx.as_deref_mut()).await?;
                    }
                }
            };

            let mut req = client
                .request(method.clone(), &url)
                .header("trakt-api-key", client_id)
                .header("trakt-api-version", "2")
                .header("Authorization", format!("Bearer {}", account.access_token));
            if let Some(etag) = if_none_match.filter(|v| !v.trim().is_empty()) {
                req = req.header("If-None-Match", etag);
            }
            if let Some(payload) = body {
                req = req.header("Content-Type", "application/json").json(payload);
            } else if is_write {
                req = req.header("Content-Type", "application/json").body("{}");
            }

            let send_result = {
                let _permit = permit;
                req.send().await
            };

            let resp = match send_result {
                Ok(resp) => resp,
                Err(err) => {
                    if transient_retries < TRANSIENT_RETRY_DELAYS.len() {
                        let delay = TRANSIENT_RETRY_DELAYS[transient_retries];
                        transient_retries += 1;
                        sleep_cancellable(delay, cancel_rx.as_deref_mut()).await?;
                        continue;
                    }
                    return Err(ScrobbleClientError::Upstream {
                        status: None,
                        message: err.without_url().to_string(),
                    });
                }
            };

            let status = resp.status();
            let headers = resp.headers().clone();

            if status == StatusCode::UNAUTHORIZED && !refreshed_on_401 {
                refreshed_on_401 = true;
                let failed_token = account.access_token.clone();
                account = self
                    .refresh_account_token(
                        state,
                        user_id,
                        provider,
                        Some(&failed_token),
                        expected_binding_version,
                        max_rate_wait,
                        cancel_rx.as_deref_mut(),
                    )
                    .await?;
                continue;
            }

            if status == StatusCode::TOO_MANY_REQUESTS {
                let retry_after = parse_retry_after(&headers);
                self.rate_limiter
                    .record_retry_after(&rate_key, retry_after)
                    .await;
                if rate_limit_retries < 2 && retry_after <= max_rate_wait {
                    rate_limit_retries += 1;
                    continue;
                }
                return Err(ScrobbleClientError::RateLimited { retry_after });
            }

            if status.is_server_error() && transient_retries < TRANSIENT_RETRY_DELAYS.len() {
                let delay = TRANSIENT_RETRY_DELAYS[transient_retries];
                transient_retries += 1;
                sleep_cancellable(delay, cancel_rx.as_deref_mut()).await?;
                continue;
            }

            let text = resp.text().await.unwrap_or_default();
            return Ok((status, headers, text));
        }
    }

    // ── Scrobble & Write Sync Endpoints ──────────────────────────

    #[allow(clippy::too_many_arguments)]
    pub async fn scrobble(
        &self,
        state: &AppState,
        user_id: Uuid,
        provider: ScrobbleProvider,
        action_path: &str,
        payload: &Value,
        expected_binding_version: Option<i64>,
        max_wait: Duration,
    ) -> Result<ScrobbleActionResult, ScrobbleClientError> {
        let path = format!("/scrobble/{action_path}");
        let (status, _, text) = self
            .authorized_request(
                state,
                user_id,
                provider,
                Method::POST,
                &path,
                Some(payload),
                None,
                expected_binding_version,
                max_wait,
                None,
            )
            .await?;

        if status == StatusCode::CONFLICT {
            return Ok(ScrobbleActionResult {
                action: "duplicate".into(),
                duplicate: true,
            });
        }
        if status == StatusCode::UNAUTHORIZED {
            return Err(ScrobbleClientError::ReauthRequired("令牌校验失败".into()));
        }
        if !status.is_success() {
            return Err(ScrobbleClientError::Upstream {
                status: Some(status.as_u16()),
                message: sanitize_error_snippet(&text),
            });
        }
        let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let action = parsed
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or(action_path)
            .to_string();
        Ok(ScrobbleActionResult {
            action,
            duplicate: false,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn sync_history(
        &self,
        state: &AppState,
        user_id: Uuid,
        provider: ScrobbleProvider,
        remove: bool,
        payload: &Value,
        expected_binding_version: Option<i64>,
        max_wait: Duration,
        cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<SyncWriteCounts, ScrobbleClientError> {
        let path = if remove {
            "/sync/history/remove"
        } else {
            "/sync/history"
        };
        let (status, _, text) = self
            .authorized_request(
                state,
                user_id,
                provider,
                Method::POST,
                path,
                Some(payload),
                None,
                expected_binding_version,
                max_wait,
                cancel_rx,
            )
            .await?;
        if status == StatusCode::UNAUTHORIZED {
            return Err(ScrobbleClientError::ReauthRequired("令牌校验失败".into()));
        }
        if !status.is_success() {
            return Err(ScrobbleClientError::Upstream {
                status: Some(status.as_u16()),
                message: sanitize_error_snippet(&text),
            });
        }
        Ok(parse_sync_write_counts(&text))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn sync_favorites(
        &self,
        state: &AppState,
        user_id: Uuid,
        provider: ScrobbleProvider,
        remove: bool,
        payload: &Value,
        expected_binding_version: Option<i64>,
        max_wait: Duration,
    ) -> Result<SyncWriteCounts, ScrobbleClientError> {
        let path = if remove {
            "/sync/favorites/remove"
        } else {
            "/sync/favorites"
        };
        let (status, _, text) = self
            .authorized_request(
                state,
                user_id,
                provider,
                Method::POST,
                path,
                Some(payload),
                None,
                expected_binding_version,
                max_wait,
                None,
            )
            .await?;
        if status.as_u16() == 420 {
            return Err(ScrobbleClientError::FavoritesLimitExceeded);
        }
        if status == StatusCode::UNAUTHORIZED {
            return Err(ScrobbleClientError::ReauthRequired("令牌校验失败".into()));
        }
        if !status.is_success() {
            return Err(ScrobbleClientError::Upstream {
                status: Some(status.as_u16()),
                message: sanitize_error_snippet(&text),
            });
        }
        Ok(parse_sync_write_counts(&text))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn sync_collection_add(
        &self,
        state: &AppState,
        user_id: Uuid,
        provider: ScrobbleProvider,
        payload: &Value,
        expected_binding_version: Option<i64>,
        max_wait: Duration,
        cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<SyncWriteCounts, ScrobbleClientError> {
        if !provider.supports_collection() {
            return Err(ScrobbleClientError::Unsupported(
                "DuckLog 不支持 /sync/collection".into(),
            ));
        }
        let (status, _, text) = self
            .authorized_request(
                state,
                user_id,
                provider,
                Method::POST,
                "/sync/collection",
                Some(payload),
                None,
                expected_binding_version,
                max_wait,
                cancel_rx,
            )
            .await?;
        if status == StatusCode::UNAUTHORIZED {
            return Err(ScrobbleClientError::ReauthRequired("令牌校验失败".into()));
        }
        if !status.is_success() {
            return Err(ScrobbleClientError::Upstream {
                status: Some(status.as_u16()),
                message: sanitize_error_snippet(&text),
            });
        }
        Ok(parse_sync_write_counts(&text))
    }

    // ── Read Sync Endpoints (Explicit Pagination + Conditional ETag) ─

    #[allow(clippy::too_many_arguments)]
    pub async fn get_last_activities(
        &self,
        state: &AppState,
        user_id: Uuid,
        provider: ScrobbleProvider,
        expected_binding_version: Option<i64>,
        max_wait: Duration,
        cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<Option<LastActivitiesSnapshot>, ScrobbleClientError> {
        let (status, _, text) = self
            .authorized_request(
                state,
                user_id,
                provider,
                Method::GET,
                "/sync/last_activities",
                None,
                None,
                expected_binding_version,
                max_wait,
                cancel_rx,
            )
            .await?;
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status == StatusCode::UNAUTHORIZED {
            return Err(ScrobbleClientError::ReauthRequired("令牌校验失败".into()));
        }
        if !status.is_success() {
            return Err(ScrobbleClientError::Upstream {
                status: Some(status.as_u16()),
                message: sanitize_error_snippet(&text),
            });
        }
        let raw: Value =
            serde_json::from_str(&text).map_err(|err| ScrobbleClientError::Upstream {
                status: Some(status.as_u16()),
                message: format!("Invalid last_activities JSON: {err}"),
            })?;
        Ok(Some(LastActivitiesSnapshot {
            movies_watched_at: extract_nested_str(&raw, &["movies", "watched_at"]),
            episodes_watched_at: extract_nested_str(&raw, &["episodes", "watched_at"]),
            movies_paused_at: extract_nested_str(&raw, &["movies", "paused_at"]),
            episodes_paused_at: extract_nested_str(&raw, &["episodes", "paused_at"]),
            raw,
        }))
    }

    /// Fetches all pages of `/sync/watched/movies`.
    #[allow(clippy::too_many_arguments)]
    pub async fn get_watched_movies(
        &self,
        state: &AppState,
        user_id: Uuid,
        provider: ScrobbleProvider,
        saved_etags: Option<&serde_json::Map<String, Value>>,
        expected_binding_version: Option<i64>,
        max_wait: Duration,
        cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<ConditionalFetch<Vec<RemoteWatchedMovie>>, ScrobbleClientError> {
        let raw_fetch = self
            .fetch_paginated_json_array(
                state,
                user_id,
                provider,
                "/sync/watched/movies",
                None,
                saved_etags,
                expected_binding_version,
                max_wait,
                cancel_rx,
            )
            .await?;
        match raw_fetch {
            ConditionalFetch::NotModified => Ok(ConditionalFetch::NotModified),
            ConditionalFetch::Data { items, etags } => {
                let mut movies = Vec::with_capacity(items.len());
                for item in &items {
                    let ids = parse_remote_ids(item.get("movie").and_then(|m| m.get("ids")));
                    if ids.is_empty() {
                        continue;
                    }
                    let plays = item.get("plays").and_then(Value::as_i64).unwrap_or(1) as i32;
                    let last_watched_at = item
                        .get("last_watched_at")
                        .and_then(Value::as_str)
                        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                        .map(|dt| dt.with_timezone(&Utc))
                        .unwrap_or_else(Utc::now);
                    movies.push(RemoteWatchedMovie {
                        ids,
                        plays: plays.max(1),
                        last_watched_at,
                    });
                }
                Ok(ConditionalFetch::Data {
                    items: movies,
                    etags,
                })
            }
        }
    }

    /// Fetches all pages of `/sync/watched/shows` (with `extended=progress` on
    /// Trakt per Trakt's July 2026 API specification). Fails loudly with
    /// `IncompleteSnapshot` if any show lacks `seasons`, or any season/episode
    /// lacks required structural fields (`number` / `episodes`).
    #[allow(clippy::too_many_arguments)]
    pub async fn get_watched_shows(
        &self,
        state: &AppState,
        user_id: Uuid,
        provider: ScrobbleProvider,
        saved_etags: Option<&serde_json::Map<String, Value>>,
        expected_binding_version: Option<i64>,
        max_wait: Duration,
        cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<ConditionalFetch<Vec<RemoteWatchedEpisode>>, ScrobbleClientError> {
        let extra_query = provider
            .watched_shows_requires_progress_extended()
            .then_some("extended=progress");
        let raw_fetch = self
            .fetch_paginated_json_array(
                state,
                user_id,
                provider,
                "/sync/watched/shows",
                extra_query,
                saved_etags,
                expected_binding_version,
                max_wait,
                cancel_rx,
            )
            .await?;
        match raw_fetch {
            ConditionalFetch::NotModified => Ok(ConditionalFetch::NotModified),
            ConditionalFetch::Data { items, etags } => {
                let mut episodes = Vec::new();
                for show_entry in &items {
                    let show_ids =
                        parse_remote_ids(show_entry.get("show").and_then(|s| s.get("ids")));
                    let Some(seasons) = show_entry.get("seasons").and_then(Value::as_array) else {
                        return Err(ScrobbleClientError::IncompleteSnapshot(
                            "远端 /sync/watched/shows 缺少 seasons 季集明细".into(),
                        ));
                    };
                    if show_ids.is_empty() {
                        continue;
                    }
                    for season in seasons {
                        let Some(season_num) = season.get("number").and_then(Value::as_i64) else {
                            return Err(ScrobbleClientError::IncompleteSnapshot(
                                "远端 /sync/watched/shows 中 season 缺少 number".into(),
                            ));
                        };
                        let Some(ep_list) = season.get("episodes").and_then(Value::as_array) else {
                            return Err(ScrobbleClientError::IncompleteSnapshot(
                                "远端 /sync/watched/shows 中 season 缺少 episodes 明细".into(),
                            ));
                        };
                        for ep in ep_list {
                            let Some(ep_num) = ep.get("number").and_then(Value::as_i64) else {
                                return Err(ScrobbleClientError::IncompleteSnapshot(
                                    "远端 /sync/watched/shows 中 episode 缺少 number".into(),
                                ));
                            };
                            let plays = ep.get("plays").and_then(Value::as_i64).unwrap_or(1) as i32;
                            let last_watched_at = ep
                                .get("last_watched_at")
                                .and_then(Value::as_str)
                                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                                .map(|dt| dt.with_timezone(&Utc))
                                .unwrap_or_else(Utc::now);
                            episodes.push(RemoteWatchedEpisode {
                                show_ids: show_ids.clone(),
                                season: season_num as i32,
                                number: ep_num as i32,
                                plays: plays.max(1),
                                last_watched_at,
                            });
                        }
                    }
                }
                Ok(ConditionalFetch::Data {
                    items: episodes,
                    etags,
                })
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn get_playback_items(
        &self,
        state: &AppState,
        user_id: Uuid,
        provider: ScrobbleProvider,
        media_type: &str,
        saved_etags: Option<&serde_json::Map<String, Value>>,
        expected_binding_version: Option<i64>,
        max_wait: Duration,
        cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<ConditionalFetch<Vec<RemotePlaybackItem>>, ScrobbleClientError> {
        let base_path = format!("/sync/playback/{media_type}");
        let raw_fetch = self
            .fetch_paginated_json_array(
                state,
                user_id,
                provider,
                &base_path,
                None,
                saved_etags,
                expected_binding_version,
                max_wait,
                cancel_rx,
            )
            .await?;
        match raw_fetch {
            ConditionalFetch::NotModified => Ok(ConditionalFetch::NotModified),
            ConditionalFetch::Data { items, etags } => {
                let mut out = Vec::with_capacity(items.len());
                for item in &items {
                    let progress = item.get("progress").and_then(Value::as_f64).unwrap_or(0.0);
                    if progress <= 0.0 || progress >= 100.0 {
                        continue;
                    }
                    let Some(paused_at) = item
                        .get("paused_at")
                        .and_then(Value::as_str)
                        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                        .map(|dt| dt.with_timezone(&Utc))
                    else {
                        continue;
                    };
                    if media_type == "movies" {
                        let ids = parse_remote_ids(item.get("movie").and_then(|m| m.get("ids")));
                        if !ids.is_empty() {
                            out.push(RemotePlaybackItem {
                                is_movie: true,
                                ids,
                                season: None,
                                number: None,
                                progress,
                                paused_at,
                            });
                        }
                    } else {
                        let show_ids =
                            parse_remote_ids(item.get("show").and_then(|s| s.get("ids")));
                        let season = item
                            .get("episode")
                            .and_then(|e| e.get("season"))
                            .and_then(Value::as_i64)
                            .map(|v| v as i32);
                        let number = item
                            .get("episode")
                            .and_then(|e| e.get("number"))
                            .and_then(Value::as_i64)
                            .map(|v| v as i32);
                        if !show_ids.is_empty() && season.is_some() && number.is_some() {
                            out.push(RemotePlaybackItem {
                                is_movie: false,
                                ids: show_ids,
                                season,
                                number,
                                progress,
                                paused_at,
                            });
                        }
                    }
                }
                Ok(ConditionalFetch::Data { items: out, etags })
            }
        }
    }

    /// Fetches full Trakt collection movie IDs (never uses `If-None-Match` so
    /// Push Diff always compares against a complete snapshot).
    #[allow(clippy::too_many_arguments)]
    pub async fn get_collection_movies(
        &self,
        state: &AppState,
        user_id: Uuid,
        provider: ScrobbleProvider,
        expected_binding_version: Option<i64>,
        max_wait: Duration,
        cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<Vec<ExternalMediaIds>, ScrobbleClientError> {
        if !provider.supports_collection() {
            return Ok(Vec::new());
        }
        let fetched = self
            .fetch_paginated_json_array(
                state,
                user_id,
                provider,
                "/sync/collection/movies",
                None,
                None,
                expected_binding_version,
                max_wait,
                cancel_rx,
            )
            .await?;
        let ConditionalFetch::Data { items, .. } = fetched else {
            return Err(ScrobbleClientError::IncompleteSnapshot(
                "Collection movies returned unexpected 304".into(),
            ));
        };
        Ok(items
            .iter()
            .filter_map(|item| {
                let ids = parse_remote_ids(item.get("movie").and_then(|m| m.get("ids")));
                (!ids.is_empty()).then_some(ids)
            })
            .collect())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn get_collection_shows(
        &self,
        state: &AppState,
        user_id: Uuid,
        provider: ScrobbleProvider,
        expected_binding_version: Option<i64>,
        max_wait: Duration,
        cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<Vec<ExternalMediaIds>, ScrobbleClientError> {
        if !provider.supports_collection() {
            return Ok(Vec::new());
        }
        let fetched = self
            .fetch_paginated_json_array(
                state,
                user_id,
                provider,
                "/sync/collection/shows",
                None,
                None,
                expected_binding_version,
                max_wait,
                cancel_rx,
            )
            .await?;
        let ConditionalFetch::Data { items, .. } = fetched else {
            return Err(ScrobbleClientError::IncompleteSnapshot(
                "Collection shows returned unexpected 304".into(),
            ));
        };
        Ok(items
            .iter()
            .filter_map(|item| {
                let ids = parse_remote_ids(item.get("show").and_then(|s| s.get("ids")));
                (!ids.is_empty()).then_some(ids)
            })
            .collect())
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_paginated_json_array(
        &self,
        state: &AppState,
        user_id: Uuid,
        provider: ScrobbleProvider,
        base_path: &str,
        extra_query: Option<&str>,
        saved_etags: Option<&serde_json::Map<String, Value>>,
        expected_binding_version: Option<i64>,
        max_wait: Duration,
        mut cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<ConditionalFetch<Vec<Value>>, ScrobbleClientError> {
        let mut use_conditional = saved_etags.is_some();

        loop {
            let mut page: u32 = 1;
            let mut all_items = Vec::new();
            let mut new_etags = Vec::new();
            let mut saw_not_modified = false;
            let mut saw_modified = false;
            let mut restart_unconditional = false;
            let mut expected_item_count: Option<usize> = None;

            loop {
                if page > MAX_SYNC_PAGES {
                    return Err(ScrobbleClientError::IncompleteSnapshot(format!(
                        "{base_path} 超过最大分页上限 ({MAX_SYNC_PAGES})"
                    )));
                }
                let path = build_paginated_path(base_path, extra_query, page, SYNC_PAGE_LIMIT);
                let if_none_match = if use_conditional {
                    saved_etags
                        .and_then(|map| map.get(&path))
                        .and_then(Value::as_str)
                } else {
                    None
                };

                let (status, headers, text) = self
                    .authorized_request(
                        state,
                        user_id,
                        provider,
                        Method::GET,
                        &path,
                        None,
                        if_none_match,
                        expected_binding_version,
                        max_wait,
                        cancel_rx.as_deref_mut(),
                    )
                    .await?;

                if status == StatusCode::UNAUTHORIZED {
                    return Err(ScrobbleClientError::ReauthRequired("令牌校验失败".into()));
                }

                let response_page = headers
                    .get("x-pagination-page")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u32>().ok());
                if let Some(actual_page) = response_page
                    && actual_page != page
                {
                    return Err(ScrobbleClientError::IncompleteSnapshot(format!(
                        "{base_path} 分页响应页码不匹配（请求第 {page} 页，返回第 {actual_page} 页）"
                    )));
                }

                let page_count = headers
                    .get("x-pagination-page-count")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u32>().ok());
                if expected_item_count.is_none() {
                    expected_item_count = headers
                        .get("x-pagination-item-count")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<usize>().ok());
                }

                if status == StatusCode::NOT_MODIFIED {
                    if saw_modified {
                        restart_unconditional = true;
                        break;
                    }
                    saw_not_modified = true;
                    if let Some(etag) = if_none_match {
                        new_etags.push((path, etag.to_string()));
                    }
                    match page_count {
                        Some(0) => break,
                        Some(total) if page >= total => break,
                        Some(_) => {
                            page += 1;
                            continue;
                        }
                        None => {
                            let next_path = build_paginated_path(
                                base_path,
                                extra_query,
                                page + 1,
                                SYNC_PAGE_LIMIT,
                            );
                            if saved_etags.is_some_and(|map| map.contains_key(&next_path)) {
                                page += 1;
                                continue;
                            }
                            break;
                        }
                    }
                }

                if !status.is_success() {
                    return Err(ScrobbleClientError::Upstream {
                        status: Some(status.as_u16()),
                        message: sanitize_error_snippet(&text),
                    });
                }

                if saw_not_modified {
                    restart_unconditional = true;
                    break;
                }
                saw_modified = true;

                if let Some(etag) = headers
                    .get(reqwest::header::ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    new_etags.push((path, etag.to_string()));
                }

                let arr: Vec<Value> = serde_json::from_str(&text).map_err(|err| {
                    ScrobbleClientError::IncompleteSnapshot(format!(
                        "{base_path} 第 {page} 页 JSON 解析失败: {err}"
                    ))
                })?;
                let received_len = arr.len();
                all_items.extend(arr);

                match page_count {
                    Some(0) => break,
                    Some(total) if page >= total => break,
                    Some(_) => {
                        page += 1;
                    }
                    None => {
                        if received_len < SYNC_PAGE_LIMIT as usize {
                            break;
                        }
                        page += 1;
                    }
                }
            }

            if restart_unconditional {
                use_conditional = false;
                continue;
            }
            if saw_not_modified && !saw_modified {
                return Ok(ConditionalFetch::NotModified);
            }
            if let Some(expected_total) = expected_item_count
                && all_items.len() < expected_total
            {
                return Err(ScrobbleClientError::IncompleteSnapshot(format!(
                    "{base_path} 返回条目不完整（预期 {expected_total}，实际 {}）",
                    all_items.len()
                )));
            }
            return Ok(ConditionalFetch::Data {
                items: all_items,
                etags: new_etags,
            });
        }
    }
}

fn build_paginated_path(
    base_path: &str,
    extra_query: Option<&str>,
    page: u32,
    limit: u32,
) -> String {
    match extra_query.filter(|q| !q.is_empty()) {
        Some(extra) => format!("{base_path}?{extra}&page={page}&limit={limit}"),
        None => format!("{base_path}?page={page}&limit={limit}"),
    }
}

fn compute_token_expiry(created_at: Option<i64>, expires_in: i64) -> DateTime<Utc> {
    let base = created_at
        .and_then(|ts| DateTime::<Utc>::from_timestamp(ts, 0))
        .unwrap_or_else(Utc::now);
    base + ChronoDuration::seconds(expires_in.max(60))
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Duration {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&secs| secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_RETRY_AFTER)
}

fn extract_nested_str(val: &Value, path: &[&str]) -> Option<String> {
    let mut current = val;
    for key in path {
        current = current.get(*key)?;
    }
    current
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn parse_sync_write_counts(text: &str) -> SyncWriteCounts {
    let Ok(val) = serde_json::from_str::<Value>(text) else {
        return SyncWriteCounts::default();
    };
    let count_num = |obj: &str, field: &str| -> u64 {
        val.get(obj)
            .and_then(|o| o.get(field))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let count_arr = |field: &str| -> u64 {
        val.get("not_found")
            .and_then(|o| o.get(field))
            .and_then(Value::as_array)
            .map(|a| a.len() as u64)
            .unwrap_or(0)
    };
    SyncWriteCounts {
        added_movies: count_num("added", "movies"),
        added_shows: count_num("added", "shows"),
        added_episodes: count_num("added", "episodes"),
        deleted_movies: count_num("deleted", "movies"),
        deleted_shows: count_num("deleted", "shows"),
        deleted_episodes: count_num("deleted", "episodes"),
        not_found_movies: count_arr("movies"),
        not_found_shows: count_arr("shows"),
        not_found_episodes: count_arr("episodes"),
    }
}

fn sanitize_error_snippet(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return "empty response".into();
    }
    let single_line: String = trimmed
        .chars()
        .take(200)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    single_line.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rate_limiter_serializes_concurrent_writes_without_overlap() {
        let limiter = Arc::new(KeyedRateLimiter::new(
            Duration::from_millis(80),
            Duration::from_millis(10),
        ));
        let start = Instant::now();
        let l1 = Arc::clone(&limiter);
        let l2 = Arc::clone(&limiter);
        let l3 = Arc::clone(&limiter);
        let (r1, r2, r3) = tokio::join!(
            l1.acquire_write("k", Duration::from_secs(2), None),
            l2.acquire_write("k", Duration::from_secs(2), None),
            l3.acquire_write("k", Duration::from_secs(2), None),
        );
        r1.unwrap();
        r2.unwrap();
        r3.unwrap();
        // 3 writes at 80ms spacing require at least ~150ms elapsed between 1st and 3rd.
        assert!(start.elapsed() >= Duration::from_millis(140));
    }

    #[tokio::test]
    async fn rate_limiter_preserves_unclamped_retry_after_120s() {
        let limiter = KeyedRateLimiter::new(Duration::from_millis(10), Duration::from_millis(10));
        limiter
            .record_retry_after("acct", Duration::from_secs(120))
            .await;

        let err = limiter
            .acquire_write("acct", Duration::from_secs(30), None)
            .await
            .expect_err("must fail fast without truncating 120s server cooldown");
        match err {
            ScrobbleClientError::RateLimited { retry_after } => {
                assert!(retry_after >= Duration::from_secs(115));
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }

        // Subsequent read must STILL see the full ~120s cooldown.
        let err2 = limiter
            .acquire_read("acct", Duration::from_secs(30), None)
            .await
            .expect_err("cooldown must remain intact");
        match err2 {
            ScrobbleClientError::RateLimited { retry_after } => {
                assert!(retry_after >= Duration::from_secs(115));
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[test]
    fn upstream_auth_error_never_maps_to_http_401() {
        let api_err = ScrobbleClientError::ReauthRequired("expired".into()).into_api_error();
        let response = axum::response::IntoResponse::into_response(api_err);
        assert_ne!(response.status(), StatusCode::UNAUTHORIZED);
    }
}
