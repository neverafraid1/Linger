use dashmap::DashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, watch};
use uuid::Uuid;

use super::client::{ScrobbleClientError, is_cancelled, sleep_cancellable};
use super::provider::ScrobbleProvider;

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
