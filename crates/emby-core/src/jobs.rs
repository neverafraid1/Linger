//! Cancellation and shutdown coordination for persistent background jobs.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use dashmap::DashMap;
use tokio::sync::{Notify, watch};

pub const SERVER_SHUTDOWN_CODE: &str = "SERVER_SHUTDOWN";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    UserRequested,
    ServerShutdown,
}

impl CancelReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::UserRequested => "USER_REQUESTED",
            Self::ServerShutdown => SERVER_SHUTDOWN_CODE,
        }
    }
}

#[derive(Clone)]
pub struct JobCancellationRegistry {
    entries: Arc<DashMap<String, watch::Sender<Option<CancelReason>>>>,
    shutdown_tx: Arc<watch::Sender<bool>>,
}

impl Default for JobCancellationRegistry {
    fn default() -> Self {
        Self {
            entries: Arc::default(),
            shutdown_tx: Arc::new(watch::channel(false).0),
        }
    }
}

impl JobCancellationRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(
        &self,
        key: impl Into<String>,
    ) -> (watch::Receiver<Option<CancelReason>>, JobCancelGuard) {
        let key = key.into();
        let (sender, receiver) = watch::channel(None);
        self.entries.insert(key.clone(), sender.clone());
        // An in-flight request may register after the broadcast passed this shard.
        if *self.shutdown_tx.borrow() {
            Self::signal(&sender, CancelReason::ServerShutdown);
        }
        let guard = JobCancelGuard {
            registry: self.clone(),
            key,
            sender,
        };
        (receiver, guard)
    }

    pub(crate) fn subscribe(&self, key: &str) -> Option<watch::Receiver<Option<CancelReason>>> {
        self.entries.get(key).map(|entry| entry.subscribe())
    }

    /// Shutdown interrupts work even if a user already chose the job's reason.
    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    // The first request determines the persisted reason and webhook policy.
    fn signal(sender: &watch::Sender<Option<CancelReason>>, reason: CancelReason) -> bool {
        sender.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(reason);
            true
        })
    }

    /// Returns true for a registered job, including a repeated cancellation.
    pub fn cancel(&self, key: &str, reason: CancelReason) -> bool {
        let Some(entry) = self.entries.get(key) else {
            return false;
        };
        Self::signal(entry.value(), reason);
        true
    }

    /// Returns the number of jobs newly signalled. A shutdown broadcast also
    /// cancels late registrations while HTTP requests and worker queues drain.
    pub fn cancel_all(&self, reason: CancelReason) -> usize {
        if reason == CancelReason::ServerShutdown {
            // Retain shutdown for late registrations even with no current listeners.
            self.shutdown_tx.send_replace(true);
        }
        self.entries
            .iter()
            .filter(|entry| Self::signal(entry.value(), reason))
            .count()
    }
}

#[must_use = "dropping the guard unregisters the job"]
pub struct JobCancelGuard {
    registry: JobCancellationRegistry,
    key: String,
    sender: watch::Sender<Option<CancelReason>>,
}

impl Drop for JobCancelGuard {
    fn drop(&mut self) {
        self.registry
            .entries
            .remove_if(&self.key, |_, current| current.same_channel(&self.sender));
    }
}

#[derive(Clone, Default)]
pub struct ActiveJobTracker {
    inner: Arc<ActiveJobTrackerInner>,
}

#[derive(Default)]
struct ActiveJobTrackerInner {
    active: AtomicUsize,
    notify: Notify,
}

impl ActiveJobTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn track(&self) -> ActiveJobGuard {
        self.inner.active.fetch_add(1, Ordering::AcqRel);
        ActiveJobGuard {
            inner: Arc::clone(&self.inner),
        }
    }

    pub fn active_count(&self) -> usize {
        self.inner.active.load(Ordering::Acquire)
    }

    pub async fn wait_for_drain(&self, timeout: Duration) -> bool {
        tokio::time::timeout(timeout, async {
            loop {
                // Register before checking the count so the last drop cannot be missed.
                let notified = self.inner.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.active_count() == 0 {
                    return;
                }
                notified.await;
            }
        })
        .await
        .is_ok()
    }
}

#[must_use = "keep the guard until terminal job state is persisted"]
pub struct ActiveJobGuard {
    inner: Arc<ActiveJobTrackerInner>,
}

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        if self.inner.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.inner.notify.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_cancellation_registry_supports_targeted_and_broadcast_shutdown_cancel() {
        let registry = JobCancellationRegistry::new();
        let key = "task:RefreshLibrary";
        let import = format!("import:{}", uuid::Uuid::new_v4());
        let (_, stale) = registry.register(key);
        let (task_rx, task_guard) = registry.register(key);
        let (import_rx, import_guard) = registry.register(&import);
        drop(stale);

        assert!(registry.cancel(key, CancelReason::UserRequested));
        assert_eq!(*task_rx.borrow(), Some(CancelReason::UserRequested));
        assert_eq!(*import_rx.borrow(), None);
        assert_eq!(registry.cancel_all(CancelReason::ServerShutdown), 1);
        assert_eq!(*import_rx.borrow(), Some(CancelReason::ServerShutdown));
        assert_eq!(*task_rx.borrow(), Some(CancelReason::UserRequested));
        drop((task_guard, import_guard));
        assert!(!registry.cancel(key, CancelReason::UserRequested));
        assert!(!registry.cancel(&import, CancelReason::UserRequested));

        let (late, _guard) = registry.register(key);
        assert_eq!(*late.borrow(), Some(CancelReason::ServerShutdown));
    }

    #[tokio::test]
    async fn shutdown_interrupts_a_job_already_cancelled_by_the_user() {
        let registry = JobCancellationRegistry::new();
        let (cancel_rx, _guard) = registry.register("import:test");
        let mut shutdown_rx = registry.subscribe_shutdown();
        assert!(registry.cancel("import:test", CancelReason::UserRequested));
        assert!(!*shutdown_rx.borrow());
        assert_eq!(registry.cancel_all(CancelReason::ServerShutdown), 0);
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), shutdown_rx.changed()).await,
            Ok(Ok(()))
        ));
        assert!(*shutdown_rx.borrow());
        assert!(*registry.subscribe_shutdown().borrow());
        assert_eq!(*cancel_rx.borrow(), Some(CancelReason::UserRequested));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_observes_last_drop_racing_waiter_registration() {
        let tracker = ActiveJobTracker::new();
        for _ in 0..256 {
            let guard = tracker.track();
            let barrier = Arc::new(tokio::sync::Barrier::new(2));
            let start = Arc::clone(&barrier);
            let dropper = tokio::spawn(async move {
                start.wait().await;
                drop(guard);
            });
            barrier.wait().await;
            assert!(tracker.wait_for_drain(Duration::from_secs(1)).await);
            assert!(dropper.await.is_ok());
        }
    }

    #[tokio::test]
    async fn active_job_tracker_waits_for_guards_and_times_out_cleanly() {
        let tracker = ActiveJobTracker::new();
        let first = tracker.track();
        let second = tracker.clone().track();
        assert_eq!(tracker.active_count(), 2);
        assert!(!tracker.wait_for_drain(Duration::from_millis(20)).await);
        drop(first);
        assert_eq!(tracker.active_count(), 1);

        let (drained, ()) = tokio::join!(tracker.wait_for_drain(Duration::from_secs(1)), async {
            tokio::task::yield_now().await;
            drop(second);
        });
        assert!(drained);
        assert_eq!(tracker.active_count(), 0);
        assert!(tracker.wait_for_drain(Duration::ZERO).await);
    }
}
