//! Shared Trakt API v2 / DuckLog HTTP client, Device Code OAuth manager,
//! single-flight token refresh, and atomic per-account rate limiter.

pub use super::oauth::PendingDeviceFlow;
pub use super::rate_limit::KeyedRateLimiter;
use super::response::*;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use dashmap::DashMap;
use emby_core::{concurrency::KeyedAsyncLocks, error::AppError, state::AppState};
use emby_db::models::UserScrobbleAccountRow;
use emby_db::repo::scrobble::BindingWriteError;
pub use emby_dto::admin::ScrobbleDeviceCodeStart as DeviceCodeStartDto;
pub use emby_dto::admin::ScrobbleDevicePollResult as DevicePollResultDto;
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, watch};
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
pub(super) const MAX_SYNC_PAGES: u32 = 500;
pub const SYNC_PAGE_LIMIT: u32 = 100;

#[derive(Debug)]
pub enum ScrobbleClientError {
    NotConfigured(ScrobbleProvider),
    AccountDisconnected,
    StaleBinding,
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
            Self::StaleBinding => f.write_str("账号绑定已变更或停用，请重试"),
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

impl From<BindingWriteError> for ScrobbleClientError {
    fn from(value: BindingWriteError) -> Self {
        match value {
            BindingWriteError::StaleBinding => Self::StaleBinding,
            BindingWriteError::Database(err) => Self::Database(err),
        }
    }
}

impl ScrobbleClientError {
    pub(super) fn http_failure(status: StatusCode, body: &str) -> Self {
        Self::Upstream {
            status: Some(status.as_u16()),
            message: sanitize_error_snippet(body),
        }
    }

