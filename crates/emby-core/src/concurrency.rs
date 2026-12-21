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

use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use tokio::sync::Mutex as AsyncMutex;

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
    locks: StdMutex<HashMap<K, Weak<AsyncMutex<()>>>>,
    prune_threshold: usize,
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
            locks: StdMutex::new(HashMap::new()),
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
        if let Some(existing) = locks.get(&key).and_then(Weak::upgrade) {
            return existing;
        }
        if locks.len() >= self.prune_threshold {
            locks.retain(|_, lock| lock.strong_count() > 0);
        }
        let lock = Arc::new(AsyncMutex::new(()));
        locks.insert(key, Arc::downgrade(&lock));
        lock
    }

    /// Number of currently live (upgradable) locks tracked in the table.
    pub fn active_count(&self) -> usize {
        let locks = self
            .locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        locks
            .values()
            .filter(|lock| lock.strong_count() > 0)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::{InflightClaimSet, KeyedAsyncLocks};
    use std::sync::Arc;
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
}
