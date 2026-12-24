//! Reusable cancel-safe and panic-safe concurrency primitives.
//!
//! Async HTTP handlers can be dropped at any `.await` point when a client
//! disconnects or aborts a request. Tracking in-flight state via RAII `Drop`
//! guards and weak keyed locks ensures permits, deduplication claims, and lock
//! table entries can never leak on cancellation or task panics.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use tokio::sync::{Mutex as AsyncMutex, Notify};

/// Tracks keys that currently have an in-flight background or asynchronous
/// operation, preventing duplicate concurrent work for the same key.
///
/// Claims are owned by an [`InflightGuard`] that automatically removes the key
/// when dropped (normal completion, early return, future cancellation, or task
/// panic).
pub struct InflightClaimSet<K>
where
    K: Eq + Hash,
{
    claims: Arc<DashMap<K, u64>>,
    next_token: AtomicU64,
}

impl<K> Default for InflightClaimSet<K>
where
    K: Eq + Hash,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<K> InflightClaimSet<K>
where
    K: Eq + Hash,
{
    pub fn new() -> Self {
        Self {
            claims: Arc::new(DashMap::new()),
            next_token: AtomicU64::new(1),
        }
    }

    /// Attempt to claim exclusive in-flight ownership of `key`.
    /// Returns `Some(InflightGuard)` if the key was unclaimed, or `None` if an
    /// active guard already owns it.
    pub fn try_claim(&self, key: K) -> Option<InflightGuard<K>>
    where
        K: Clone,
    {
        match self.claims.entry(key.clone()) {
            Entry::Occupied(_) => None,
            Entry::Vacant(slot) => {
                let token = self.next_token.fetch_add(1, Ordering::Relaxed);
                slot.insert(token);
                Some(InflightGuard {
                    key,
                    token,
                    claims: Arc::clone(&self.claims),
                })
            }
        }
    }

    pub fn is_claimed(&self, key: &K) -> bool {
        self.claims.contains_key(key)
    }

    pub fn len(&self) -> usize {
        self.claims.len()
    }

    pub fn is_empty(&self) -> bool {
        self.claims.is_empty()
    }
}

/// RAII guard representing an active claim in an [`InflightClaimSet`].
/// Dropping the guard immediately releases the key, even on cancellation or
/// panic.
pub struct InflightGuard<K>
where
    K: Eq + Hash,
{
    key: K,
    token: u64,
    claims: Arc<DashMap<K, u64>>,
}

impl<K> Drop for InflightGuard<K>
where
    K: Eq + Hash,
{
    fn drop(&mut self) {
        self.claims
            .remove_if(&self.key, |_, current| *current == self.token);
    }
}

/// Per-key asynchronous locks backed by weak references.
///
/// Concurrent callers for the same key share the same `Arc<tokio::sync::Mutex<()>>`
/// and serialize cleanly. Once all callers drop their `Arc` (including via
/// request cancellation or panic), the entry expires automatically and is
/// pruned on subsequent accesses—no manual post-await cleanup is needed.
pub struct KeyedAsyncLocks<K>
where
    K: Eq + Hash,
{
    locks: StdMutex<LockTable<K>>,
    prune_threshold: usize,
}

struct LockTable<K> {
    entries: HashMap<K, Weak<AsyncMutex<()>>>,
    next_prune_at: usize,
}

impl<K> Default for KeyedAsyncLocks<K>
where
    K: Eq + Hash,
{
    fn default() -> Self {
        Self::with_prune_threshold(256)
    }
}