    pub(super) fn transport(err: reqwest::Error) -> Self {
        Self::Upstream {
            status: None,
            message: err.without_url().to_string(),
        }
    }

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
            Self::StaleBinding => AppError::plain_text_status(409, self.to_string()),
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

#[derive(Debug, Deserialize)]
pub(super) struct UpstreamTokenResponse {
    pub(super) access_token: String,
    pub(super) refresh_token: String,
    pub(super) expires_in: i64,
    #[serde(default)]
    pub(super) created_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub(super) struct UpstreamOAuthError {
    #[serde(default)]
    pub(super) error: String,
    #[serde(default)]
    pub(super) error_description: Option<String>,
}

pub(super) fn is_progress_too_low_response(text: &str) -> bool {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(Value::as_str)
                .map(|err| err.eq_ignore_ascii_case("progress_too_low"))
        })
        .unwrap_or(false)
}

#[derive(Debug, Clone)]
pub struct ScrobbleActionResult {
    pub action: String,
    pub duplicate: bool,
    pub progress_too_low: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SyncWriteCounts {
    pub added_movies: u64,
    pub added_shows: u64,
    pub added_episodes: u64,
    pub deleted_movies: u64,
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

impl<T> ConditionalFetch<T> {
    fn map<U>(self, parse: impl FnOnce(T) -> U) -> ConditionalFetch<U> {
        match self {
            Self::NotModified => ConditionalFetch::NotModified,
            Self::Data { items, etags } => ConditionalFetch::Data {
                items: parse(items),
                etags,
            },
        }
    }
}

/// Pagination may be complete even when some entries cannot be identified.
/// Such snapshots still supply positive matches but cannot prove absence.
#[derive(Debug, Clone)]
pub struct WatchedSnapshot<T> {
    pub records: Vec<T>,
    pub complete: bool,
}

#[derive(Debug, Clone)]
pub struct RemoteWatchedMovie {
    pub ids: ExternalMediaIds,
    pub plays: i32,
    pub last_watched_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct RemoteWatchedEpisode {
    pub show_ids: ExternalMediaIds,
    pub season: i32,
    pub number: i32,
    pub episode_ids: ExternalMediaIds,
    pub plays: i32,
    pub last_watched_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct RemotePlaybackItem {
    pub is_movie: bool,
    pub ids: ExternalMediaIds,
    pub season: Option<i32>,
    pub number: Option<i32>,
    pub episode_ids: ExternalMediaIds,
    pub progress: f64,
    pub paused_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct LastActivitiesSnapshot {
    pub movies_watched_at: Option<String>,
    pub episodes_watched_at: Option<String>,
    pub movies_paused_at: Option<String>,
    pub episodes_paused_at: Option<String>,
}

pub(super) async fn load_enabled_account(
    state: &AppState,
    user_id: Uuid,
    provider: ScrobbleProvider,
) -> Result<UserScrobbleAccountRow, ScrobbleClientError> {
    let account = emby_db::repo::scrobble::get(&state.db, user_id, provider.as_str())
        .await?
        .ok_or(ScrobbleClientError::AccountDisconnected)?;
    if !account.enabled {
        return Err(ScrobbleClientError::ReauthRequired(
            "账号同步已暂停或授权已失效".into(),
        ));
    }
    Ok(account)
}

/// Identifies the binding for a request without caching credentials across requests.
#[derive(Clone, Copy)]
pub(crate) struct ScrobbleRequestContext<'a> {
    pub(super) state: &'a AppState,
    pub(super) user_id: Uuid,
    pub(super) provider: ScrobbleProvider,
    pub(super) expected_binding_version: i64,
    pub(super) rate_wait_budget: Duration,
}

enum AccountBindingSource<'a> {
    Db(ScrobbleRequestContext<'a>),
    #[cfg(test)]
    Mock {
        user_id: Uuid,
        provider: ScrobbleProvider,
        rate_wait_budget: Duration,
        load: &'a (dyn Fn() -> Result<UserScrobbleAccountRow, ScrobbleClientError> + Send + Sync),
    },
}

impl<'a> AccountBindingSource<'a> {
    fn user_id(&self) -> Uuid {
        match self {
            Self::Db(ctx) => ctx.user_id,
            #[cfg(test)]
            Self::Mock { user_id, .. } => *user_id,
        }
    }

    fn provider(&self) -> ScrobbleProvider {
        match self {
            Self::Db(ctx) => ctx.provider,
            #[cfg(test)]
            Self::Mock { provider, .. } => *provider,
        }
    }

    fn rate_wait_budget(&self) -> Duration {
        match self {
            Self::Db(ctx) => ctx.rate_wait_budget,
            #[cfg(test)]
            Self::Mock {
                rate_wait_budget, ..
            } => *rate_wait_budget,
        }
    }

    async fn load_bound_account(&self) -> Result<UserScrobbleAccountRow, ScrobbleClientError> {
        match self {
            Self::Db(ctx) => ctx.load_bound_account().await,
            #[cfg(test)]
            Self::Mock { load, .. } => (load)(),
        }
    }

    fn db_context(&self) -> Option<ScrobbleRequestContext<'a>> {
        match self {
            Self::Db(ctx) => Some(*ctx),
            #[cfg(test)]
            Self::Mock { .. } => None,
        }
    }
}

impl ScrobbleRequestContext<'_> {
    async fn load_bound_account(self) -> Result<UserScrobbleAccountRow, ScrobbleClientError> {
        let account = load_enabled_account(self.state, self.user_id, self.provider).await?;
        if account.binding_version != self.expected_binding_version {
            return Err(ScrobbleClientError::StaleBinding);
        }
        Ok(account)
    }
}

pub struct ScrobbleClient {
    pub(super) overrides: ScrobbleRuntimeOverrides,
    http_client: crate::http_client::ProxyHttpClientCache,
    pub(super) http_semaphore: Arc<Semaphore>,
    pub rate_limiter: KeyedRateLimiter,
    pub account_locks: KeyedAsyncLocks<(Uuid, ScrobbleProvider)>,
    pub(super) pending_flows: DashMap<(Uuid, ScrobbleProvider), PendingDeviceFlow>,
}

impl ScrobbleClient {
    pub fn new(overrides: ScrobbleRuntimeOverrides) -> Self {
        let write_spacing = overrides.write_spacing.unwrap_or(DEFAULT_WRITE_SPACING);
        let device_code_spacing = overrides
            .device_code_spacing
            .unwrap_or(DEFAULT_DEVICE_CODE_SPACING);
        Self {
            overrides,
            http_client: crate::http_client::ProxyHttpClientCache::new(),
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

    pub fn library_sync_debounce(&self) -> Duration {
        self.overrides.library_sync_debounce()
    }

    pub fn is_configured(&self, provider: ScrobbleProvider) -> bool {
        self.overrides.client_id(provider).is_some()
    }

    pub(super) fn require_client_id(
        &self,
        provider: ScrobbleProvider,
    ) -> Result<&str, ScrobbleClientError> {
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

    pub(super) async fn http_client(
        &self,
        state: &AppState,
    ) -> Result<reqwest::Client, ScrobbleClientError> {
        let user_agent = format!("Linlang/{}", emby_core::linlang_version());
        self.http_client
            .get_or_build(state, |builder| {
                builder
                    .timeout(HTTP_TIMEOUT)
                    .user_agent(user_agent)
                    .redirect(reqwest::redirect::Policy::none())
            })
            .await
            .map_err(|error| {
                let message = match error {
                    crate::http_client::ProxyClientBuildError::InvalidProxy(msg)
                    | crate::http_client::ProxyClientBuildError::Build(msg) => msg,
                };
                ScrobbleClientError::Upstream {
                    status: None,
                    message,
                }
            })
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
    async fn refresh_account_token(
        &self,
        ctx: ScrobbleRequestContext<'_>,
        failed_access_token: Option<&str>,
        mut cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<UserScrobbleAccountRow, ScrobbleClientError> {
        let ScrobbleRequestContext {
            state,
            user_id,
            provider,
            ..
        } = ctx;
        let lock = self.account_locks.lock_for((user_id, provider));
        let _guard = lock.lock().await;

        let current = ctx.load_bound_account().await?;

        let refresh_needed = match failed_access_token {
            Some(used_token) => current.access_token == used_token,
            None => {
                current.token_expires_at
                    <= Utc::now() + ChronoDuration::seconds(TOKEN_PREEMPTIVE_REFRESH_MARGIN_SECS)
            }
        };
        if !refresh_needed {
            return Ok(current);
        }

        // Respect any active 429 cooldown before hitting `/oauth/token`.
        let rate_key =
            KeyedRateLimiter::rate_key(provider, user_id, current.remote_username.as_deref());
        self.rate_limiter
            .acquire_read(&rate_key, ctx.rate_wait_budget, cancel_rx.as_deref_mut())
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
                emby_db::repo::scrobble::disable_with_error(
                    &state.db,
                    user_id,
                    provider.as_str(),
                    current.binding_version,
                    &current.refresh_token,
                    &format!("授权已失效，请重新连接（{msg}）"),
                )
                .await?;
                if let Ok(active_users) =
                    emby_db::repo::scrobble::list_active_user_ids(&state.db).await
                {
                    state.sync_scrobble_active_users(active_users);
                }
                return Err(ScrobbleClientError::ReauthRequired(msg));
            }
        }

        if !status.is_success() {
            return Err(ScrobbleClientError::http_failure(status, &body_text));
        }

        let token: UpstreamTokenResponse =
            serde_json::from_str(&body_text).map_err(|err| ScrobbleClientError::Upstream {
                status: Some(status.as_u16()),
                message: format!("Invalid refreshed token payload: {err}"),
            })?;
        let new_expires_at = compute_token_expiry(token.created_at, token.expires_in);

        emby_db::repo::scrobble::update_tokens_if_refresh_matches(
            &state.db,
            user_id,
            provider.as_str(),
            current.binding_version,
            &current.refresh_token,
            &token.access_token,
            &token.refresh_token,
            new_expires_at,
        )
        .await
        .map_err(Into::into)
    }

    // ── Core Authorized Request Execution ────────────────────────

    async fn authorized_request(
        &self,
        ctx: ScrobbleRequestContext<'_>,
        method: Method,
        path_and_query: &str,
        body: Option<&Value>,
        if_none_match: Option<&str>,
        cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<(StatusCode, reqwest::header::HeaderMap, String), ScrobbleClientError> {
        let client = self.http_client(ctx.state).await?;
        self.authorized_request_with_source(
            &client,
            AccountBindingSource::Db(ctx),
            method,
            path_and_query,
            body,
            if_none_match,
            cancel_rx,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn authorized_request_with_source(
        &self,
        client: &reqwest::Client,
        binding: AccountBindingSource<'_>,
        method: Method,
        path_and_query: &str,
        body: Option<&Value>,
        if_none_match: Option<&str>,
        mut cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<(StatusCode, reqwest::header::HeaderMap, String), ScrobbleClientError> {
        let user_id = binding.user_id();
        let provider = binding.provider();
        let rate_wait_budget = binding.rate_wait_budget();
        let is_write = method != Method::GET;
        let mut account = binding.load_bound_account().await?;

        if account.token_expires_at
            <= Utc::now() + ChronoDuration::seconds(TOKEN_PREEMPTIVE_REFRESH_MARGIN_SECS)
            && let Some(ctx) = binding.db_context()
        {
            account = self
                .refresh_account_token(ctx, None, cancel_rx.as_deref_mut())
                .await?;
        }

        let client_id = self.require_client_id(provider)?;
        let url = format!("{}{}", self.api_base_url(provider), path_and_query);
        let mut refreshed_on_401 = false;
        let mut transient_retries = 0usize;
        let mut rate_limit_retries = 0usize;
        let mut must_reverify_binding = false;

        loop {
            if is_cancelled(cancel_rx.as_deref()) {
                return Err(ScrobbleClientError::Cancelled);
            }

            let wait_deadline = Instant::now() + rate_wait_budget;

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
                let rate_key = KeyedRateLimiter::rate_key(
                    provider,
                    user_id,
                    account.remote_username.as_deref(),
                );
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
                        // Re-verify account binding after sleeping on rate-limit
                        // or 429 Retry-After cooldown before reserving or sending.
                        account = binding.load_bound_account().await?;
                        must_reverify_binding = false;
                    }
                }
            };

            if must_reverify_binding {
                account = binding.load_bound_account().await?;
                must_reverify_binding = false;
            }
            let rate_key =
                KeyedRateLimiter::rate_key(provider, user_id, account.remote_username.as_deref());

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
                        must_reverify_binding = true;
                        continue;
                    }
                    return Err(ScrobbleClientError::transport(err));
                }
            };

            let status = resp.status();
            let headers = resp.headers().clone();

            if status == StatusCode::UNAUTHORIZED
                && !refreshed_on_401
                && let Some(ctx) = binding.db_context()
            {
                refreshed_on_401 = true;
                let failed_token = account.access_token.clone();
                account = self
                    .refresh_account_token(ctx, Some(&failed_token), cancel_rx.as_deref_mut())
                    .await?;
                continue;
            }

            if status == StatusCode::TOO_MANY_REQUESTS {
                let retry_after = parse_retry_after(&headers);
                self.rate_limiter
                    .record_retry_after(&rate_key, retry_after)
                    .await;
                if rate_limit_retries < 2 && retry_after <= rate_wait_budget {
                    rate_limit_retries += 1;
                    must_reverify_binding = true;
                    continue;
                }
                return Err(ScrobbleClientError::RateLimited { retry_after });
            }

            if status.is_server_error() && transient_retries < TRANSIENT_RETRY_DELAYS.len() {
                let delay = TRANSIENT_RETRY_DELAYS[transient_retries];
                transient_retries += 1;
                sleep_cancellable(delay, cancel_rx.as_deref_mut()).await?;
                must_reverify_binding = true;
                continue;
            }

            let text = resp.text().await.unwrap_or_default();
            return Ok((status, headers, text));
        }
    }

    // ── Scrobble & Write Sync Endpoints ──────────────────────────

    pub(crate) async fn scrobble(
        &self,
        ctx: ScrobbleRequestContext<'_>,
        action_path: &str,
        payload: &Value,
    ) -> Result<ScrobbleActionResult, ScrobbleClientError> {
        let path = format!("/scrobble/{action_path}");
        let (status, _, text) = self
            .authorized_request(ctx, Method::POST, &path, Some(payload), None, None)
            .await?;

        if status == StatusCode::CONFLICT {
            return Ok(ScrobbleActionResult {
                action: "duplicate".into(),
                duplicate: true,
                progress_too_low: false,
            });
        }
        if status == StatusCode::UNPROCESSABLE_ENTITY && is_progress_too_low_response(&text) {
            return Ok(ScrobbleActionResult {
                action: "progress_too_low".into(),
                duplicate: false,
                progress_too_low: true,
            });
        }
        ensure_success(status, &text)?;
        let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let action = parsed
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or(action_path)
            .to_string();
        Ok(ScrobbleActionResult {
            action,
            duplicate: false,
            progress_too_low: false,
        })
    }

    async fn post_sync_write(
        &self,
        ctx: ScrobbleRequestContext<'_>,
        path: &str,
        payload: &Value,
        cancel_rx: Option<&mut watch::Receiver<bool>>,
        handle_favorites_limit: bool,
    ) -> Result<SyncWriteCounts, ScrobbleClientError> {
        let (status, _, text) = self
            .authorized_request(ctx, Method::POST, path, Some(payload), None, cancel_rx)
            .await?;
        if handle_favorites_limit && status.as_u16() == 420 {
            return Err(ScrobbleClientError::FavoritesLimitExceeded);
        }
        ensure_success(status, &text)?;
        Ok(parse_sync_write_counts(&text))
    }

    pub(crate) async fn sync_history(
        &self,
        ctx: ScrobbleRequestContext<'_>,
        remove: bool,
        payload: &Value,
        cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<SyncWriteCounts, ScrobbleClientError> {
        let path = if remove {
            "/sync/history/remove"
        } else {
            "/sync/history"
        };
        self.post_sync_write(ctx, path, payload, cancel_rx, false)
            .await
    }

    pub(crate) async fn sync_favorites(
        &self,
        ctx: ScrobbleRequestContext<'_>,
        remove: bool,
        payload: &Value,
    ) -> Result<SyncWriteCounts, ScrobbleClientError> {
        let path = if remove {
            "/sync/favorites/remove"
        } else {
            "/sync/favorites"
        };
        self.post_sync_write(ctx, path, payload, None, true).await
    }

    pub(crate) async fn sync_collection_add(
        &self,
        ctx: ScrobbleRequestContext<'_>,
        payload: &Value,
        cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<SyncWriteCounts, ScrobbleClientError> {
        if !ctx.provider.supports_collection() {
            return Err(ScrobbleClientError::Unsupported(
                "DuckLog 不支持 /sync/collection".into(),
            ));
        }
        self.post_sync_write(ctx, "/sync/collection", payload, cancel_rx, false)
            .await
    }

    // ── Read Sync Endpoints (Explicit Pagination + Conditional ETag) ─

    pub(crate) async fn get_last_activities(
        &self,
        ctx: ScrobbleRequestContext<'_>,
        cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<Option<LastActivitiesSnapshot>, ScrobbleClientError> {
        let (status, _, text) = self
            .authorized_request(
                ctx,
                Method::GET,
                "/sync/last_activities",
                None,
                None,
                cancel_rx,
            )
            .await?;
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        ensure_success(status, &text)?;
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
        }))
    }

    /// Fetches all pages of `/sync/watched/movies`.
    pub(crate) async fn get_watched_movies(
        &self,
        ctx: ScrobbleRequestContext<'_>,
        saved_etags: Option<&serde_json::Map<String, Value>>,
        cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<ConditionalFetch<WatchedSnapshot<RemoteWatchedMovie>>, ScrobbleClientError> {
        let raw_fetch = self
            .fetch_paginated_json_array(ctx, "/sync/watched/movies", None, saved_etags, cancel_rx)
            .await?;
        Ok(raw_fetch.map(parse_watched_movies))
    }

    /// Fetches all pages of `/sync/watched/shows` (with `extended=progress` on
    /// Trakt). Missing episode detail makes the snapshot incomplete.
    pub(crate) async fn get_watched_shows(
        &self,
        ctx: ScrobbleRequestContext<'_>,
        saved_etags: Option<&serde_json::Map<String, Value>>,
        cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<ConditionalFetch<WatchedSnapshot<RemoteWatchedEpisode>>, ScrobbleClientError> {
        let extra_query = ctx
            .provider
            .watched_shows_requires_progress_extended()
            .then_some("extended=progress");
        let raw_fetch = self
            .fetch_paginated_json_array(
                ctx,
                "/sync/watched/shows",
                extra_query,
                saved_etags,
                cancel_rx,
            )
            .await?;
        Ok(raw_fetch.map(parse_watched_shows))
    }

    pub(crate) async fn get_playback_items(
        &self,
        ctx: ScrobbleRequestContext<'_>,
        media_type: &str,
        saved_etags: Option<&serde_json::Map<String, Value>>,
        cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<ConditionalFetch<Vec<RemotePlaybackItem>>, ScrobbleClientError> {
        let base_path = format!("/sync/playback/{media_type}");
        let raw_fetch = self
            .fetch_paginated_json_array(ctx, &base_path, None, saved_etags, cancel_rx)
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
                                episode_ids: ExternalMediaIds::default(),
                                progress,
                                paused_at,
                            });
                        }
                    } else {
                        let show_ids =
                            parse_remote_ids(item.get("show").and_then(|s| s.get("ids")));
                        let ep_obj = item.get("episode");
                        let season = ep_obj
                            .and_then(|e| e.get("season"))
                            .and_then(Value::as_i64)
                            .map(|v| v as i32);
                        let number = ep_obj
                            .and_then(|e| e.get("number"))
                            .and_then(Value::as_i64)
                            .map(|v| v as i32);
                        let episode_ids = parse_remote_ids(ep_obj.and_then(|e| e.get("ids")));
                        if !show_ids.is_empty()
                            && ((season.is_some() && number.is_some()) || !episode_ids.is_empty())
                        {
                            out.push(RemotePlaybackItem {
                                is_movie: false,
                                ids: show_ids,
                                season,
                                number,
                                episode_ids,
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

    async fn get_collection_ids(
        &self,
        ctx: ScrobbleRequestContext<'_>,
        path: &str,
        item_key: &str,
        label: &str,
        cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<Vec<ExternalMediaIds>, ScrobbleClientError> {
        if !ctx.provider.supports_collection() {
            return Ok(Vec::new());
        }
        let fetched = self
            .fetch_paginated_json_array(ctx, path, None, None, cancel_rx)
            .await?;
        let ConditionalFetch::Data { items, .. } = fetched else {
            return Err(ScrobbleClientError::IncompleteSnapshot(format!(
                "Collection {label} returned unexpected 304"
            )));
        };
        Ok(items
            .iter()
            .filter_map(|item| {
                let ids = parse_remote_ids(item.get(item_key).and_then(|entry| entry.get("ids")));
                (!ids.is_empty()).then_some(ids)
            })
            .collect())
    }

    /// Fetches full Trakt collection movie IDs (never uses `If-None-Match` so
    /// Push Diff always compares against a complete snapshot).
    pub(crate) async fn get_collection_movies(
        &self,
        ctx: ScrobbleRequestContext<'_>,
        cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<Vec<ExternalMediaIds>, ScrobbleClientError> {
        self.get_collection_ids(ctx, "/sync/collection/movies", "movie", "movies", cancel_rx)
            .await
    }

    pub(crate) async fn get_collection_shows(
        &self,
        ctx: ScrobbleRequestContext<'_>,
        cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<Vec<ExternalMediaIds>, ScrobbleClientError> {
        self.get_collection_ids(ctx, "/sync/collection/shows", "show", "shows", cancel_rx)
            .await
    }

    async fn fetch_paginated_json_array(
        &self,
        ctx: ScrobbleRequestContext<'_>,
        base_path: &str,
        extra_query: Option<&str>,
        saved_etags: Option<&serde_json::Map<String, Value>>,
        mut cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<ConditionalFetch<Vec<Value>>, ScrobbleClientError> {
        // Mixed or unprovable coverage consumes the only set of validators.
        // A 304 on the unconditional pass is always an error.
        let mut validators = saved_etags;
        'attempt: loop {
            let mut pagination = Pagination::default();
            let mut items = Vec::new();
            let mut etags = Vec::new();
            let mut not_modified = None;
            for page in 1..=MAX_SYNC_PAGES {
                let path = build_paginated_path(base_path, extra_query, page, SYNC_PAGE_LIMIT);
                let validator = saved_validator(validators, &path);
                let (status, headers, text) = self
                    .authorized_request(
                        ctx,
                        Method::GET,
                        &path,
                        None,
                        validator,
                        cancel_rx.as_deref_mut(),
                    )
                    .await?;

                if status == StatusCode::UNAUTHORIZED {
                    return Err(ScrobbleClientError::ReauthRequired("令牌校验失败".into()));
                }
                let unchanged = status == StatusCode::NOT_MODIFIED;
                if !unchanged && status != StatusCode::OK {
                    return Err(ScrobbleClientError::http_failure(status, &text));
                }
                if not_modified.is_some_and(|previous| previous != unchanged)
                    && validators.take().is_some()
                {
                    continue 'attempt;
                }
                not_modified = Some(unchanged);
                pagination.observe(page, &headers)?;
                if unchanged && validator.is_none() {
                    return Err(ScrobbleClientError::IncompleteSnapshot(format!(
                        "{base_path} 第 {page} 页无条件请求收到 304"
                    )));
                }
                if unchanged {
                    // A page ETag says nothing about the rest of the category.
                    // Earlier imports may have saved only some page ETags.
                    let next =
                        build_paginated_path(base_path, extra_query, page + 1, SYNC_PAGE_LIMIT);
                    let next_saved = saved_validator(validators, &next).is_some();
                    match pagination.pages {
                        Some(total) if page < total && next_saved => continue,
                        Some(total) if page >= total && !next_saved => {
                            return Ok(ConditionalFetch::NotModified);
                        }
                        _ => {
                            validators = None;
                            continue 'attempt;
                        }
                    }
                }

                if let Some(etag) = headers
                    .get(reqwest::header::ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    etags.push((path, etag.to_string()));
                }
                let rows: Vec<Value> = serde_json::from_str(&text).map_err(|err| {
                    ScrobbleClientError::IncompleteSnapshot(format!(
                        "{base_path} 第 {page} 页 JSON 解析失败: {err}"
                    ))
                })?;
                let len = rows.len();
                if len == 0 && pagination.pages.is_some_and(|n| n > 1) {
                    return Err(ScrobbleClientError::IncompleteSnapshot(format!(
                        "{base_path} 第 {page} 页意外为空"
                    )));
                }
                items.extend(rows);
                if pagination.has_more(page, len, items.len()) {
                    continue;
                }
                pagination.validate_total(items.len())?;
                return Ok(ConditionalFetch::Data { items, etags });
            }
            return Err(ScrobbleClientError::IncompleteSnapshot(format!(
                "{base_path} 超过最大分页上限 ({MAX_SYNC_PAGES})"
            )));
        }
    }
}

pub(super) fn compute_token_expiry(created_at: Option<i64>, expires_in: i64) -> DateTime<Utc> {
    let base = created_at
        .and_then(|ts| DateTime::<Utc>::from_timestamp(ts, 0))
        .unwrap_or_else(Utc::now);
    base + ChronoDuration::seconds(expires_in.max(60))
}

pub(super) fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Duration {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&secs| secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_RETRY_AFTER)
}

fn ensure_success(status: StatusCode, body: &str) -> Result<(), ScrobbleClientError> {
    if status == StatusCode::UNAUTHORIZED {
        return Err(ScrobbleClientError::ReauthRequired("令牌校验失败".into()));
    }
    if !status.is_success() {
        return Err(ScrobbleClientError::http_failure(status, body));
    }
    Ok(())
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
        async fn reserve(limiter: Arc<KeyedRateLimiter>) -> Result<(), ScrobbleClientError> {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match limiter.try_reserve_write_now("k", deadline).await? {
                    None => return Ok(()),
                    Some(wait) => tokio::time::sleep(wait).await,
                }
            }
        }
        let start = Instant::now();
        let (r1, r2, r3) = tokio::join!(
            reserve(Arc::clone(&limiter)),
            reserve(Arc::clone(&limiter)),
            reserve(Arc::clone(&limiter)),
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
            .try_reserve_write_now("acct", Instant::now() + Duration::from_secs(30))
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
    fn success_check_distinguishes_auth_from_sanitized_http_errors() {
        assert!(ensure_success(StatusCode::NO_CONTENT, "").is_ok());
        assert!(matches!(
            ensure_success(StatusCode::UNAUTHORIZED, "expired"),
            Err(ScrobbleClientError::ReauthRequired(_))
        ));
        assert!(matches!(
            ensure_success(StatusCode::BAD_GATEWAY, " bad\nresponse "),
            Err(ScrobbleClientError::Upstream { status: Some(502), message })
                if message == "bad response"
        ));
    }

    #[test]
    fn upstream_auth_error_never_maps_to_http_401() {
        let api_err = ScrobbleClientError::ReauthRequired("expired".into()).into_api_error();
        assert!(matches!(
            api_err,
            AppError::PlainText {
                status: StatusCode::CONFLICT,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn retry_after_429_aborts_before_sending_retry_when_account_binding_changes_or_disconnects()
     {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let observed_requests = Arc::new(AtomicUsize::new(0));
        let observed_for_server = Arc::clone(&observed_requests);

        // Mock upstream Trakt endpoint: 1st request returns 429 Retry-After: 1;
        // 2nd request (only expected for the unchanged-binding control case) returns 200 OK.
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let count = observed_for_server.fetch_add(1, Ordering::SeqCst) + 1;
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let response = if count == 1 || count == 2 {
                    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 18\r\nConnection: close\r\n\r\n{\"action\":\"start\"}"
                };
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let make_account = |binding_version: i64| UserScrobbleAccountRow {
            user_id: Uuid::new_v4(),
            provider: "trakt".into(),
            enabled: true,
            remote_username: Some("alice".into()),
            access_token: "token-v1".into(),
            refresh_token: "refresh-v1".into(),
            token_expires_at: Utc::now() + ChronoDuration::hours(24),
            scrobble_enabled: true,
            sync_manual_playstate: true,
            sync_favorites: false,
            sync_collection: false,
            import_watched_enabled: true,
            import_playback_progress: true,
            skip_unwatched_import: false,
            excluded_library_ids: Vec::new(),
            binding_version,
            last_activities: json!({}),
            last_etags: json!({}),
            last_sync_at: None,
            last_error: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };

        let mut overrides = ScrobbleRuntimeOverrides::default();
        overrides.endpoints.insert(
            ScrobbleProvider::Trakt,
            crate::scrobble::provider::ScrobbleEndpointOverride {
                api_base_url: format!("http://{addr}"),
                auth_base_url: format!("http://{addr}"),
                client_id: Some("test-client-id".into()),
            },
        );
        overrides.write_spacing = Some(Duration::from_millis(10));
        let client = ScrobbleClient::new(overrides);
        let http = reqwest::Client::new();

        // 1. Account binding_version increments (user switched/re-bound account) during 429 Retry-After sleep.
        let load_calls = AtomicUsize::new(0);
        let user_a = Uuid::new_v4();
        let expected_version = 7_i64;
        let load_stale = || {
            let call = load_calls.fetch_add(1, Ordering::SeqCst);
            let current_version = if call == 0 {
                expected_version
            } else {
                expected_version + 1
            };
            if current_version != expected_version {
                return Err(ScrobbleClientError::StaleBinding);
            }
            Ok(UserScrobbleAccountRow {
                user_id: user_a,
                ..make_account(current_version)
            })
        };
        let err = client
            .authorized_request_with_source(
                &http,
                AccountBindingSource::Mock {
                    user_id: user_a,
                    provider: ScrobbleProvider::Trakt,
                    rate_wait_budget: Duration::from_secs(5),
                    load: &load_stale,
                },
                Method::POST,
                "/scrobble/start",
                Some(&json!({"progress": 10.0})),
                None,
                None,
            )
            .await
            .expect_err("must abort retry when binding_version changed during 429 sleep");
        assert!(
            matches!(err, ScrobbleClientError::StaleBinding),
            "expected StaleBinding, got {err:?}"
        );
        assert_eq!(
            observed_requests.load(Ordering::SeqCst),
            1,
            "retried HTTP request must NEVER be sent after account binding changed"
        );

        // 2. Account unbound/disconnected during 429 Retry-After sleep.
        let disconnect_calls = AtomicUsize::new(0);
        let user_b = Uuid::new_v4();
        let load_disconnected = || {
            let call = disconnect_calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                Ok(UserScrobbleAccountRow {
                    user_id: user_b,
                    remote_username: Some("bob".into()),
                    ..make_account(1)
                })
            } else {
                Err(ScrobbleClientError::AccountDisconnected)
            }
        };
        let err2 = client
            .authorized_request_with_source(
                &http,
                AccountBindingSource::Mock {
                    user_id: user_b,
                    provider: ScrobbleProvider::Trakt,
                    rate_wait_budget: Duration::from_secs(5),
                    load: &load_disconnected,
                },
                Method::POST,
                "/scrobble/start",
                Some(&json!({"progress": 25.0})),
                None,
                None,
            )
            .await
            .expect_err("must abort retry when account unbound during 429 sleep");
        assert!(
            matches!(err2, ScrobbleClientError::AccountDisconnected),
            "expected AccountDisconnected, got {err2:?}"
        );
        assert_eq!(
            observed_requests.load(Ordering::SeqCst),
            2,
            "retried HTTP request must NEVER be sent after account disconnected"
        );

        server.abort();
    }

    #[test]
    fn recognizes_trakt_422_progress_too_low_response_only() {
        assert!(super::is_progress_too_low_response(
            r#"{"error":"progress_too_low"}"#
        ));
        assert!(super::is_progress_too_low_response(
            r#"{"error":"PROGRESS_TOO_LOW","description":"progress < 1%"}"#
        ));
        assert!(!super::is_progress_too_low_response(
            r#"{"error":"validation_failed"}"#
        ));
        assert!(!super::is_progress_too_low_response("not json"));
    }
}
