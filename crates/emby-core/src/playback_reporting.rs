//! Shared playback reporting configuration, events, and coalescing queue.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex as StdMutex,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::{Notify, oneshot};
use uuid::Uuid;

use crate::error::AppResult;

pub const PLAYBACK_REPORTING_SETTING_KEY: &str = "playback_reporting_config";
pub const DEFAULT_PLAYBACK_RETENTION_DAYS: i32 = 90;
pub const MAX_PLAYBACK_RETENTION_DAYS: i32 = 3650;
pub const DEFAULT_MIN_PLAYBACK_DURATION_SECS: i32 = 15;
pub const MAX_MIN_PLAYBACK_DURATION_SECS: i32 = 3600;
pub const DEFAULT_PLAYBACK_QUEUE_CAPACITY: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct PlaybackReportingConfig {
    pub enabled: bool,
    pub retention_days: i32,
    pub ignore_short_plays: bool,
    pub min_duration_secs: i32,
}

impl Default for PlaybackReportingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            retention_days: DEFAULT_PLAYBACK_RETENTION_DAYS,
            ignore_short_plays: true,
            min_duration_secs: DEFAULT_MIN_PLAYBACK_DURATION_SECS,
        }
    }
}

impl PlaybackReportingConfig {
    pub fn sanitized(mut self) -> Self {
        self.retention_days = self.retention_days.clamp(0, MAX_PLAYBACK_RETENTION_DAYS);
        self.min_duration_secs = self
            .min_duration_secs
            .clamp(0, MAX_MIN_PLAYBACK_DURATION_SECS);
        self
    }

    pub fn from_json_str(raw: &str) -> Self {
        serde_json::from_str::<Self>(raw)
            .unwrap_or_default()
            .sanitized()
    }

    pub fn to_json_string(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(&self.clone().sanitized())
    }

    /// Effective minimum net playback duration (seconds) used consistently by
    /// both stop-time short-play deletion and report queries.
    pub fn effective_min_duration_secs(&self) -> i32 {
        if self.ignore_short_plays {
            self.min_duration_secs
                .clamp(0, MAX_MIN_PLAYBACK_DURATION_SECS)
        } else {
            0
        }
    }
}

#[derive(Debug)]
pub enum PlaybackReportingEvent {
    Start {
        session_id: String,
        user_id: Uuid,
        logical_item_id: Uuid,
        item_id: Uuid,
        play_session_id: Option<String>,
        play_method: Option<String>,
        is_paused: bool,
        client_name: Option<String>,
        device_id: String,
        device_name: Option<String>,
        remote_address: Option<String>,
        occurred_at: DateTime<Utc>,
    },
    Progress {
        session_id: String,
        user_id: Uuid,
        logical_item_id: Option<Uuid>,
        item_id: Option<Uuid>,
        play_session_id: Option<String>,
        play_method: Option<String>,
        is_paused: Option<bool>,
        client_name: Option<String>,
        device_id: String,
        device_name: Option<String>,
        remote_address: Option<String>,
        occurred_at: DateTime<Utc>,
    },
    Ping {
        session_id: String,
        play_session_id: String,
        occurred_at: DateTime<Utc>,
    },
    Stop {
        session_id: String,
        user_id: Uuid,
        logical_item_id: Option<Uuid>,
        item_id: Option<Uuid>,
        play_session_id: Option<String>,
        occurred_at: DateTime<Utc>,
    },
    /// Ordered toggle for playback statistics collection so events queued
    /// before a disable/enable change are processed under the prior mode in
    /// strict FIFO order.
    SetEnabled(bool),
    /// Persists in-flight tracker snapshots to PostgreSQL without terminating
    /// active playback sessions (used by deterministic tests and maintenance).
    Flush(oneshot::Sender<AppResult<()>>),
}

impl PlaybackReportingEvent {
    pub fn is_plain_heartbeat(&self) -> bool {
        matches!(
            self,
            Self::Progress {
                is_paused: None,
                play_method: None,
                ..
            } | Self::Ping { .. }
        )
    }

    pub fn is_control(&self) -> bool {
        matches!(self, Self::SetEnabled(_) | Self::Flush(_))
    }

    fn session_id(&self) -> Option<&str> {
        match self {
            Self::Start { session_id, .. }
            | Self::Progress { session_id, .. }
            | Self::Ping { session_id, .. }
            | Self::Stop { session_id, .. } => Some(session_id.as_str()),
            Self::SetEnabled(_) | Self::Flush(_) => None,
        }
    }

    fn user_id(&self) -> Option<Uuid> {
        match self {
            Self::Start { user_id, .. }
            | Self::Progress { user_id, .. }
            | Self::Stop { user_id, .. } => Some(*user_id),
            Self::Ping { .. } | Self::SetEnabled(_) | Self::Flush(_) => None,
        }
    }
}

struct QueueInner {
    state: StdMutex<QueueState>,
    notify: Notify,
    capacity: usize,
    dropped_heartbeats: AtomicU64,
    dropped_critical: AtomicU64,
}