impl<K> KeyedAsyncLocks<K>
where
    K: Eq + Hash,
{
    pub fn with_prune_threshold(prune_threshold: usize) -> Self {
        Self {
            locks: StdMutex::new(LockTable {
                entries: HashMap::new(),
                next_prune_at: prune_threshold.max(1),
            }),
            prune_threshold: prune_threshold.max(1),
        }
    }

    /// Obtain or create the shared async mutex for `key`.
    /// The internal map lock is held only for the in-memory lookup/insert and
    /// never across an `.await`.
    pub fn lock_for(&self, key: K) -> Arc<AsyncMutex<()>> {
        let mut locks = self
            .locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = locks.entries.get(&key).and_then(Weak::upgrade) {
            return existing;
        }
        if locks.entries.len() >= locks.next_prune_at {
            locks.entries.retain(|_, lock| lock.strong_count() > 0);
            let next = locks
                .entries
                .len()
                .saturating_mul(2)
                .max(self.prune_threshold);
            // HashMap::retain visits empty buckets too. Release excess capacity
            // when a large burst subsides so later small sweeps stay cheap.
            if locks.entries.capacity() > next.saturating_mul(2) {
                locks.entries.shrink_to(next);
            }
            locks.next_prune_at = next;
        }
        let lock = Arc::new(AsyncMutex::new(()));
        locks.entries.insert(key, Arc::downgrade(&lock));
        lock
    }

    /// Number of currently live (upgradable) locks tracked in the table.
    pub fn active_count(&self) -> usize {
        let locks = self
            .locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        locks
            .entries
            .values()
            .filter(|lock| lock.strong_count() > 0)
            .count()
    }
}

#[derive(Debug)]
struct DynamicGateState {
    active: usize,
    limit: usize,
}

/// Process-wide async concurrency gate whose maximum concurrency limit can be
/// adjusted live at runtime (e.g. from the WebUI Media Enhancements page)
/// without restarting the server or leaking permits on cancellation/panic.
pub struct DynamicGate {
    state: StdMutex<DynamicGateState>,
    notify: Notify,
}

impl DynamicGate {
    pub fn new(limit: usize) -> Self {
        Self {
            state: StdMutex::new(DynamicGateState {
                active: 0,
                limit: limit.max(1),
            }),
            notify: Notify::new(),
        }
    }

    pub fn limit(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .limit
    }

    pub fn active(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active
    }

    /// Update the maximum concurrency limit. If capacity increased, wakes all
    /// waiting tasks so newly available slots are claimed immediately.
    pub fn set_limit(&self, new_limit: usize) {
        let new_limit = new_limit.max(1);
        let grew = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let prev = state.limit;
            state.limit = new_limit;
            new_limit > prev
        };
        if grew {
            self.notify.notify_waiters();
        }
    }

    /// Non-blocking permit acquisition: succeeds immediately when `active < limit`.
    pub fn try_acquire(self: &Arc<Self>) -> Option<DynamicGatePermit> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.active < state.limit {
            state.active += 1;
            Some(DynamicGatePermit {
                gate: Arc::clone(self),
            })
        } else {
            None
        }
    }

    /// Acquire one execution permit, waiting until `active < limit`.
    /// Cancel-safe: dropping the future before completion leaves `active` unchanged,
    /// and dropping the returned [`DynamicGatePermit`] immediately releases the slot.
    pub async fn acquire(self: &Arc<Self>) -> DynamicGatePermit {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if let Some(permit) = self.try_acquire() {
                return permit;
            }

            notified.await;
        }
    }

    /// Acquire one execution permit, returning `None` if `timeout` elapses first.
    pub async fn acquire_with_timeout(
        self: &Arc<Self>,
        timeout: Duration,
    ) -> Option<DynamicGatePermit> {
        tokio::time::timeout(timeout, self.acquire()).await.ok()
    }
}

/// RAII permit acquired from [`DynamicGate`].
pub struct DynamicGatePermit {
    gate: Arc<DynamicGate>,
}

impl Drop for DynamicGatePermit {
    fn drop(&mut self) {
        {
            let mut state = self
                .gate
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.active = state.active.saturating_sub(1);
        }
        self.gate.notify.notify_one();
    }
}

/// Process-wide pacer enforcing a minimum interval between remote STRM probe
/// starts. Callers MUST acquire execution permits first and call [`pace`]
/// right before opening the remote stream so queued tasks cannot pile up and
/// burst once permits free up.
#[derive(Default)]
pub struct RemoteStrmThrottle {
    last_start: AsyncMutex<Option<Instant>>,
}

