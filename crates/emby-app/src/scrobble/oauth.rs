//! Device authorization, polling backoff, and revocation.
use dashmap::mapref::entry::Entry;
use emby_core::state::AppState;
use emby_dto::admin::ScrobbleDevicePollStatus as PollStatus;
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tracing::{debug, warn};
use uuid::Uuid;

use super::client::{
    DeviceCodeStartDto, DevicePollResultDto, ScrobbleClient, ScrobbleClientError,
    UpstreamOAuthError, UpstreamTokenResponse, compute_token_expiry, parse_retry_after,
};
use super::provider::ScrobbleProvider;

const DEVICE_CODE_REUSE_WINDOW: Duration = Duration::from_secs(5);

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

impl ScrobbleClient {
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
                .map_err(ScrobbleClientError::transport)?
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
            return Err(ScrobbleClientError::http_failure(status, &body));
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
        // Serialize replacement with the success path's check and token write.
        let lock = self.account_locks.lock_for((user_id, provider));
        let _guard = lock.lock().await;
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
            let Entry::Occupied(mut slot) = self.pending_flows.entry((user_id, provider)) else {
                return Ok(DevicePollResultDto {
                    status: PollStatus::NotFound,
                    interval: 5,
                    remote_username: None,
                    error: Some("设备码会话不存在，请重新发起授权".into()),
                });
            };
            if now >= slot.get().expires_at {
                let interval = slot.remove().interval_secs;
                return Ok(DevicePollResultDto {
                    status: PollStatus::Expired,
                    interval,
                    remote_username: None,
                    error: Some("设备码已过期，请重新获取".into()),
                });
            }
            let entry = slot.get_mut();
            if now < entry.next_poll_at {
                return Ok(DevicePollResultDto {
                    status: PollStatus::Pending,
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
                .map_err(ScrobbleClientError::transport)?
        };

        let status = resp.status();
        let headers = resp.headers().clone();
        let body_text = resp.text().await.unwrap_or_default();

        if status != StatusCode::OK {
            return self.apply_device_poll_error(
                (user_id, provider),
                &flow,
                status,
                &headers,
                &body_text,
            );
        }

        let token: UpstreamTokenResponse =
            serde_json::from_str(&body_text).map_err(|err| ScrobbleClientError::Upstream {
                status: Some(status.as_u16()),
                message: format!("Invalid token payload: {err}"),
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
                status: PollStatus::NotFound,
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
            status: PollStatus::Authorized,
            interval: flow.interval_secs,
            remote_username,
            error: None,
        })
    }

    /// Match and modify the same entry under one shard lock. The HTTP
    /// response may belong to a device code that has already been replaced.
    fn apply_device_poll_error(
        &self,
        key: (Uuid, ScrobbleProvider),
        flow: &PendingDeviceFlow,
        status: StatusCode,
        headers: &reqwest::header::HeaderMap,
        body: &str,
    ) -> Result<DevicePollResultDto, ScrobbleClientError> {
        let mut slot = match self.pending_flows.entry(key) {
            Entry::Occupied(slot) if slot.get().device_code == flow.device_code => slot,
            _ => {
                return Ok(DevicePollResultDto {
                    status: PollStatus::NotFound,
                    interval: flow.interval_secs,
                    remote_username: None,
                    error: Some("设备码会话已取消或被新会话替代".into()),
                });
            }
        };
        let (result, error) = match status {
            StatusCode::BAD_REQUEST => {
                let code = serde_json::from_str::<UpstreamOAuthError>(body)
                    .map(|e| e.error)
                    .unwrap_or_default();
                match code.as_str() {
                    "" | "authorization_pending" => (PollStatus::Pending, None),
                    "expired_token" => {
                        (PollStatus::Expired, Some("设备码已过期，请重新获取".into()))
                    }
                    _ => (PollStatus::Error, Some(format!("授权失败: {code}"))),
                }
            }
            StatusCode::TOO_MANY_REQUESTS => {
                let interval = slot.get().interval_secs.saturating_add(5);
                slot.get_mut().interval_secs = interval.max(parse_retry_after(headers).as_secs());
                (PollStatus::Pending, None)
            }
            StatusCode::GONE => (PollStatus::Expired, Some("设备码已过期，请重新获取".into())),
            StatusCode::IM_A_TEAPOT => (PollStatus::Denied, Some("用户已拒绝授权".into())),
            StatusCode::NOT_FOUND | StatusCode::CONFLICT => (
                PollStatus::NotFound,
                Some("设备码无效或已被领取，请重新获取".into()),
            ),
            _ => return Err(ScrobbleClientError::http_failure(status, body)),
        };
        let interval = slot.get().interval_secs;
        if result == PollStatus::Pending {
            slot.get_mut().next_poll_at = Instant::now() + Duration::from_secs(interval);
        } else {
            slot.remove();
        }
        Ok(DevicePollResultDto {
            status: result,
            interval,
            remote_username: None,
            error,
        })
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
            .map_err(ScrobbleClientError::transport)?;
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scrobble::provider::ScrobbleRuntimeOverrides;

    #[test]
    fn delayed_poll_errors_do_not_mutate_the_replacement_device_flow() {
        let client = ScrobbleClient::new(ScrobbleRuntimeOverrides::default());
        let key = (Uuid::new_v4(), ScrobbleProvider::Trakt);
        let now = Instant::now();
        let old = PendingDeviceFlow {
            device_code: "old".into(),
            user_code: "abc".into(),
            verification_url: String::new(),
            activate_url: String::new(),
            created_at: now,
            expires_at: now + Duration::from_secs(60),
            interval_secs: 5,
            next_poll_at: now,
        };
        let current = PendingDeviceFlow {
            device_code: "replacement".into(),
            ..old.clone()
        };
        client.pending_flows.insert(key, current.clone());
        for (status, body) in [
            (StatusCode::BAD_REQUEST, r#"{"error":"expired_token"}"#),
            (
                StatusCode::BAD_REQUEST,
                r#"{"error":"authorization_pending"}"#,
            ),
            (StatusCode::BAD_REQUEST, r#"{"error":"access_denied"}"#),
            (StatusCode::TOO_MANY_REQUESTS, ""),
            (StatusCode::GONE, ""),
            (StatusCode::IM_A_TEAPOT, ""),
            (StatusCode::NOT_FOUND, ""),
            (StatusCode::CONFLICT, ""),
        ] {
            let result = client
                .apply_device_poll_error(key, &old, status, &Default::default(), body)
                .unwrap();
            assert_eq!(result.status, PollStatus::NotFound);
            let unchanged = client.pending_flows.get(&key).unwrap();
            assert_eq!(unchanged.device_code, current.device_code);
            assert_eq!(unchanged.next_poll_at, current.next_poll_at);
            assert_eq!(unchanged.interval_secs, current.interval_secs);
        }
    }
}