#[derive(Default)]
struct QueueState {
    events: VecDeque<PlaybackReportingEvent>,
    closed: bool,
}

/// Non-blocking, bounded playback-reporting queue that coalesces redundant
/// plain heartbeats per playback instance while preserving ordering and
/// delivery of critical lifecycle transitions (`Start`, pause/method changes,
/// `Stop`, `DisableAndFinalize`, `Flush`).
#[derive(Clone)]
pub struct PlaybackReportingQueue {
    inner: Arc<QueueInner>,
}

impl Default for PlaybackReportingQueue {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_PLAYBACK_QUEUE_CAPACITY)
    }
}

impl PlaybackReportingQueue {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            inner: Arc::new(QueueInner {
                state: StdMutex::new(QueueState::default()),
                notify: Notify::new(),
                capacity: capacity.max(1),
                dropped_heartbeats: AtomicU64::new(0),
                dropped_critical: AtomicU64::new(0),
            }),
        }
    }

    /// Enqueues an event without blocking. Returns `false` if the queue is
    /// closed or an incoming event had to be dropped under saturation.
    pub fn enqueue(&self, event: PlaybackReportingEvent) -> bool {
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.closed {
            if let PlaybackReportingEvent::Flush(tx) = event {
                let _ = tx.send(Ok(()));
            }
            return false;
        }

        // Coalesce trailing plain heartbeats for the same session/user without
        // ever reordering across a critical lifecycle transition.
        if event.is_plain_heartbeat()
            && Self::try_coalesce_trailing_heartbeat(&mut guard.events, &event)
        {
            return true;
        }

        if guard.events.len() >= self.inner.capacity {
            if event.is_plain_heartbeat() {
                self.inner
                    .dropped_heartbeats
                    .fetch_add(1, Ordering::Relaxed);
                return false;
            }
            if !event.is_control() {
                if let Some(pos) = guard.events.iter().position(|e| e.is_plain_heartbeat()) {
                    guard.events.remove(pos);
                    self.inner
                        .dropped_heartbeats
                        .fetch_add(1, Ordering::Relaxed);
                } else {
                    self.inner.dropped_critical.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(
                        capacity = self.inner.capacity,
                        "Playback reporting queue saturated with critical events; dropping oldest non-control event"
                    );
                    if let Some(pos) = guard.events.iter().position(|e| !e.is_control()) {
                        guard.events.remove(pos);
                    }
                }
            }
        }

        guard.events.push_back(event);
        drop(guard);
        self.inner.notify.notify_one();
        true
    }

    fn try_coalesce_trailing_heartbeat(
        events: &mut VecDeque<PlaybackReportingEvent>,
        incoming: &PlaybackReportingEvent,
    ) -> bool {
        match incoming {
            PlaybackReportingEvent::Progress {
                session_id,
                user_id,
                logical_item_id,
                item_id,
                play_session_id,
                occurred_at,
                ..
            } => {
                for existing in events.iter_mut().rev() {
                    if existing.is_control() {
                        break;
                    }
                    if existing.session_id() == Some(session_id.as_str())
                        && existing.user_id() == Some(*user_id)
                    {
                        if let PlaybackReportingEvent::Progress {
                            logical_item_id: ex_logical,
                            item_id: ex_item,
                            play_session_id: ex_ps,
                            is_paused: None,
                            play_method: None,
                            occurred_at: ex_at,
                            ..
                        } = existing
                            && ex_logical == logical_item_id
                            && ex_item == item_id
                            && ex_ps == play_session_id
                        {
                            if *occurred_at > *ex_at {
                                *ex_at = *occurred_at;
                            }
                            return true;
                        }
                        // Stop at any critical transition for this session so
                        // we never reorder heartbeats past Start/Pause/Stop.
                        if !existing.is_plain_heartbeat() {
                            break;
                        }
                    }
                }
                false
            }
            PlaybackReportingEvent::Ping {
                session_id,
                play_session_id,
                occurred_at,
            } => {
                for existing in events.iter_mut().rev() {
                    if existing.is_control() {
                        break;
                    }
                    if existing.session_id() == Some(session_id.as_str()) {
                        if let PlaybackReportingEvent::Ping {
                            play_session_id: ex_ps,
                            occurred_at: ex_at,
                            ..
                        } = existing
                            && ex_ps == play_session_id
                        {
                            if *occurred_at > *ex_at {
                                *ex_at = *occurred_at;
                            }
                            return true;
                        }
                        if !existing.is_plain_heartbeat() {
                            break;
                        }
                    }
                }
                false
            }
            _ => false,
        }
    }

    /// Pops up to `max` queued events. Returns `(events, closed_and_empty)`.
    pub fn pop_batch(&self, max: usize) -> (Vec<PlaybackReportingEvent>, bool) {
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let take = guard.events.len().min(max.max(1));
        let mut out = Vec::with_capacity(take);
        for _ in 0..take {
            if let Some(ev) = guard.events.pop_front() {
                out.push(ev);
            }
        }
        let closed_and_empty = guard.closed && guard.events.is_empty();
        (out, closed_and_empty)
    }

    pub fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.inner.notify.notified()
    }

    pub fn close(&self) {
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.closed = true;
        drop(guard);
        self.inner.notify.notify_waiters();
    }

    pub fn dropped_heartbeats(&self) -> u64 {
        self.inner.dropped_heartbeats.load(Ordering::Relaxed)
    }

    pub fn dropped_critical(&self) -> u64 {
        self.inner.dropped_critical.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;

    fn progress_event(
        session_id: &str,
        user_id: Uuid,
        item_id: Uuid,
        is_paused: Option<bool>,
        occurred_at: DateTime<Utc>,
    ) -> PlaybackReportingEvent {
        PlaybackReportingEvent::Progress {
            session_id: session_id.into(),
            user_id,
            logical_item_id: Some(item_id),
            item_id: Some(item_id),
            play_session_id: Some("ps-1".into()),
            play_method: None,
            is_paused,
            client_name: None,
            device_id: "dev-1".into(),
            device_name: None,
            remote_address: None,
            occurred_at,
        }
    }

    #[test]
    fn config_clamps_bounds_and_disables_min_duration_when_filter_off() {
        let cfg = PlaybackReportingConfig {
            enabled: true,
            retention_days: -10,
            ignore_short_plays: true,
            min_duration_secs: 9999,
        }
        .sanitized();
        assert_eq!(cfg.retention_days, 0);
        assert_eq!(cfg.min_duration_secs, MAX_MIN_PLAYBACK_DURATION_SECS);
        assert_eq!(
            cfg.effective_min_duration_secs(),
            MAX_MIN_PLAYBACK_DURATION_SECS
        );

        let no_filter = PlaybackReportingConfig {
            enabled: true,
            retention_days: 90,
            ignore_short_plays: false,
            min_duration_secs: 15,
        };
        assert_eq!(no_filter.effective_min_duration_secs(), 0);
    }

    #[test]
    fn queue_coalesces_plain_heartbeats_without_reordering_past_pause_or_stop() {
        let q = PlaybackReportingQueue::with_capacity(8);
        let uid = Uuid::new_v4();
        let item = Uuid::new_v4();
        let t0 = Utc::now();
        let t1 = t0 + ChronoDuration::seconds(10);
        let t2 = t0 + ChronoDuration::seconds(20);
        let t3 = t0 + ChronoDuration::seconds(30);

        assert!(q.enqueue(progress_event("s1", uid, item, None, t0)));
        assert!(q.enqueue(progress_event("s1", uid, item, None, t1)));
        assert!(q.enqueue(progress_event("s1", uid, item, Some(true), t2)));
        assert!(q.enqueue(progress_event("s1", uid, item, None, t3)));

        let (batch, _) = q.pop_batch(16);
        assert_eq!(batch.len(), 3, "only consecutive plain heartbeats coalesce");
        assert!(matches!(
            batch[0],
            PlaybackReportingEvent::Progress {
                is_paused: None,
                occurred_at,
                ..
            } if occurred_at == t1
        ));
        assert!(matches!(
            batch[1],
            PlaybackReportingEvent::Progress {
                is_paused: Some(true),
                occurred_at,
                ..
            } if occurred_at == t2
        ));
        assert!(matches!(
            batch[2],
            PlaybackReportingEvent::Progress {
                is_paused: None,
                occurred_at,
                ..
            } if occurred_at == t3
        ));
    }

    #[test]
    fn saturated_queue_evicts_plain_heartbeat_to_preserve_pause_and_stop() {
        let q = PlaybackReportingQueue::with_capacity(2);
        let uid1 = Uuid::new_v4();
        let uid2 = Uuid::new_v4();
        let item = Uuid::new_v4();
        let now = Utc::now();

        assert!(q.enqueue(progress_event("s1", uid1, item, None, now)));
        assert!(q.enqueue(progress_event("s2", uid2, item, None, now)));

        // Plain heartbeat for s3 gets dropped when full.
        assert!(!q.enqueue(progress_event("s3", Uuid::new_v4(), item, None, now)));
        assert_eq!(q.dropped_heartbeats(), 1);

        // Critical Pause and Stop evict plain heartbeats instead of being lost.
        assert!(q.enqueue(progress_event("s1", uid1, item, Some(true), now)));
        assert!(q.enqueue(PlaybackReportingEvent::Stop {
            session_id: "s2".into(),
            user_id: uid2,
            logical_item_id: Some(item),
            item_id: Some(item),
            play_session_id: Some("ps-1".into()),
            occurred_at: now,
        }));

        let (batch, _) = q.pop_batch(10);
        assert_eq!(batch.len(), 2);
        assert!(matches!(
            batch[0],
            PlaybackReportingEvent::Progress {
                is_paused: Some(true),
                ..
            }
        ));
        assert!(matches!(batch[1], PlaybackReportingEvent::Stop { .. }));
        assert_eq!(q.dropped_critical(), 0);
    }
}