impl RemoteStrmThrottle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Wait until at least `interval_ms` has elapsed since the previous remote
    /// STRM probe actually started, then record the real start timestamp.
    pub async fn pace(&self, interval_ms: u64) {
        if interval_ms == 0 {
            return;
        }
        let interval = Duration::from_millis(interval_ms);
        let mut last = self.last_start.lock().await;
        if let Some(prev) = *last {
            let elapsed = prev.elapsed();
            if elapsed < interval {
                tokio::time::sleep(interval - elapsed).await;
            }
        }
        *last = Some(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::{DynamicGate, InflightClaimSet, KeyedAsyncLocks, RemoteStrmThrottle};
    use std::sync::Arc;
    use std::time::Instant;
    use tokio::sync::oneshot;

    #[test]
    fn inflight_claim_deduplicates_and_releases_on_drop() {
        let claims = InflightClaimSet::new();
        let first = claims.try_claim("item-1").expect("initial claim succeeds");
        assert!(claims.is_claimed(&"item-1"));
        assert!(claims.try_claim("item-1").is_none());

        drop(first);
        assert!(!claims.is_claimed(&"item-1"));
        assert!(claims.is_empty());

        let second = claims
            .try_claim("item-1")
            .expect("claim succeeds again after drop");
        assert_eq!(claims.len(), 1);
        drop(second);
    }

    #[tokio::test]
    async fn inflight_claim_releases_automatically_on_task_panic() {
        let claims = Arc::new(InflightClaimSet::new());
        let guard = claims.try_claim(42_u64).unwrap();
        let handle = tokio::spawn(async move {
            let _guard = guard;
            panic!("simulated background task panic");
        });
        assert!(handle.await.is_err());
        assert!(!claims.is_claimed(&42_u64));
        assert!(claims.try_claim(42_u64).is_some());
    }

    #[test]
    fn live_lock_bursts_double_the_prune_threshold_and_reclaim_dead_keys() {
        let locks = KeyedAsyncLocks::default();
        let live: Vec<_> = (0..1000).map(|key| locks.lock_for(key)).collect();
        assert_eq!(locks.active_count(), 1000);
        assert_eq!(locks.locks.lock().unwrap().next_prune_at, 1024);
        drop(live);
        for key in 1000..1025 {
            drop(locks.lock_for(key));
        }
        let table = locks.locks.lock().unwrap();
        assert_eq!(table.entries.len(), 1);
        assert_eq!(table.next_prune_at, 256);
    }

    #[tokio::test]
    async fn keyed_async_locks_coalesce_and_prune_dead_entries() {
        let locks = Arc::new(KeyedAsyncLocks::with_prune_threshold(4));
        let first = locks.lock_for("same-key".to_string());
        let second = locks.lock_for("same-key".to_string());
        assert!(Arc::ptr_eq(&first, &second));

        let first_guard = first.lock().await;
        let (entered_tx, mut entered_rx) = oneshot::channel();
        tokio::spawn(async move {
            let _second_guard = second.lock().await;
            let _ = entered_tx.send(());
        });
        tokio::task::yield_now().await;
        assert!(entered_rx.try_recv().is_err());

        drop(first_guard);
        assert!(entered_rx.await.is_ok());

        drop(first);
        // Trigger threshold pruning with transient keys.
        for idx in 0..8 {
            let _temp = locks.lock_for(format!("transient-{idx}"));
        }
        assert_eq!(locks.active_count(), 0);
    }

    #[tokio::test]
    async fn dynamic_gate_enforces_and_resizes_live_limits() {
        let gate = Arc::new(DynamicGate::new(1));
        let p1 = gate.acquire().await;
        assert_eq!(gate.active(), 1);

        let gate_clone = Arc::clone(&gate);
        let (entered_tx, mut entered_rx) = oneshot::channel();
        let waiter = tokio::spawn(async move {
            let _p2 = gate_clone.acquire().await;
            let _ = entered_tx.send(());
        });
        tokio::task::yield_now().await;
        assert!(entered_rx.try_recv().is_err());

        // Raising the limit wakes the blocked waiter immediately.
        gate.set_limit(2);
        assert!(entered_rx.await.is_ok());
        waiter.await.unwrap();
        assert_eq!(gate.active(), 1);

        // Lowering limit while active > new_limit stays safe until release.
        gate.set_limit(1);
        drop(p1);
        assert_eq!(gate.active(), 0);
    }

    #[tokio::test]
    async fn remote_strm_throttle_enforces_minimum_gap_between_starts() {
        let throttle = RemoteStrmThrottle::new();
        let start = Instant::now();
        throttle.pace(40).await;
        throttle.pace(40).await;
        assert!(start.elapsed() >= std::time::Duration::from_millis(35));
    }
}
